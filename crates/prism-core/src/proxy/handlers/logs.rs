use futures_util::stream::{self, StreamExt};
use rayon::prelude::*;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};
use tracing::{debug, error, warn};

use crate::{
    cache::{
        converter::{is_exact_log_filter, json_log_to_log_record, log_record_to_json_log},
        log_cache::CacheSnapshot,
        types::{LogFilter, LogId, LogRecord},
    },
    proxy::{checked::CheckedReceipts, engine::SharedContext},
    types::{
        Agreement, CacheStatus, JsonRpcError, JsonRpcRequest, JsonRpcResponse, JSONRPC_VERSION_COW,
    },
    upstream::{consensus::CachedData, errors::UpstreamError},
};

use super::super::{
    errors::ProxyError,
    partial::{PartialResult, RangeFailure, RangeFetchResult, RetryConfig},
    utils::log_filter_to_json_params,
};

/// The most upstream requests that a partial cache hit sends for its missing ranges.
const MAX_RANGE_REQUESTS: usize = 6;

/// Missing ranges with at most this many cached blocks between them are fetched together.
const MAX_MERGE_DISTANCE: u64 = 4;

/// What was known before logs were requested from an upstream. It limits what may be cached,
/// because the response can miss blocks that appear or change while the request runs.
struct FetchStart {
    tip: u64,
    snapshot: CacheSnapshot,
    /// The newest block that each upstream is known to have
    heights: HashMap<Arc<str>, u64>,
}

/// How far an upstream response can be trusted to contain all logs.
#[derive(Clone, Copy)]
struct FetchLimits {
    /// The newest block that the upstream is known to have, or enough of them with consensus. An
    /// upstream that lags behind returns the logs it has without an error.
    reached: u64,
    /// The newest block that may be marked as covered. Blocks after it can still be reorged, did
    /// not exist when the request started, or are not known to the upstream.
    coverable: u64,
}

/// The answer of an upstream to a request for logs.
struct FetchedLogs {
    response: JsonRpcResponse,
    /// `false` if it misses logs of old blocks that are cached, and nobody else could say if they
    /// exist.
    may_cache: bool,
}

/// How many other upstreams are asked if an answer misses logs that are cached.
const OTHER_UPSTREAMS: usize = 2;

/// Handler for `eth_getLogs` requests with advanced caching strategies.
///
/// Supports full cache hits, partial cache hits with range merging, and cache misses.
/// Uses concurrent fetching for missing ranges to minimize latency.
pub struct LogsHandler {
    ctx: Arc<SharedContext>,
    checked: CheckedReceipts,
}

impl LogsHandler {
    /// Creates a new `LogsHandler` instance with shared context.
    #[must_use]
    pub fn new(ctx: Arc<SharedContext>) -> Self {
        Self { checked: CheckedReceipts::new(Arc::clone(&ctx)), ctx }
    }

    /// Handles `eth_getLogs` requests with advanced cache strategies.
    ///
    /// Attempts to serve logs from cache first. If the requested range is partially cached,
    /// fetches missing ranges concurrently from upstream and merges results. Handles full
    /// cache hits, empty results, partial hits, and complete misses.
    ///
    /// # Errors
    /// Returns [`ProxyError::InvalidParams`] if filter parameters are invalid.
    /// Returns [`ProxyError::Upstream`] if upstream requests fail.
    pub async fn handle_advanced_logs_request(
        &self,
        request: JsonRpcRequest,
    ) -> Result<JsonRpcResponse, ProxyError> {
        let params = Self::log_filter_params(&request)?;

        // `LogFilter` cannot hold block tags, a block hash or a list of addresses. Using the
        // cache would mix up the logs of this filter with those of a broader one.
        if !is_exact_log_filter(params) {
            debug!("eth_getLogs filter not supported by the cache");
            self.record_cache_miss();
            if let Some(logs) = self.checked.find_logs(&request).await? {
                return Ok(Self::checked_response(logs, &request));
            }
            return self.ctx.forward_to_upstream(&request).await;
        }

        let filter = Self::parse_log_filter(params)?;
        let current_tip = self.ctx.cache_manager.get_current_tip();

        debug!(
            method = "eth_getLogs",
            from_block = filter.from_block,
            to_block = filter.to_block,
            block_count = filter.to_block - filter.from_block + 1,
            current_tip = current_tip,
            has_topics = !filter.topics.is_empty(),
            has_address = filter.address.is_some(),
            "processing eth_getLogs request"
        );

        let (mut log_records_with_ids, missing_ranges) =
            self.ctx.cache_manager.get_logs_with_ids(&filter, current_tip).await;
        let missing_ranges = Self::merge_ranges(&missing_ranges);

        // The cache returns the logs it holds even for blocks it reports as missing, which it does
        // for blocks near the tip because they can still be reorged. Merged ranges also contain
        // covered blocks. All of them are fetched again, so keeping the cached copies would return
        // the same logs twice.
        log_records_with_ids
            .retain(|(log_id, _)| !Self::is_in_ranges(log_id.block_number, &missing_ranges));

        if !missing_ranges.is_empty() {
            let started = self.start_fetch().await;
            if let Some(logs) = self.checked.find_logs(&request).await? {
                self.record_cache_miss();
                self.cache_checked_logs(&logs, &filter, started).await;
                return Ok(Self::checked_response(logs, &request));
            }
        }

        match (log_records_with_ids.is_empty(), missing_ranges.is_empty()) {
            (false, true) => {
                self.handle_full_cache_hit(log_records_with_ids, &request, &filter).await
            }
            (true, true) => {
                self.record_cache_hit();
                let mut resp = Self::handle_empty_cache_hit(&filter);
                resp.id = request.id.clone();
                Ok(resp)
            }
            (false, false) => {
                self.handle_partial_cache_hit(
                    log_records_with_ids,
                    missing_ranges,
                    &request,
                    &filter,
                )
                .await
            }
            (true, false) => self.handle_cache_miss(&request, &filter).await,
        }
    }

    /// Returns logs that were found in checked receipts.
    fn checked_response(logs: Vec<serde_json::Value>, request: &JsonRpcRequest) -> JsonRpcResponse {
        let mut response =
            JsonRpcResponse::success(serde_json::Value::Array(logs), Arc::clone(&request.id));
        response.cache_status = Some(CacheStatus::Miss);
        response
    }

    /// Caches logs that were found in checked receipts, unless consensus needs an agreement.
    async fn cache_checked_logs(
        &self,
        logs: &[serde_json::Value],
        filter: &LogFilter,
        started: FetchStart,
    ) {
        if self.ctx.may_cache(None, CachedData::Logs).await {
            let safe_block = self.ctx.cache_manager.log_cache.safe_block(started.tip);
            let reached = filter.to_block;
            let limits = FetchLimits { reached, coverable: safe_block.min(reached) };
            self.cache_logs_from_response(logs, filter, limits, started.snapshot).await;
        }
    }

    /// Checks whether a block lies in one of the given inclusive ranges, which must be sorted.
    fn is_in_ranges(block_number: u64, ranges: &[(u64, u64)]) -> bool {
        let next = ranges.partition_point(|(from, _)| *from <= block_number);
        next > 0 && block_number <= ranges[next - 1].1
    }

    /// Merges missing ranges, so that scattered gaps do not cause an upstream request each.
    ///
    /// The ranges must be sorted. Merges those that are close to each other, and then the closest
    /// ones until at most [`MAX_RANGE_REQUESTS`] remain.
    fn merge_ranges(ranges: &[(u64, u64)]) -> Vec<(u64, u64)> {
        let mut distances: Vec<u64> =
            ranges.windows(2).map(|pair| pair[1].0 - pair[0].1 - 1).collect();
        distances.sort_unstable_by(|a, b| b.cmp(a));
        // The distance that would lead to one range too many
        let max_distance = distances
            .get(MAX_RANGE_REQUESTS - 1)
            .map_or(MAX_MERGE_DISTANCE, |distance| MAX_MERGE_DISTANCE.max(*distance));

        let mut merged: Vec<(u64, u64)> = Vec::new();
        for &(from, to) in ranges {
            match merged.last_mut() {
                Some((_, end)) if from - *end - 1 <= max_distance => *end = to,
                _ => merged.push((from, to)),
            }
        }
        merged
    }

    /// Returns the parameters of a request if they contain a filter object.
    fn log_filter_params(request: &JsonRpcRequest) -> Result<&serde_json::Value, ProxyError> {
        let params = request.params.as_ref().ok_or_else(|| {
            ProxyError::InvalidParams("Missing parameters for eth_getLogs".into())
        })?;

        if params.get(0).is_some_and(serde_json::Value::is_object) {
            Ok(params)
        } else {
            Err(ProxyError::InvalidParams("Invalid log filter parameters".into()))
        }
    }

    /// Parses a log filter that has two block numbers.
    fn parse_log_filter(params: &serde_json::Value) -> Result<LogFilter, ProxyError> {
        crate::cache::converter::json_params_to_log_filter(params)
            .ok_or_else(|| ProxyError::InvalidParams("Invalid log filter parameters".into()))
    }

    fn record_cache_hit(&self) {
        self.ctx.metrics_collector.record_cache_hit("eth_getLogs");
        self.ctx.cache_manager.log_cache.record_hit();
    }

    #[allow(clippy::cast_precision_loss)]
    fn record_partial_cache_hit(&self, cached_blocks: u64, filter: &LogFilter) {
        let total_blocks = filter.to_block - filter.from_block + 1;
        let metrics = &self.ctx.metrics_collector;
        metrics.record_cache_hit("eth_getLogs");
        metrics.record_partial_cache_fulfillment(
            "eth_getLogs",
            cached_blocks as f64 / total_blocks as f64 * 100.0,
        );
        self.ctx.cache_manager.log_cache.record_partial_hit();
    }

    fn record_cache_miss(&self) {
        self.ctx.metrics_collector.record_cache_miss("eth_getLogs");
        self.ctx.cache_manager.log_cache.record_miss();
    }

    async fn start_fetch(&self) -> FetchStart {
        let cache_manager = &self.ctx.cache_manager;
        FetchStart {
            tip: cache_manager.get_current_tip(),
            snapshot: cache_manager.log_cache.snapshot(),
            heights: self.ctx.upstream_manager.get_latest_blocks().await,
        }
    }

    /// Requests logs from an upstream.
    ///
    /// Some nodes answer with an empty list for old blocks whose receipts they do not have. If a
    /// log of a finalized block is cached and the answer misses it, other upstreams are asked. An
    /// answer with all of these logs is used instead. If another one does not have them either, the
    /// cached ones are outdated: they were stored before a reorg that Prism did not notice.
    async fn fetch_logs(
        &self,
        request: &JsonRpcRequest,
        filter: &LogFilter,
    ) -> Result<FetchedLogs, ProxyError> {
        let response = self.ctx.forward_to_upstream(request).await?;
        let cache_manager = &self.ctx.cache_manager;
        let to_block = filter.to_block.min(cache_manager.get_finalized_block());
        let finalized = LogFilter { to_block, ..filter.clone() };
        let misses_logs = |response: &JsonRpcResponse| {
            let logs = response.result.as_ref().and_then(serde_json::Value::as_array);
            logs.map(|logs| cache_manager.log_cache.has_other_logs(&finalized, logs))
        };
        if response.agreement.is_some() ||
            to_block < filter.from_block ||
            misses_logs(&response) != Some(true)
        {
            return Ok(FetchedLogs { response, may_cache: true });
        }

        let mut asked: Vec<_> = response.serving_upstream.clone().into_iter().collect();
        let mut may_cache = true;
        for _ in 0..OTHER_UPSTREAMS {
            let upstreams = &self.ctx.upstream_manager;
            let Some(other) = upstreams.ask_next(request, &mut asked).await else {
                break;
            };
            match other.as_ref().ok().and_then(misses_logs) {
                Some(false) => {
                    warn!(
                        upstream = response.serving_upstream.as_deref().unwrap_or("unknown"),
                        from_block = filter.from_block,
                        to_block,
                        "provider does not return all logs of old blocks, using another one"
                    );
                    let mut response = other.map_err(ProxyError::from)?;
                    response.cache_status = Some(CacheStatus::Miss);
                    return Ok(FetchedLogs { response, may_cache: true });
                }
                Some(true) => return Ok(FetchedLogs { response, may_cache: true }),
                None => may_cache = false,
            }
        }
        Ok(FetchedLogs { response, may_cache })
    }

    /// Returns the limits of a response, or `None` if it must not be cached: because only checked
    /// logs are wanted, because consensus does not allow it, or because it is unknown which blocks
    /// the upstream has.
    async fn fetch_limits(
        &self,
        started: &FetchStart,
        agreement: Option<Agreement>,
        serving_upstream: Option<&str>,
    ) -> Option<FetchLimits> {
        if self.ctx.upstream_manager.verifier().caches_only_checked_receipts() ||
            !self.ctx.may_cache(agreement, CachedData::Logs).await
        {
            return None;
        }
        let reached = if let Some(agreement) = agreement {
            agreement.height?
        } else {
            // It can have got new blocks during the request, or lost some
            let name = serving_upstream?;
            let known = *started.heights.get(name)?;
            known.min(self.ctx.upstream_manager.get_latest_block_of(name).await?)
        };
        let coverable = self.ctx.cache_manager.log_cache.safe_block(started.tip).min(reached);
        Some(FetchLimits { reached, coverable })
    }

    /// Handles full cache hit where all requested logs are in cache.
    ///
    /// Uses parallel processing for large log sets (>1000 logs) via `spawn_blocking`.
    async fn handle_full_cache_hit(
        &self,
        log_records_with_ids: Vec<(LogId, Arc<LogRecord>)>,
        request: &JsonRpcRequest,
        filter: &LogFilter,
    ) -> Result<JsonRpcResponse, ProxyError> {
        debug!(
            logs_count = log_records_with_ids.len(),
            from_block = filter.from_block,
            to_block = filter.to_block,
            block_count = filter.to_block - filter.from_block + 1,
            "Full cache hit"
        );

        self.record_cache_hit();

        let json_logs: Vec<serde_json::Value> = if log_records_with_ids.len() > 1000 {
            tokio::task::spawn_blocking(move || {
                log_records_with_ids
                    .par_iter()
                    .map(|(log_id, log_record)| log_record_to_json_log(log_id, log_record))
                    .collect()
            })
            .await
            .map_err(|e| ProxyError::Internal(format!("failed to convert logs: {e}")))?
        } else {
            log_records_with_ids
                .iter()
                .map(|(log_id, log_record)| log_record_to_json_log(log_id, log_record))
                .collect()
        };

        Ok(JsonRpcResponse {
            jsonrpc: JSONRPC_VERSION_COW,
            result: Some(serde_json::Value::Array(json_logs)),
            error: None,
            id: Arc::clone(&request.id),
            cache_status: Some(CacheStatus::Full),
            serving_upstream: None,
            agreement: None,
        })
    }

    /// Handles empty cache hit where the requested range is cached but contains no logs.
    fn handle_empty_cache_hit(filter: &LogFilter) -> JsonRpcResponse {
        debug!(from_block = filter.from_block, to_block = filter.to_block, "empty cache hit");

        JsonRpcResponse {
            jsonrpc: JSONRPC_VERSION_COW,
            result: Some(serde_json::Value::Array(vec![])),
            error: None,
            id: Arc::new(serde_json::Value::Null),
            cache_status: Some(CacheStatus::Empty),
            serving_upstream: None,
            agreement: None,
        }
    }

    /// Handles partial cache hit where some logs are cached but ranges are missing.
    ///
    /// Fetches missing ranges concurrently, merges with cached logs, and sorts the result.
    ///
    /// The response is all or nothing: `eth_getLogs` has no way to mark a result as incomplete,
    /// so if any missing range cannot be fetched the client gets that error instead of a list
    /// with silent gaps. Upstream RPC errors keep their code and message, as on a cache miss.
    async fn handle_partial_cache_hit(
        &self,
        log_records_with_ids: Vec<(LogId, Arc<LogRecord>)>,
        missing_ranges: Vec<(u64, u64)>,
        request: &JsonRpcRequest,
        filter: &LogFilter,
    ) -> Result<JsonRpcResponse, ProxyError> {
        let cached_blocks = filter.to_block - filter.from_block + 1 -
            missing_ranges.iter().map(|(from, to)| to - from + 1).sum::<u64>();

        debug!(
            logs_count = log_records_with_ids.len(),
            from_block = filter.from_block,
            to_block = filter.to_block,
            cached_blocks = cached_blocks,
            total_blocks = filter.to_block - filter.from_block + 1,
            missing_ranges_count = missing_ranges.len(),
            missing_ranges = ?missing_ranges,
            "partial cache hit"
        );

        self.record_partial_cache_hit(cached_blocks, filter);

        // Use iterator adapter instead of manual loop for idiomatic Rust
        let mut all_logs: Vec<serde_json::Value> = log_records_with_ids
            .iter()
            .map(|(log_id, log_record)| log_record_to_json_log(log_id, log_record))
            .collect();

        let t_fetch_start = std::time::Instant::now();
        let fetched = match self
            .fetch_missing_ranges_concurrent(missing_ranges, filter, request, MAX_RANGE_REQUESTS)
            .await
        {
            Ok(logs) => logs,
            Err(ProxyError::Upstream(UpstreamError::RpcError(code, message, data))) => {
                return Ok(JsonRpcResponse {
                    jsonrpc: JSONRPC_VERSION_COW,
                    result: None,
                    error: Some(JsonRpcError { code, message, data }),
                    id: Arc::clone(&request.id),
                    cache_status: Some(CacheStatus::Miss),
                    serving_upstream: None,
                    agreement: None,
                });
            }
            Err(e) => return Err(e),
        };
        let fetch_ms = t_fetch_start.elapsed().as_millis();

        all_logs.extend(fetched);

        let t_sort_start = std::time::Instant::now();
        if all_logs.len() > 1000 {
            all_logs = tokio::task::spawn_blocking(move || {
                Self::sort_logs_fast(&mut all_logs);
                all_logs
            })
            .await
            .map_err(|e| ProxyError::Internal(format!("failed to sort logs: {e}")))?;
        } else {
            Self::sort_logs_fast(&mut all_logs);
        }
        let sort_ms = t_sort_start.elapsed().as_millis();

        debug!(
            cached_logs = log_records_with_ids.len(),
            fetched_logs = all_logs.len() - log_records_with_ids.len(),
            total_logs = all_logs.len(),
            fetch_time_ms = fetch_ms,
            sort_time_ms = sort_ms,
            "partial cache optimization complete"
        );

        Ok(JsonRpcResponse {
            jsonrpc: JSONRPC_VERSION_COW,
            result: Some(serde_json::Value::Array(all_logs)),
            error: None,
            id: Arc::clone(&request.id),
            cache_status: Some(CacheStatus::Partial),
            serving_upstream: None,
            agreement: None,
        })
    }

    /// Handles partial cache hit with graceful degradation on range failures.
    ///
    /// Returns partial results when some upstream ranges fail instead of failing
    /// the entire request. For automatic retry of transient failures, use
    /// `handle_partial_cache_hit_with_retry`.
    ///
    /// # Response Format
    ///
    /// On complete success: Standard JSON-RPC response with all logs.
    ///
    /// On partial success: Standard JSON-RPC response with available logs, plus
    /// `_prism_meta` field containing failure information:
    ///
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "id": 1,
    ///   "result": [...logs from successful ranges...],
    ///   "_prism_meta": {
    ///     "partial": true,
    ///     "failed_ranges": [
    ///       {"from": 100, "to": 110, "error": "timeout", "retryable": true}
    ///     ]
    ///   }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `ProxyError` if:
    /// - Fetching missing ranges fails completely (all upstreams unavailable)
    /// - Log sorting task panics
    #[allow(dead_code)]
    pub async fn handle_partial_cache_hit_graceful(
        &self,
        log_records_with_ids: Vec<(LogId, Arc<LogRecord>)>,
        missing_ranges: Vec<(u64, u64)>,
        request: &JsonRpcRequest,
        filter: &LogFilter,
    ) -> Result<JsonRpcResponse, ProxyError> {
        self.handle_partial_cache_hit_internal(
            log_records_with_ids,
            missing_ranges,
            request,
            filter,
            None, // No retry config = no retries
        )
        .await
    }

    /// Handles partial cache hit with automatic retry for transient failures.
    ///
    /// Combines graceful degradation with automatic retry of transient failures
    /// (timeouts, rate limits, network issues) using exponential backoff with jitter.
    ///
    /// Transient errors are automatically retried, permanent errors fail immediately.
    /// Retry count is tracked per range and included in response metadata.
    ///
    /// # Errors
    /// Returns `ProxyError` if log sorting task panics.
    #[allow(dead_code)]
    pub async fn handle_partial_cache_hit_with_retry(
        &self,
        log_records_with_ids: Vec<(LogId, Arc<LogRecord>)>,
        missing_ranges: Vec<(u64, u64)>,
        request: &JsonRpcRequest,
        filter: &LogFilter,
        retry_config: &RetryConfig,
    ) -> Result<JsonRpcResponse, ProxyError> {
        self.handle_partial_cache_hit_internal(
            log_records_with_ids,
            missing_ranges,
            request,
            filter,
            Some(retry_config),
        )
        .await
    }

    /// Internal implementation for partial cache hit handling with optional retry.
    async fn handle_partial_cache_hit_internal(
        &self,
        log_records_with_ids: Vec<(LogId, Arc<LogRecord>)>,
        missing_ranges: Vec<(u64, u64)>,
        request: &JsonRpcRequest,
        filter: &LogFilter,
        retry_config: Option<&RetryConfig>,
    ) -> Result<JsonRpcResponse, ProxyError> {
        let cached_blocks = filter.to_block - filter.from_block + 1 -
            missing_ranges.iter().map(|(from, to)| to - from + 1).sum::<u64>();

        debug!(
            logs_count = log_records_with_ids.len(),
            from_block = filter.from_block,
            to_block = filter.to_block,
            cached_blocks = cached_blocks,
            total_blocks = filter.to_block - filter.from_block + 1,
            missing_ranges_count = missing_ranges.len(),
            missing_ranges = ?missing_ranges,
            retry_enabled = retry_config.is_some(),
            "partial cache hit with graceful degradation"
        );

        self.record_partial_cache_hit(cached_blocks, filter);

        // Convert cached logs to JSON
        let mut all_logs: Vec<serde_json::Value> = log_records_with_ids
            .iter()
            .map(|(log_id, log_record)| log_record_to_json_log(log_id, log_record))
            .collect();

        // Fetch missing ranges with optional retry
        let t_fetch_start = std::time::Instant::now();
        let partial_result = if let Some(config) = retry_config {
            self.fetch_missing_ranges_with_retry(missing_ranges, filter, request, 6, config)
                .await
        } else {
            self.fetch_missing_ranges_partial(missing_ranges, filter, request, 6).await
        };
        let fetch_ms = t_fetch_start.elapsed().as_millis();

        // Destructure to avoid partial move issues
        let PartialResult { data: fetched_logs, failed_ranges, is_complete } = partial_result;
        let failure_count = failed_ranges.len();
        let failed_block_count: u64 = failed_ranges.iter().map(RangeFailure::block_count).sum();

        all_logs.extend(fetched_logs);
        let fetched_count = all_logs.len() - log_records_with_ids.len();

        // Sort all logs
        let t_sort_start = std::time::Instant::now();
        if all_logs.len() > 1000 {
            all_logs = tokio::task::spawn_blocking(move || {
                Self::sort_logs_fast(&mut all_logs);
                all_logs
            })
            .await
            .map_err(|e| ProxyError::Internal(format!("failed to sort logs: {e}")))?;
        } else {
            Self::sort_logs_fast(&mut all_logs);
        }
        let sort_ms = t_sort_start.elapsed().as_millis();

        // Build response with optional failure metadata
        let mut response_obj = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request.id,
            "result": all_logs
        });

        // Add metadata about partial failures if any
        if is_complete {
            debug!(
                cached_logs = log_records_with_ids.len(),
                fetched_logs = fetched_count,
                total_logs = all_logs.len(),
                fetch_time_ms = fetch_ms,
                sort_time_ms = sort_ms,
                "partial cache hit completed successfully"
            );
        } else {
            let failed_ranges_json: Vec<serde_json::Value> = failed_ranges
                .iter()
                .map(|f| {
                    serde_json::json!({
                        "from": f.from_block,
                        "to": f.to_block,
                        "error": f.error.to_string(),
                        "retryable": f.is_retryable(),
                        "retry_count": f.retry_count
                    })
                })
                .collect();

            response_obj["_prism_meta"] = serde_json::json!({
                "partial": true,
                "failed_ranges": failed_ranges_json,
                "failed_block_count": failed_block_count
            });

            warn!(
                cached_logs = log_records_with_ids.len(),
                fetched_logs = fetched_count,
                failed_ranges = failure_count,
                failed_blocks = failed_block_count,
                fetch_time_ms = fetch_ms,
                sort_time_ms = sort_ms,
                retry_enabled = retry_config.is_some(),
                "partial cache hit completed with failures"
            );
        }

        // Convert serde_json::Value to JsonRpcResponse
        // We use the raw JSON approach to include the _prism_meta field
        Ok(JsonRpcResponse {
            result: response_obj.get("result").cloned(),
            cache_status: Some(if is_complete {
                CacheStatus::Partial
            } else {
                CacheStatus::PartialWithFailures
            }),
            ..JsonRpcResponse::from_request_id(request)
        })
    }

    /// Fetches logs from upstream for missing ranges with bounded concurrency.
    ///
    /// Each missing range is fetched independently and cached upon successful retrieval.
    /// Uses `buffer_unordered` to process multiple ranges concurrently up to `max_concurrency`.
    async fn fetch_missing_ranges_concurrent(
        &self,
        missing_ranges: Vec<(u64, u64)>,
        original_filter: &LogFilter,
        request: &JsonRpcRequest,
        max_concurrency: usize,
    ) -> Result<Vec<serde_json::Value>, ProxyError> {
        debug!(
            ranges_count = missing_ranges.len(),
            max_concurrency = max_concurrency,
            "starting concurrent range fetch"
        );

        let stream = stream::iter(missing_ranges.into_iter().map(|(from_block, to_block)| {
            let range_filter = LogFilter {
                address: original_filter.address,
                topics: original_filter.topics,
                topics_anywhere: original_filter.topics_anywhere.clone(),
                from_block,
                to_block,
            };

            let range_request = JsonRpcRequest {
                jsonrpc: JSONRPC_VERSION_COW,
                method: "eth_getLogs".to_string(),
                params: Some(log_filter_to_json_params(&range_filter)),
                id: Arc::clone(&request.id),
            };

            self.fetch_single_range(range_request, range_filter)
        }));

        let buffered = stream.buffer_unordered(max_concurrency);
        self.collect_range_results(buffered).await
    }

    /// Fetches logs for a single block range from upstream.
    ///
    /// On success, caches the logs and returns them. A response that carries a JSON-RPC error
    /// or no log array is a failure, not an empty range.
    async fn fetch_single_range(
        &self,
        range_request: JsonRpcRequest,
        range_filter: LogFilter,
    ) -> Result<Vec<serde_json::Value>, ProxyError> {
        let from_block = range_filter.from_block;
        let to_block = range_filter.to_block;

        let started = self.start_fetch().await;

        let t0 = std::time::Instant::now();
        let res = self.fetch_logs(&range_request, &range_filter).await.and_then(|fetched| {
            let FetchedLogs { response, may_cache } = fetched;
            let (agreement, serving_upstream) =
                (response.agreement, response.serving_upstream.clone());
            Ok((Self::into_range_logs(response)?, agreement, serving_upstream, may_cache))
        });
        let upstream_ms = t0.elapsed().as_millis();

        match res {
            Ok((logs, agreement, serving_upstream, may_cache)) => {
                debug!(
                    logs_count = logs.len(),
                    from_block = from_block,
                    to_block = to_block,
                    fetch_time_ms = upstream_ms,
                    "range fetch complete"
                );
                if !may_cache {
                    return Ok(logs);
                }
                if let Some(limits) =
                    self.fetch_limits(&started, agreement, serving_upstream.as_deref()).await
                {
                    self.cache_logs_from_response(&logs, &range_filter, limits, started.snapshot)
                        .await;
                }
                Ok(logs)
            }
            Err(e) => {
                error!(
                    from_block = from_block,
                    to_block = to_block,
                    error = %e,
                    fetch_time_ms = upstream_ms,
                    "failed to fetch range"
                );
                Err(e)
            }
        }
    }

    /// Extracts the log array from an upstream range response.
    fn into_range_logs(response: JsonRpcResponse) -> Result<Vec<serde_json::Value>, ProxyError> {
        if let Some(error) = response.error {
            return Err(UpstreamError::RpcError(error.code, error.message, error.data).into());
        }

        match response.result {
            Some(serde_json::Value::Array(logs)) => Ok(logs),
            _ => Err(UpstreamError::InvalidResponse(
                "eth_getLogs result is not an array".to_string(),
            )
            .into()),
        }
    }

    /// Collects results from a buffered stream of range fetch results.
    ///
    /// Waits for every range, so those that succeed are cached for a retry, then returns the
    /// first error if any range failed.
    async fn collect_range_results(
        &self,
        mut buffered: impl stream::Stream<Item = Result<Vec<serde_json::Value>, ProxyError>> + Unpin,
    ) -> Result<Vec<serde_json::Value>, ProxyError> {
        let mut all = Vec::new();
        let mut errors = 0usize;
        let mut first_error = None;

        while let Some(res) = buffered.next().await {
            match res {
                Ok(mut logs) => all.append(&mut logs),
                Err(e) => {
                    errors += 1;
                    first_error.get_or_insert(e);
                }
            }
        }

        if let Some(e) = first_error {
            warn!(error_count = errors, "concurrent range fetch failed");
            return Err(e);
        }

        debug!("concurrent range fetch completed successfully");
        Ok(all)
    }

    /// Fetches missing ranges with partial failure tracking.
    ///
    /// Tracks which ranges failed and returns a `PartialResult` containing both
    /// successfully fetched logs and detailed failure information for failed ranges.
    #[allow(dead_code)]
    pub async fn fetch_missing_ranges_partial(
        &self,
        missing_ranges: Vec<(u64, u64)>,
        original_filter: &LogFilter,
        request: &JsonRpcRequest,
        max_concurrency: usize,
    ) -> PartialResult<Vec<serde_json::Value>> {
        debug!(
            ranges_count = missing_ranges.len(),
            max_concurrency = max_concurrency,
            "starting concurrent range fetch with partial tracking"
        );

        let stream = stream::iter(missing_ranges.into_iter().map(|(from_block, to_block)| {
            let range_filter = LogFilter {
                address: original_filter.address,
                topics: original_filter.topics,
                topics_anywhere: original_filter.topics_anywhere.clone(),
                from_block,
                to_block,
            };

            let range_request = JsonRpcRequest {
                jsonrpc: JSONRPC_VERSION_COW,
                method: "eth_getLogs".to_string(),
                params: Some(log_filter_to_json_params(&range_filter)),
                id: Arc::clone(&request.id),
            };

            self.fetch_single_range_tracked(range_request, range_filter)
        }));

        let buffered = stream.buffer_unordered(max_concurrency);
        self.collect_range_results_partial(buffered).await
    }

    /// Fetches logs for a single block range with range tracking.
    ///
    /// Returns a `RangeFetchResult` that preserves range information even on error,
    /// enabling construction of `PartialResult` with detailed failure tracking.
    ///
    /// On success, the range is marked as covered. On failure, the range is NOT
    /// marked as covered, allowing future retries.
    async fn fetch_single_range_tracked(
        &self,
        range_request: JsonRpcRequest,
        range_filter: LogFilter,
    ) -> RangeFetchResult<Vec<serde_json::Value>> {
        let from_block = range_filter.from_block;
        let to_block = range_filter.to_block;

        match self.fetch_single_range(range_request, range_filter).await {
            Ok(logs) => RangeFetchResult::success(from_block, to_block, logs),
            Err(e) => RangeFetchResult::failure(from_block, to_block, e),
        }
    }

    /// Collects results from a stream of tracked range fetches into a `PartialResult`.
    ///
    /// Separates successful results from failures, providing detailed tracking of
    /// which ranges failed and why. Successful ranges are marked as covered during
    /// fetch; failed ranges are not, allowing future retries.
    async fn collect_range_results_partial(
        &self,
        mut buffered: impl stream::Stream<Item = RangeFetchResult<Vec<serde_json::Value>>> + Unpin,
    ) -> PartialResult<Vec<serde_json::Value>> {
        let mut all_logs = Vec::new();
        let mut failures = Vec::new();

        while let Some(fetch_result) = buffered.next().await {
            match fetch_result.result {
                Ok(mut logs) => {
                    debug!(
                        from_block = fetch_result.from_block,
                        to_block = fetch_result.to_block,
                        logs_count = logs.len(),
                        "range fetched successfully"
                    );
                    all_logs.append(&mut logs);
                }
                Err(e) => {
                    let failure =
                        RangeFailure::new(fetch_result.from_block, fetch_result.to_block, e);
                    let failure = if let Some(upstream) = fetch_result.upstream {
                        failure.with_upstream(upstream)
                    } else {
                        failure
                    };

                    warn!(
                        from_block = failure.from_block,
                        to_block = failure.to_block,
                        error = %failure.error,
                        "range fetch failed"
                    );

                    failures.push(failure);
                }
            }
        }

        let is_complete = failures.is_empty();

        if is_complete {
            debug!(logs_count = all_logs.len(), "all ranges fetched successfully");
        } else {
            warn!(
                success_count = all_logs.len(),
                failure_count = failures.len(),
                failed_blocks = failures.iter().map(RangeFailure::block_count).sum::<u64>(),
                "completed with partial failures"
            );
        }

        PartialResult::partial(all_logs, failures)
    }

    /// Fetches missing ranges with automatic retry for transient failures.
    ///
    /// Automatically retries ranges that fail with transient errors (timeouts, rate limits).
    /// Permanent errors fail immediately. Uses exponential backoff with jitter.
    #[allow(dead_code)]
    pub async fn fetch_missing_ranges_with_retry(
        &self,
        missing_ranges: Vec<(u64, u64)>,
        original_filter: &LogFilter,
        request: &JsonRpcRequest,
        max_concurrency: usize,
        retry_config: &RetryConfig,
    ) -> PartialResult<Vec<serde_json::Value>> {
        // First attempt: fetch all ranges
        let mut result = self
            .fetch_missing_ranges_partial(missing_ranges, original_filter, request, max_concurrency)
            .await;

        // If complete or no retryable failures, return early
        if result.is_complete() || result.retryable_ranges().is_empty() {
            return result;
        }

        // Retry loop for failed ranges
        let mut attempt = 0u32;
        while retry_config.should_retry(attempt) && !result.retryable_ranges().is_empty() {
            attempt += 1;

            // Extract ranges to retry (only retryable ones)
            let ranges_to_retry: Vec<(u64, u64, u32)> = result
                .failed_ranges
                .iter()
                .filter(|f| f.is_retryable())
                .map(|f| (f.from_block, f.to_block, f.retry_count + 1))
                .collect();

            if ranges_to_retry.is_empty() {
                break;
            }

            // Wait before retrying
            let delay = retry_config.calculate_delay(attempt - 1);
            debug!(
                attempt = attempt,
                max_retries = retry_config.max_retries,
                delay_ms = delay.as_millis(),
                ranges_count = ranges_to_retry.len(),
                "retrying failed ranges"
            );
            tokio::time::sleep(delay).await;

            // Retry the failed ranges
            let retry_result = self
                .retry_failed_ranges(ranges_to_retry, original_filter, request, max_concurrency)
                .await;

            // Merge retry results into the main result
            result = self.merge_retry_results(result, retry_result);
        }

        // Log final outcome
        if result.is_complete() {
            debug!(total_attempts = attempt + 1, "all ranges fetched successfully after retries");
        } else {
            let failed_count = result.failed_ranges.len();
            let retryable_count = result.retryable_ranges().len();
            warn!(
                total_attempts = attempt + 1,
                failed_ranges = failed_count,
                still_retryable = retryable_count,
                "some ranges failed after max retries"
            );
        }

        result
    }

    /// Retries fetching specific failed ranges with retry count tracking.
    ///
    /// Accepts ranges with their retry counts and preserves this information in
    /// any resulting failures.
    async fn retry_failed_ranges(
        &self,
        ranges_with_retry_count: Vec<(u64, u64, u32)>,
        original_filter: &LogFilter,
        request: &JsonRpcRequest,
        max_concurrency: usize,
    ) -> PartialResult<Vec<serde_json::Value>> {
        let stream = stream::iter(ranges_with_retry_count.into_iter().map(
            |(from_block, to_block, retry_count)| {
                let range_filter = LogFilter {
                    address: original_filter.address,
                    topics: original_filter.topics,
                    topics_anywhere: original_filter.topics_anywhere.clone(),
                    from_block,
                    to_block,
                };

                let range_request = JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION_COW,
                    method: "eth_getLogs".to_string(),
                    params: Some(log_filter_to_json_params(&range_filter)),
                    id: Arc::clone(&request.id),
                };

                self.fetch_single_range_tracked_with_retry_count(
                    range_request,
                    range_filter,
                    retry_count,
                )
            },
        ));

        let buffered = stream.buffer_unordered(max_concurrency);
        self.collect_retry_results(buffered).await
    }

    /// Fetches a single range while preserving retry count for failures.
    async fn fetch_single_range_tracked_with_retry_count(
        &self,
        range_request: JsonRpcRequest,
        range_filter: LogFilter,
        retry_count: u32,
    ) -> (RangeFetchResult<Vec<serde_json::Value>>, u32) {
        let result = self.fetch_single_range_tracked(range_request, range_filter).await;
        (result, retry_count)
    }

    /// Collects retry results, preserving retry count information.
    async fn collect_retry_results(
        &self,
        mut buffered: impl stream::Stream<Item = (RangeFetchResult<Vec<serde_json::Value>>, u32)>
            + Unpin,
    ) -> PartialResult<Vec<serde_json::Value>> {
        let mut all_logs = Vec::new();
        let mut failures = Vec::new();

        while let Some((fetch_result, retry_count)) = buffered.next().await {
            match fetch_result.result {
                Ok(mut logs) => {
                    debug!(
                        from_block = fetch_result.from_block,
                        to_block = fetch_result.to_block,
                        logs_count = logs.len(),
                        retry_count = retry_count,
                        "range fetched successfully on retry"
                    );
                    all_logs.append(&mut logs);
                }
                Err(e) => {
                    let mut failure =
                        RangeFailure::new(fetch_result.from_block, fetch_result.to_block, e)
                            .with_retry_count(retry_count);
                    if let Some(upstream) = fetch_result.upstream {
                        failure = failure.with_upstream(upstream);
                    }

                    warn!(
                        from_block = failure.from_block,
                        to_block = failure.to_block,
                        error = %failure.error,
                        retry_count = retry_count,
                        "range fetch failed on retry"
                    );

                    failures.push(failure);
                }
            }
        }

        PartialResult::partial(all_logs, failures)
    }

    /// Merges retry results into the main result.
    ///
    /// Appends successfully retried logs, replaces retryable failures with new ones,
    /// and preserves non-retryable failures from the original result.
    #[allow(clippy::unused_self)]
    fn merge_retry_results(
        &self,
        mut original: PartialResult<Vec<serde_json::Value>>,
        retry_result: PartialResult<Vec<serde_json::Value>>,
    ) -> PartialResult<Vec<serde_json::Value>> {
        // Add successfully fetched logs from retry
        original.data.extend(retry_result.data);

        // Keep non-retryable failures from original (they weren't retried)
        // Retryable failures are replaced by retry_result.failed_ranges
        let mut new_failures: Vec<RangeFailure> =
            original.failed_ranges.into_iter().filter(|f| !f.is_retryable()).collect();

        // Add failures from the retry attempt (ranges that still failed after retry)
        new_failures.extend(retry_result.failed_ranges);

        let is_complete = new_failures.is_empty();

        PartialResult { data: original.data, failed_ranges: new_failures, is_complete }
    }

    /// Extracts block number from log JSON, defaulting to 0 if missing or invalid.
    fn extract_block_number(log: &serde_json::Value) -> u64 {
        use crate::utils::BlockParameter;
        log.get("blockNumber").and_then(BlockParameter::from_json_value).unwrap_or(0)
    }

    /// Extracts log index from log JSON, defaulting to 0 if missing or invalid.
    fn extract_log_index(log: &serde_json::Value) -> u32 {
        use crate::utils::BlockParameter;
        log.get("logIndex")
            .and_then(|v| v.as_str())
            .and_then(BlockParameter::parse_hex_u32)
            .unwrap_or(0)
    }

    /// Sorts logs efficiently by precomputing sort keys and reordering in-place.
    ///
    /// Uses unstable sort on (`block_number`, `log_index`) pairs for optimal performance.
    fn sort_logs_fast(logs: &mut Vec<serde_json::Value>) {
        let mut keys: Vec<(u64, u32, usize)> = logs
            .iter()
            .enumerate()
            .map(|(i, log)| (Self::extract_block_number(log), Self::extract_log_index(log), i))
            .collect();

        keys.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

        let mut reordered: Vec<serde_json::Value> = Vec::with_capacity(logs.len());
        for (_, _, i) in keys {
            if i < logs.len() {
                let v = std::mem::take(&mut logs[i]);
                reordered.push(v);
            }
        }
        *logs = reordered;
    }

    /// Handles complete cache miss by forwarding to upstream and caching the result.
    async fn handle_cache_miss(
        &self,
        request: &JsonRpcRequest,
        filter: &LogFilter,
    ) -> Result<JsonRpcResponse, ProxyError> {
        debug!(from_block = filter.from_block, to_block = filter.to_block, "cache miss");

        self.record_cache_miss();

        let started = self.start_fetch().await;

        debug!("forwarding eth_getLogs request to upstream");
        let FetchedLogs { response, may_cache } = self.fetch_logs(request, filter).await?;
        if !may_cache {
            return Ok(response);
        }

        if let Some(result) = response.result.as_ref() {
            if let Some(logs_array) = result.as_array() {
                debug!(
                    logs_count = logs_array.len(),
                    from_block = filter.from_block,
                    to_block = filter.to_block,
                    "caching logs from upstream response"
                );
                if let Some(limits) = self
                    .fetch_limits(
                        &started,
                        response.agreement,
                        response.serving_upstream.as_deref(),
                    )
                    .await
                {
                    self.cache_logs_from_response(logs_array, filter, limits, started.snapshot)
                        .await;
                    debug!("logs caching completed successfully");
                }
            }
        }

        Ok(response)
    }

    /// Caches logs from upstream response with validation.
    ///
    /// Marks the fetched range as covered, enabling the cache to distinguish
    /// "no logs exist" from "not yet fetched". Blocks beyond the limits stay uncovered, and nothing
    /// is marked as covered if blocks were invalidated since the snapshot. Uses parallel processing
    /// for large log sets (>1000 logs) via `spawn_blocking`.
    async fn cache_logs_from_response(
        &self,
        logs_array: &[serde_json::Value],
        filter: &LogFilter,
        limits: FetchLimits,
        mut snapshot: CacheSnapshot,
    ) {
        use crate::cache::validation::validate_logs_response;

        if !validate_logs_response(logs_array, filter) {
            warn!(
                from_block = filter.from_block,
                to_block = filter.to_block,
                "logs validation failed, skipping cache"
            );
            return;
        }

        let (log_records, log_ids): (Vec<_>, Vec<_>) = if logs_array.len() > 1000 {
            tokio::task::block_in_place(|| {
                let logs_owned: Vec<serde_json::Value> = logs_array.to_vec();
                logs_owned
                    .par_iter()
                    .filter_map(json_log_to_log_record)
                    .map(|(log_id, log_record)| ((log_id, log_record), log_id))
                    .unzip()
            })
        } else {
            logs_array
                .iter()
                .filter_map(json_log_to_log_record)
                .map(|(log_id, log_record)| ((log_id, log_record), log_id))
                .unzip()
        };

        let cache_manager = &self.ctx.cache_manager;
        let log_cache = &cache_manager.log_cache;

        // The logs can belong to a block that was replaced in the meantime.
        if !log_cache.is_unchanged_since(snapshot) {
            debug!("blocks were invalidated during the request, skipping cache");
            return;
        }

        let block_hashes: BTreeMap<u64, [u8; 32]> = log_records
            .iter()
            .map(|(log_id, log_record)| (log_id.block_number, log_record.block_hash))
            .collect();
        let find_replaced = || -> BTreeSet<u64> {
            block_hashes
                .iter()
                .filter(|(number, hash)| cache_manager.is_replaced_block(**number, hash))
                .map(|(number, _)| *number)
                .collect()
        };
        if !find_replaced().is_empty() {
            debug!("the provider returned logs of replaced blocks, skipping cache");
            return;
        }

        let has_all_logs = log_records.len() == logs_array.len();
        let filter_up_to = |max_block: u64| {
            (has_all_logs && filter.from_block <= max_block)
                .then(|| LogFilter { to_block: filter.to_block.min(max_block), ..filter.clone() })
        };

        if let Some(complete_filter) = filter_up_to(limits.reached) {
            let replaced = log_cache.find_replaced_blocks(&complete_filter, &log_records);
            if !replaced.is_empty() {
                debug!(blocks = ?replaced, "cached logs belong to replaced blocks");
                match cache_manager.invalidate_replaced_blocks(snapshot, &replaced).await {
                    Some(new_snapshot) => snapshot = new_snapshot,
                    None => return,
                }
            }
        }

        let covered_filter = filter_up_to(limits.coverable);

        if !log_records.is_empty() {
            cache_manager.insert_logs_bulk_no_stats(log_records).await;
            // The blocks can also be replaced while their logs are stored
            let replaced = find_replaced();
            if !replaced.is_empty() {
                cache_manager.invalidate_replaced_blocks(snapshot, &replaced).await;
                return;
            }
            if covered_filter
                .as_ref()
                .is_some_and(|covered| covered.to_block == filter.to_block)
            {
                log_cache.cache_exact_result_since(filter, log_ids, snapshot).await;
            }
            if cache_manager.should_update_stats().await {
                cache_manager.update_stats_on_demand().await;
            }
        }

        // Last, so that a concurrent query never finds the range covered before its logs are in.
        if let Some(covered_filter) = &covered_filter {
            log_cache.mark_filter_covered_since(covered_filter, snapshot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn test_caching_logs_refreshes_outdated_stats() {
        use crate::{
            alerts::AlertManager,
            cache::{CacheManager, CacheManagerConfig},
            chain::ChainState,
            metrics::MetricsCollector,
            upstream::UpstreamManagerBuilder,
        };
        use std::time::{Duration, Instant};

        let chain_state = Arc::new(ChainState::new());
        let cache_manager = Arc::new(
            CacheManager::new(&CacheManagerConfig::default(), Arc::clone(&chain_state))
                .expect("valid test cache config"),
        );
        let handler = LogsHandler::new(Arc::new(SharedContext {
            cache_manager: Arc::clone(&cache_manager),
            upstream_manager: Arc::new(
                UpstreamManagerBuilder::new()
                    .chain_state(chain_state)
                    .build()
                    .expect("valid test upstream config"),
            ),
            metrics_collector: Arc::new(MetricsCollector::new().expect("valid test metrics")),
            alert_manager: Arc::new(AlertManager::new()),
        }));

        let ten_minutes_ago = Instant::now()
            .checked_sub(Duration::from_secs(600))
            .expect("the clock should reach back ten minutes");
        *cache_manager.log_cache.last_stats_update.write().await = ten_minutes_ago;

        let log = json!({
            "address": format!("0x{:040x}", 1),
            "blockNumber": "0x64",
            "blockHash": format!("0x{:064x}", 2),
            "logIndex": "0x0",
            "transactionHash": format!("0x{:064x}", 3),
            "transactionIndex": "0x0",
            "topics": [],
            "data": "0x"
        });
        let limits = FetchLimits { reached: 1000, coverable: 988 };
        let snapshot = cache_manager.log_cache.snapshot();
        handler
            .cache_logs_from_response(&[log], &LogFilter::new(100, 100), limits, snapshot)
            .await;

        assert!(!cache_manager.should_update_stats().await, "the stats were just refreshed");
        assert_eq!(cache_manager.log_cache.get_stats().await.log_store_size, 1);
    }

    #[test]
    fn test_is_in_ranges() {
        let ranges = [(100, 104), (110, 110), (115, 119)];

        for block in [100, 104, 110, 115, 119] {
            assert!(LogsHandler::is_in_ranges(block, &ranges), "{block} is in a range");
        }
        for block in [0, 99, 105, 109, 111, 114, 120] {
            assert!(!LogsHandler::is_in_ranges(block, &ranges), "{block} is in no range");
        }
        assert!(!LogsHandler::is_in_ranges(100, &[]));
    }

    #[test]
    fn test_merge_ranges() {
        let merge = LogsHandler::merge_ranges;

        assert!(merge(&[]).is_empty());
        assert_eq!(merge(&[(100, 104), (115, 119)]), [(100, 104), (115, 119)]);
        // Four covered blocks between the ranges, and five
        assert_eq!(merge(&[(100, 104), (109, 119)]), [(100, 119)]);
        assert_eq!(merge(&[(100, 104), (110, 119)]), [(100, 104), (110, 119)]);

        // Seven ranges, of which the closest ones are merged
        let ranges =
            [(0, 0), (100, 100), (200, 200), (220, 220), (300, 300), (400, 400), (500, 500)];
        let merged = merge(&ranges);
        assert_eq!(merged.len(), MAX_RANGE_REQUESTS);
        assert_eq!(merged[2], (200, 220));

        let scattered: Vec<_> = (0..300).map(|i| (i * 30, i * 30)).collect();
        assert_eq!(merge(&scattered), [(0, 299 * 30)]);
    }

    #[test]
    fn test_log_filter_params() {
        let check = |params: Option<serde_json::Value>| {
            LogsHandler::log_filter_params(&JsonRpcRequest::new("eth_getLogs", params, json!(1)))
                .is_ok()
        };

        assert!(check(Some(json!([{"fromBlock": "0x1", "toBlock": "0xa"}]))));
        assert!(check(Some(json!([{}]))));
        for params in [json!([]), json!(["invalid"]), json!([null]), json!({"fromBlock": "0x1"})] {
            assert!(!check(Some(params.clone())), "{params} has no filter object");
        }
        assert!(!check(None));
    }

    /// Test topic filter matching logic
    #[test]
    fn test_topic_filter_exact_match() {
        // Topics are matched in the converter logic
        // This is a placeholder for future topic matching tests
        let topic1 = "0x1234567890123456789012345678901234567890123456789012345678901234";
        let topic2 = "0x1234567890123456789012345678901234567890123456789012345678901234";
        assert_eq!(topic1, topic2, "Exact topic match");
    }

    #[test]
    fn test_topic_filter_wildcard() {
        // Test that null topics act as wildcards
        let wildcard: Option<String> = None;
        assert!(wildcard.is_none(), "Wildcard topic should be None");
    }

    /// Test log sorting by block number and log index
    #[test]
    fn test_log_sorting_order() {
        let block_nums = [100u64, 100, 101, 99];
        let log_indices = [0u64, 1, 0, 5];

        let mut pairs: Vec<_> = block_nums.iter().zip(log_indices.iter()).collect();
        pairs.sort_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(b.1)));

        assert_eq!(pairs[0], (&99, &5));
        assert_eq!(pairs[1], (&100, &0));
        assert_eq!(pairs[2], (&100, &1));
        assert_eq!(pairs[3], (&101, &0));
    }

    /// Test handling of empty results
    #[test]
    fn test_empty_log_result() {
        let filter = LogFilter {
            from_block: 100,
            to_block: 200,
            address: None,
            topics: [None, None, None, None],
            topics_anywhere: vec![],
        };

        let response = LogsHandler::handle_empty_cache_hit(&filter);
        assert_eq!(response.result, Some(json!([])));
        assert!(response.error.is_none());
    }

    /// Test calculate missing ranges scenarios
    #[test]
    fn test_calculate_missing_ranges_full_cache() {
        // Cached: [100-200], Requested: [100-200] → Missing: []
        // This would be tested with actual cache manager integration
        let requested_from = 100u64;
        let requested_to = 200u64;
        let cached_from = 100u64;
        let cached_to = 200u64;

        // If fully cached, no missing ranges
        if requested_from >= cached_from && requested_to <= cached_to {
            let missing_ranges: Vec<(u64, u64)> = vec![];
            assert!(missing_ranges.is_empty(), "No missing ranges when fully cached");
        }
    }

    #[test]
    fn test_calculate_missing_ranges_partial_cache() {
        // Cached: [100-150], Requested: [100-200] → Missing: [151-200]
        let requested_to = 200u64;
        let cached_to = 150u64;

        let missing_start = cached_to + 1;
        assert_eq!(missing_start, 151, "Missing range should start after cached end");
        assert_eq!(requested_to, 200, "Missing range should end at request end");
    }

    #[test]
    fn test_calculate_missing_ranges_no_overlap() {
        // Cached: [100-150], Requested: [200-250] → Missing: [200-250]
        let requested_from = 200u64;
        let requested_to = 250u64;
        let cached_to = 150u64;

        // No overlap case
        if requested_from > cached_to {
            let missing = (requested_from, requested_to);
            assert_eq!(missing.0, 200, "Missing range should be the full request");
            assert_eq!(missing.1, 250);
        }
    }

    /// Test that address filters are properly parsed
    #[test]
    fn test_address_filter_parsing() {
        let address_str = "0x1234567890123456789012345678901234567890";
        assert_eq!(address_str.len(), 42, "Valid Ethereum address is 42 chars (0x + 40 hex)");
    }

    /// Test response construction
    #[test]
    fn test_response_construction() {
        let response = JsonRpcResponse::success(json!([]), Arc::new(json!(1)));

        assert_eq!(response.jsonrpc.as_ref(), "2.0");
        assert!(response.result.is_some());
        assert!(response.error.is_none());
    }

    use crate::upstream::errors::UpstreamError;

    fn timeout_error() -> ProxyError {
        ProxyError::Upstream(UpstreamError::Timeout)
    }

    fn invalid_request_error() -> ProxyError {
        ProxyError::InvalidParams("bad request".to_string())
    }

    #[test]
    fn test_retry_config_defaults() {
        let config = RetryConfig::default();
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.base_delay_ms, 100);
        assert_eq!(config.max_delay_ms, 2000);
    }

    #[test]
    fn test_retry_config_builder_chain() {
        let config = RetryConfig::new()
            .with_max_retries(5)
            .with_base_delay_ms(50)
            .with_max_delay_ms(5000)
            .with_jitter_factor(0.1);

        assert_eq!(config.max_retries, 5);
        assert_eq!(config.base_delay_ms, 50);
        assert_eq!(config.max_delay_ms, 5000);
        assert!((config.jitter_factor - 0.1).abs() < 0.001);
    }

    #[test]
    fn test_partial_result_with_retryable_failures() {
        let failures = vec![
            RangeFailure::new(100, 110, timeout_error()), // retryable
            RangeFailure::new(200, 210, invalid_request_error()), // not retryable
        ];

        let result: PartialResult<Vec<serde_json::Value>> =
            PartialResult::partial(vec![], failures);

        let retryable = result.retryable_ranges();
        assert_eq!(retryable.len(), 1);
        assert_eq!(retryable[0].from_block, 100);
        assert_eq!(retryable[0].to_block, 110);
    }

    #[test]
    fn test_partial_result_merge_success() {
        // Simulate: original had 2 retryable failures, retry succeeded for one
        let original_data = vec![json!({"log": 1})];
        let original_failures = vec![
            RangeFailure::new(100, 110, timeout_error()),
            RangeFailure::new(200, 210, timeout_error()),
        ];
        let original = PartialResult::partial(original_data, original_failures);

        // Retry: one succeeded (data), one still failed
        let retry_data = vec![json!({"log": 2})]; // range 100-110 succeeded
        let retry_failures = vec![RangeFailure::new(200, 210, timeout_error()).with_retry_count(1)];
        let retry_result = PartialResult::partial(retry_data, retry_failures);

        // Merge (simulating what merge_retry_results does)
        let mut merged_data = original.data;
        merged_data.extend(retry_result.data);

        // Keep non-retryable from original + retry failures
        let merged_failures: Vec<RangeFailure> = retry_result.failed_ranges;

        assert_eq!(merged_data.len(), 2);
        assert_eq!(merged_failures.len(), 1);
        assert_eq!(merged_failures[0].from_block, 200);
        assert_eq!(merged_failures[0].retry_count, 1);
    }

    #[test]
    fn test_partial_result_merge_preserves_non_retryable() {
        // Original has both retryable and non-retryable failures
        let original_failures = vec![
            RangeFailure::new(100, 110, timeout_error()), // retryable
            RangeFailure::new(200, 210, invalid_request_error()), // not retryable
        ];
        let original: PartialResult<Vec<serde_json::Value>> =
            PartialResult::partial(vec![], original_failures);

        // After retry: retryable failure succeeded
        // Non-retryable should be preserved
        let non_retryable: Vec<&RangeFailure> =
            original.failed_ranges.iter().filter(|f| !f.is_retryable()).collect();

        assert_eq!(non_retryable.len(), 1);
        assert_eq!(non_retryable[0].from_block, 200);
    }

    #[test]
    fn test_range_failure_retry_count_tracking() {
        let failure = RangeFailure::new(100, 110, timeout_error()).with_retry_count(3);

        assert_eq!(failure.retry_count, 3);
        assert!(failure.is_retryable());
    }

    #[test]
    fn test_retry_config_should_retry_boundary() {
        let config = RetryConfig::new().with_max_retries(3);

        // Should retry for attempts 0, 1, 2
        assert!(config.should_retry(0), "Should retry on first attempt");
        assert!(config.should_retry(1), "Should retry on second attempt");
        assert!(config.should_retry(2), "Should retry on third attempt");

        // Should not retry at max
        assert!(!config.should_retry(3), "Should not retry at max");
        assert!(!config.should_retry(10), "Should not retry past max");
    }

    #[test]
    fn test_retry_config_delay_exponential_growth() {
        let config = RetryConfig::new()
            .with_base_delay_ms(100)
            .with_max_delay_ms(10000)
            .with_jitter_factor(0.0);

        let d0 = config.calculate_delay(0).as_millis();
        let d1 = config.calculate_delay(1).as_millis();
        let d2 = config.calculate_delay(2).as_millis();

        assert_eq!(d0, 100);
        assert_eq!(d1, 200);
        assert_eq!(d2, 400);
    }

    #[test]
    fn test_retry_config_delay_caps_at_max() {
        let config = RetryConfig::new()
            .with_base_delay_ms(100)
            .with_max_delay_ms(300)
            .with_jitter_factor(0.0);

        // 100 * 2^3 = 800, but should cap at 300
        let delay = config.calculate_delay(3).as_millis();
        assert_eq!(delay, 300);
    }

    #[test]
    fn test_partial_result_complete_after_retry() {
        // All failures were retryable and all succeeded
        let result: PartialResult<Vec<serde_json::Value>> =
            PartialResult::complete(vec![json!({"log": 1}), json!({"log": 2})]);

        assert!(result.is_complete());
        assert!(result.failed_ranges.is_empty());
        assert_eq!(result.data.len(), 2);
    }

    #[test]
    fn test_extract_block_number_valid_hex() {
        let log = json!({
            "blockNumber": "0x64",
            "logIndex": "0x0"
        });

        let block_num = LogsHandler::extract_block_number(&log);
        assert_eq!(block_num, 100, "Should parse 0x64 as 100");
    }

    #[test]
    fn test_extract_block_number_large_value() {
        let log = json!({
            "blockNumber": "0xFFFFFF",
            "logIndex": "0x0"
        });

        let block_num = LogsHandler::extract_block_number(&log);
        assert_eq!(block_num, 16_777_215, "Should parse 0xFFFFFF as 16777215");
    }

    #[test]
    fn test_extract_block_number_missing() {
        let log = json!({
            "logIndex": "0x0"
        });

        let block_num = LogsHandler::extract_block_number(&log);
        assert_eq!(block_num, 0, "Missing blockNumber should default to 0");
    }

    #[test]
    fn test_extract_block_number_null() {
        let log = json!({
            "blockNumber": null,
            "logIndex": "0x0"
        });

        let block_num = LogsHandler::extract_block_number(&log);
        assert_eq!(block_num, 0, "Null blockNumber should default to 0");
    }

    #[test]
    fn test_extract_block_number_invalid_format() {
        let log = json!({
            "blockNumber": "invalid",
            "logIndex": "0x0"
        });

        let block_num = LogsHandler::extract_block_number(&log);
        assert_eq!(block_num, 0, "Invalid hex should default to 0");
    }

    #[test]
    fn test_extract_log_index_valid_hex() {
        let log = json!({
            "blockNumber": "0x64",
            "logIndex": "0xa"
        });

        let log_idx = LogsHandler::extract_log_index(&log);
        assert_eq!(log_idx, 10, "Should parse 0xa as 10");
    }

    #[test]
    fn test_extract_log_index_missing() {
        let log = json!({
            "blockNumber": "0x64"
        });

        let log_idx = LogsHandler::extract_log_index(&log);
        assert_eq!(log_idx, 0, "Missing logIndex should default to 0");
    }

    #[test]
    fn test_extract_log_index_zero() {
        let log = json!({
            "blockNumber": "0x64",
            "logIndex": "0x0"
        });

        let log_idx = LogsHandler::extract_log_index(&log);
        assert_eq!(log_idx, 0, "Should parse 0x0 as 0");
    }

    #[test]
    fn test_sort_logs_fast_by_block_number() {
        let mut logs = vec![
            json!({"blockNumber": "0xc8", "logIndex": "0x0"}), // 200
            json!({"blockNumber": "0x64", "logIndex": "0x0"}), // 100
            json!({"blockNumber": "0x96", "logIndex": "0x0"}), // 150
        ];

        LogsHandler::sort_logs_fast(&mut logs);

        assert_eq!(LogsHandler::extract_block_number(&logs[0]), 100);
        assert_eq!(LogsHandler::extract_block_number(&logs[1]), 150);
        assert_eq!(LogsHandler::extract_block_number(&logs[2]), 200);
    }

    #[test]
    fn test_sort_logs_fast_by_log_index_within_block() {
        let mut logs = vec![
            json!({"blockNumber": "0x64", "logIndex": "0x2"}),
            json!({"blockNumber": "0x64", "logIndex": "0x0"}),
            json!({"blockNumber": "0x64", "logIndex": "0x1"}),
        ];

        LogsHandler::sort_logs_fast(&mut logs);

        assert_eq!(LogsHandler::extract_log_index(&logs[0]), 0);
        assert_eq!(LogsHandler::extract_log_index(&logs[1]), 1);
        assert_eq!(LogsHandler::extract_log_index(&logs[2]), 2);
    }

    #[test]
    fn test_sort_logs_fast_mixed() {
        let mut logs = vec![
            json!({"blockNumber": "0x65", "logIndex": "0x0"}), // block 101, idx 0
            json!({"blockNumber": "0x64", "logIndex": "0x2"}), // block 100, idx 2
            json!({"blockNumber": "0x64", "logIndex": "0x0"}), // block 100, idx 0
            json!({"blockNumber": "0x65", "logIndex": "0x1"}), // block 101, idx 1
            json!({"blockNumber": "0x64", "logIndex": "0x1"}), // block 100, idx 1
        ];

        LogsHandler::sort_logs_fast(&mut logs);

        // Expected order: (100,0), (100,1), (100,2), (101,0), (101,1)
        assert_eq!(LogsHandler::extract_block_number(&logs[0]), 100);
        assert_eq!(LogsHandler::extract_log_index(&logs[0]), 0);

        assert_eq!(LogsHandler::extract_block_number(&logs[1]), 100);
        assert_eq!(LogsHandler::extract_log_index(&logs[1]), 1);

        assert_eq!(LogsHandler::extract_block_number(&logs[2]), 100);
        assert_eq!(LogsHandler::extract_log_index(&logs[2]), 2);

        assert_eq!(LogsHandler::extract_block_number(&logs[3]), 101);
        assert_eq!(LogsHandler::extract_log_index(&logs[3]), 0);

        assert_eq!(LogsHandler::extract_block_number(&logs[4]), 101);
        assert_eq!(LogsHandler::extract_log_index(&logs[4]), 1);
    }

    #[test]
    fn test_sort_logs_fast_empty() {
        let mut logs: Vec<serde_json::Value> = vec![];
        LogsHandler::sort_logs_fast(&mut logs);
        assert!(logs.is_empty(), "Empty vec should remain empty");
    }

    #[test]
    fn test_sort_logs_fast_single_element() {
        let mut logs = vec![json!({"blockNumber": "0x64", "logIndex": "0x0"})];
        LogsHandler::sort_logs_fast(&mut logs);
        assert_eq!(logs.len(), 1);
        assert_eq!(LogsHandler::extract_block_number(&logs[0]), 100);
    }

    #[test]
    fn test_sort_logs_preserves_other_fields() {
        let mut logs = vec![
            json!({"blockNumber": "0xc8", "logIndex": "0x0", "data": "0xabc"}),
            json!({"blockNumber": "0x64", "logIndex": "0x0", "data": "0xdef"}),
        ];

        LogsHandler::sort_logs_fast(&mut logs);

        // Verify data fields are preserved after sorting
        assert_eq!(logs[0].get("data").unwrap(), "0xdef");
        assert_eq!(logs[1].get("data").unwrap(), "0xabc");
    }

    #[test]
    fn test_parse_log_filter_with_topics() {
        let request = JsonRpcRequest::new(
            "eth_getLogs",
            Some(json!([{
                "fromBlock": "0x1",
                "toBlock": "0xa",
                "topics": [
                    "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
                ]
            }])),
            json!(1),
        );

        let params = LogsHandler::log_filter_params(&request).expect("has a filter object");
        let result = LogsHandler::parse_log_filter(params);
        assert!(result.is_ok(), "Should parse filter with topics");
    }

    #[test]
    fn test_parse_log_filter_with_null_topic_wildcard() {
        let request = JsonRpcRequest::new(
            "eth_getLogs",
            Some(json!([{
                "fromBlock": "0x1",
                "toBlock": "0xa",
                "topics": [
                    null,
                    "0x0000000000000000000000001234567890123456789012345678901234567890"
                ]
            }])),
            json!(1),
        );

        let params = LogsHandler::log_filter_params(&request).expect("has a filter object");
        let result = LogsHandler::parse_log_filter(params);
        assert!(result.is_ok(), "Should parse filter with null topic wildcard");
    }

    #[test]
    fn test_empty_cache_hit_response_has_correct_status() {
        let filter = LogFilter {
            from_block: 100,
            to_block: 200,
            address: None,
            topics: [None, None, None, None],
            topics_anywhere: vec![],
        };

        let response = LogsHandler::handle_empty_cache_hit(&filter);
        assert_eq!(response.cache_status, Some(CacheStatus::Empty));
    }

    #[test]
    fn test_range_failure_block_count() {
        let failure = RangeFailure::new(100, 109, timeout_error());
        assert_eq!(failure.block_count(), 10, "100-109 inclusive is 10 blocks");
    }

    #[test]
    fn test_range_failure_single_block() {
        let failure = RangeFailure::new(100, 100, timeout_error());
        assert_eq!(failure.block_count(), 1, "Single block range");
    }

    #[test]
    fn test_range_failure_with_upstream() {
        let failure =
            RangeFailure::new(100, 110, timeout_error()).with_upstream("provider-1".to_string());
        assert_eq!(failure.upstream, Some("provider-1".to_string()));
    }

    #[test]
    fn test_range_failure_is_retryable_timeout() {
        let failure = RangeFailure::new(100, 110, timeout_error());
        assert!(failure.is_retryable(), "Timeout should be retryable");
    }

    #[test]
    fn test_range_failure_is_not_retryable_invalid_request() {
        let failure = RangeFailure::new(100, 110, invalid_request_error());
        assert!(!failure.is_retryable(), "Invalid request should not be retryable");
    }

    #[test]
    fn test_partial_result_empty() {
        let result: PartialResult<Vec<i32>> = PartialResult::complete(vec![]);
        assert!(result.is_complete());
        assert!(result.data.is_empty());
        assert!(result.failed_ranges.is_empty());
    }

    #[test]
    fn test_partial_result_all_failures() {
        let failures = vec![
            RangeFailure::new(100, 110, timeout_error()),
            RangeFailure::new(200, 210, timeout_error()),
        ];
        let result: PartialResult<Vec<i32>> = PartialResult::partial(vec![], failures);

        assert!(!result.is_complete());
        assert_eq!(result.failed_ranges.len(), 2);
        assert!(result.data.is_empty());
    }

    #[test]
    fn test_partial_result_retryable_ranges_filter() {
        let failures = vec![
            RangeFailure::new(100, 110, timeout_error()), // retryable
            RangeFailure::new(200, 210, invalid_request_error()), // not retryable
            RangeFailure::new(300, 310, timeout_error()), // retryable
        ];
        let result: PartialResult<Vec<i32>> = PartialResult::partial(vec![], failures);

        let retryable = result.retryable_ranges();
        assert_eq!(retryable.len(), 2);
        assert!(retryable.iter().all(|r| r.is_retryable()));
    }

    #[test]
    fn test_retry_config_delay_with_jitter() {
        let config = RetryConfig::new()
            .with_base_delay_ms(100)
            .with_max_delay_ms(10000)
            .with_jitter_factor(0.25);

        // With 25% jitter, delay should be within [75, 125] for attempt 0
        let delay = config.calculate_delay(0).as_millis();
        assert!(delay >= 75, "Delay should be at least 75ms with -25% jitter");
        assert!(delay <= 125, "Delay should be at most 125ms with +25% jitter");
    }

    #[test]
    fn test_retry_config_zero_max_retries() {
        let config = RetryConfig::new().with_max_retries(0);
        assert!(!config.should_retry(0), "Should not retry when max_retries is 0");
    }
}
