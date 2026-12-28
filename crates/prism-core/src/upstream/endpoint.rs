use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, RwLock};

use crate::{
    cache::{reorg_manager::ReorgManager, CacheManager},
    metrics::{record_upstream_call_duration, record_upstream_error, UNANSWERED_AFTER},
    types::{JsonRpcRequest, JsonRpcResponse, UpstreamConfig, UpstreamHealth},
    upstream::{
        answers::{AnswerCheck, AnswerChecks, CheckedResponse, Consequences},
        calls::{Call, CallReason},
        circuit_breaker::{CircuitBreaker, CircuitBreakerState},
        consensus::ConsensusEngine,
        http_client::HttpClient,
        websocket::WebSocketHandler,
    },
};

use super::{errors::UpstreamError, router::extract_block_number};

/// Result of a health check with block number information.
#[derive(Debug, Clone)]
pub struct HealthCheckResult {
    pub is_healthy: bool,
    pub block_number: Option<u64>,
    /// How long the upstream took to answer or to fail. `None` if it was not asked, for example
    /// because its circuit breaker is open.
    pub latency_ms: Option<u64>,
}

impl HealthCheckResult {
    fn not_asked(is_healthy: bool) -> Self {
        Self { is_healthy, block_number: None, latency_ms: None }
    }
}

/// Entry in the health history log.
#[derive(Debug, Clone)]
pub struct HealthHistoryEntry {
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub healthy: bool,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
}

const HEALTH_HISTORY_SIZE: usize = 100;

/// Time-to-live for cached health status in milliseconds.
/// Health checks that occur within this window will use the cached value.
const HEALTH_CACHE_TTL_MS: u64 = 100;

/// How long an upstream is avoided, if there are others, after it reported a rate limit or took
/// too long for an expensive request.
const PAUSE_MS: u64 = 5_000;

/// How long an answer to [`UpstreamEndpoint::has_block`] is valid.
pub(super) const HEIGHT_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// How long [`UpstreamEndpoint::has_block`] waits for the upstream.
const HEIGHT_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// How long an upstream that does not offer `eth_getProof` is not asked for it again.
const PROOF_PAUSE_MS: u64 = 600_000;

/// Full nodes can prove the state of this many blocks. So if there is no proof for one of them, the
/// reason is not the age of the block.
const FULL_NODE_PROOFS: u64 = 128;

/// Milliseconds since the Unix epoch.
pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Represents an upstream RPC endpoint with health tracking, circuit breaker protection,
/// and WebSocket support for real-time chain updates.
///
/// This is the primary abstraction for communicating with external RPC providers.
/// It handles request routing, health monitoring, failure tracking, and automatic
/// recovery through circuit breaker patterns.
///
/// Implements singleflight pattern for health checks to prevent duplicate concurrent
/// requests to the same upstream.
pub struct UpstreamEndpoint {
    config: UpstreamConfig,
    /// Current weight. The one in `config` is the weight at the start
    weight: AtomicU32,
    health: Arc<RwLock<UpstreamHealth>>,
    circuit_breaker: Arc<CircuitBreaker>,
    answer_check: AnswerCheck,
    http_client: Arc<HttpClient>,
    websocket_handler: WebSocketHandler,
    /// Result of the last health check. Locked while a check is running
    last_health_check: Mutex<Option<HealthCheckResult>>,
    /// Number of finished health checks
    health_checks_finished: AtomicU64,
    health_history: Arc<RwLock<VecDeque<HealthHistoryEntry>>>,
    /// Cached health status to avoid lock contention on every request
    cached_is_healthy: AtomicBool,
    /// Timestamp (ms since epoch) when cached health was last updated
    health_cache_time: AtomicU64,
    /// Until when (ms since epoch) this upstream is avoided, see [`Self::should_be_avoided`]
    avoid_until: Arc<AtomicU64>,
    /// Until when (ms since epoch) this upstream is not asked for proofs
    without_proofs_until: AtomicU64,
    /// How far below the chain tip there was no proof, and until when (ms since epoch) this counts
    proof_limit: parking_lot::Mutex<Option<(u64, u64)>>,
    /// Requests that failed because of this upstream
    failed_requests: Arc<AtomicU64>,
    /// Highest block that this upstream is known to have. Also raised by new heads and answers
    height: Arc<AtomicU64>,
    /// When the upstream was last asked for its height by [`Self::has_block`]
    last_height_check: Mutex<Option<Instant>>,
    /// Whether the chain ID of the upstream was compared with the configured one
    is_chain_id_checked: AtomicBool,
    /// The chain ID that the upstream reported if it is not the configured one, otherwise 0
    other_chain_id: AtomicU64,
    /// Whether the health checks found out that this upstream has another chain
    is_excluded: AtomicBool,
}

/// Notices if a request is cancelled before the upstream has answered it.
///
/// This happens when the client closes the connection, or when another upstream was faster. If the
/// upstream had enough time until then, it is treated like after a timeout. Otherwise the client
/// would get the same upstream with every further attempt.
struct UnansweredRequest<'a> {
    upstream: &'a UpstreamEndpoint,
    reason: CallReason,
    sent: Instant,
}

impl UnansweredRequest<'_> {
    /// The request was answered or failed.
    fn finished(self) {
        self.record_duration();
        std::mem::forget(self);
    }

    fn record_duration(&self) {
        if self.reason == CallReason::Client {
            record_upstream_call_duration(&self.upstream.config.name, self.sent.elapsed());
        }
    }
}

impl Drop for UnansweredRequest<'_> {
    fn drop(&mut self) {
        if self.sent.elapsed() >= UNANSWERED_AFTER {
            self.upstream.avoid_for_a_moment();
            self.upstream.count_error(&UpstreamError::Timeout);
            self.record_duration();
        }
    }
}

/// A request as it is sent to a provider, with an id of Prism.
///
/// Some providers refuse ids that JSON-RPC allows, in a way that looks like a failure of the
/// provider. A client must not be able to cause this.
#[derive(serde::Serialize)]
struct SentRequest<'a> {
    jsonrpc: &'a str,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<&'a serde_json::Value>,
    id: u8,
}

impl<'a> SentRequest<'a> {
    fn new(request: &'a JsonRpcRequest) -> Self {
        let JsonRpcRequest { jsonrpc, method, params, .. } = request;
        Self { jsonrpc, method, params: params.as_ref(), id: 1 }
    }
}

impl UpstreamEndpoint {
    /// Creates a new upstream endpoint with the given configuration and HTTP client.
    ///
    /// Initializes the circuit breaker with thresholds from the config and sets up
    /// the WebSocket handler for chain tip subscriptions.
    #[must_use]
    pub fn new(config: UpstreamConfig, http_client: Arc<HttpClient>) -> Self {
        let circuit_breaker = Arc::new(
            CircuitBreaker::new(
                config.circuit_breaker_threshold,
                config.circuit_breaker_timeout_seconds,
            )
            .for_upstream(Arc::clone(&config.name)),
        );

        let height = Arc::new(AtomicU64::new(0));
        let (avoid_until, failed_requests) = (Arc::default(), Arc::default());
        let consequences =
            Consequences::new(Arc::clone(&avoid_until), Arc::clone(&failed_requests));
        let answer_check = AnswerCheck::new(Arc::default(), &config, consequences);
        let websocket_handler = WebSocketHandler::new(config.clone(), http_client.clone())
            .with_height(Arc::clone(&height))
            .with_answer_check(answer_check.clone());

        Self {
            without_proofs_until: AtomicU64::new(0),
            proof_limit: parking_lot::Mutex::new(None),
            weight: AtomicU32::new(config.weight),
            config,
            health: Arc::new(RwLock::new(UpstreamHealth::default())),
            circuit_breaker,
            answer_check,
            http_client,
            websocket_handler,
            last_health_check: Mutex::new(None),
            health_checks_finished: AtomicU64::new(0),
            health_history: Arc::new(RwLock::new(VecDeque::with_capacity(HEALTH_HISTORY_SIZE))),
            cached_is_healthy: AtomicBool::new(false),
            health_cache_time: AtomicU64::new(0),
            avoid_until,
            failed_requests,
            height,
            last_height_check: Mutex::new(None),
            is_chain_id_checked: AtomicBool::new(false),
            other_chain_id: AtomicU64::new(0),
            is_excluded: AtomicBool::new(false),
        }
    }

    /// Uses the same checks of answers as the other upstreams, so that their content is compared.
    /// Without this, the upstream has its own.
    #[must_use]
    pub fn with_answer_checks(mut self, checks: Arc<AnswerChecks>) -> Self {
        let (avoid_until, failed_requests) = (&self.avoid_until, &self.failed_requests);
        let consequences = Consequences::new(Arc::clone(avoid_until), Arc::clone(failed_requests));
        self.answer_check = AnswerCheck::new(checks, &self.config, consequences);
        self.websocket_handler =
            self.websocket_handler.with_answer_check(self.answer_check.clone());
        self
    }

    /// Records what an error says about this upstream.
    ///
    /// Only failures of the upstream count towards opening its circuit breaker. Errors caused by
    /// the request, rate limits and Prism's own concurrency limit do not.
    ///
    /// A timeout only counts if the method is cheap (`is_cheap`). A client can make calls and log
    /// queries as expensive as it wants, and must not be able to block upstreams with them. After
    /// such a timeout the upstream is avoided for a moment, and a health check has to find out if
    /// it still works.
    async fn record_error(&self, error: &UpstreamError, is_cheap: bool) {
        if error.is_rate_limit() || (error.is_timeout() && !is_cheap) {
            self.avoid_for_a_moment();
        } else if error.should_penalize_upstream() {
            self.circuit_breaker.on_failure().await;
            // An open circuit breaker has to apply to the next request already
            self.invalidate_health_cache();
        }
    }

    fn avoid_for_a_moment(&self) {
        self.avoid_until.fetch_max(now_ms() + PAUSE_MS, Ordering::Relaxed);
    }

    /// Returns `true` if this upstream reported a rate limit or took too long for a request in the
    /// last few seconds, or sent wrong content in the last minute.
    ///
    /// It should only be used if there is no other upstream.
    #[must_use]
    pub fn should_be_avoided(&self) -> bool {
        now_ms() < self.avoid_until.load(Ordering::Relaxed)
    }

    /// Returns `false` if this upstream refused `eth_getProof` a short time ago, because it does
    /// not offer it, or if it had no proof for a block that is this far below the chain tip.
    pub(super) fn offers_proofs(&self, depth: u64) -> bool {
        let now = now_ms();
        let is_too_old = self
            .proof_limit
            .lock()
            .is_some_and(|(limit, until)| depth >= limit && now < until);
        now >= self.without_proofs_until.load(Ordering::Relaxed) && !is_too_old
    }

    /// Remembers for a while that there is no proof for a block that is this far below the chain
    /// tip, so that not every request for an old block has to wait for the same error.
    pub(super) fn limit_proofs(&self, depth: u64) {
        if depth < FULL_NODE_PROOFS {
            return;
        }
        let now = now_ms();
        let mut current = self.proof_limit.lock();
        let previous = current.filter(|(_, until)| now < *until).map(|(limit, _)| limit);
        if previous.is_none_or(|previous| depth < previous) {
            *current = Some((depth, now + PROOF_PAUSE_MS));
        }
    }

    pub(super) fn pause_proofs(&self) {
        tracing::info!(
            upstream = %self.config.name,
            "provider does not offer eth_getProof, so others are asked to prove the state of accounts"
        );
        self.without_proofs_until.store(now_ms() + PROOF_PAUSE_MS, Ordering::Relaxed);
    }

    /// Counts that this upstream has proven the state of an account.
    pub(super) fn record_proven_state(&self) {
        self.answer_check.record_state(true);
    }

    /// Counts that this upstream sent the state of an account that does not match the proven block.
    pub(super) fn record_wrong_state(&self) {
        self.answer_check.record_state(false);
    }

    /// Lets this upstream be asked last for a while, because what it sent is certainly wrong.
    pub(crate) fn penalize_wrong(&self, check: crate::verification::Check, block: u64) {
        self.answer_check.penalize_wrong(check, block);
    }

    /// Counts an error of a request that a client caused. Health checks are not counted.
    fn count_error(&self, error: &UpstreamError) {
        // Nothing was sent in this case
        if matches!(error, UpstreamError::CircuitBreakerOpen) {
            return;
        }
        // Only counted once another upstream has shown that it is wrong
        if matches!(error, UpstreamError::HashMismatch(_)) {
            return;
        }
        record_upstream_error(&self.config.name, error);
        if error.is_rate_limit() || error.is_timeout() || error.should_penalize_upstream() {
            self.failed_requests.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Returns how many requests failed because of this upstream, without errors that the request
    /// itself caused.
    #[must_use]
    pub fn failed_requests(&self) -> u64 {
        self.failed_requests.load(Ordering::Relaxed)
    }

    /// Returns `true` for methods that take about the same time for all parameters.
    fn is_cheap_method(method: &str) -> bool {
        matches!(
            method,
            "eth_blockNumber" |
                "eth_chainId" |
                "eth_gasPrice" |
                "eth_maxPriorityFeePerGas" |
                "eth_blobBaseFee" |
                "eth_getBlockByNumber" |
                "eth_getBlockByHash" |
                "eth_getTransactionByHash" |
                "eth_getTransactionReceipt"
        )
    }

    /// Sends a JSON-RPC request to this upstream endpoint.
    ///
    /// Checks the circuit breaker state before sending, applies method-specific timeouts,
    /// and updates health metrics based on the response. Failures of the upstream count towards
    /// opening its circuit breaker, errors caused by the request do not.
    ///
    /// # Errors
    ///
    /// Returns `UpstreamError::CircuitBreakerOpen` if the circuit breaker is open.
    /// Returns `UpstreamError::InvalidRequest` if request serialization fails.
    /// Returns `UpstreamError::InvalidResponse` if response parsing fails.
    /// Returns `UpstreamError::RpcError` if the RPC response contains an error.
    /// Returns `UpstreamError::HashMismatch` if a block, a transaction or the receipts of a block
    /// do not match their hash. This says nothing about the health of the upstream.
    pub async fn send_request(
        &self,
        request: &JsonRpcRequest,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        self.send_checked(request).await.map(|answer| answer.response)
    }

    /// Like [`Self::send_request`], but also says what was compared with the hash.
    pub(super) async fn send_checked(
        &self,
        request: &JsonRpcRequest,
    ) -> Result<CheckedResponse, UpstreamError> {
        let result = match self.send_for(CallReason::Client, request).await {
            Ok(response) => self.answer_check.check(request, response).await,
            Err(error) => Err(error),
        };
        result.inspect_err(|error| self.count_error(error))
    }

    /// Like [`Self::send_request`], but for calls of Prism itself, such as health checks. Their
    /// errors are not counted in the metrics, and their answers are not checked: reorgs and the
    /// finalized block have to be noticed on every chain.
    pub(crate) async fn send(
        &self,
        request: &JsonRpcRequest,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        self.send_for(CallReason::Internal, request).await
    }

    async fn send_for(
        &self,
        reason: CallReason,
        request: &JsonRpcRequest,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        let circuit_breaker_state = self.circuit_breaker.get_state().await;

        if tracing::enabled!(tracing::Level::DEBUG) {
            let failure_count = self.circuit_breaker.get_failure_count().await;
            tracing::debug!(
                upstream = %self.config.name,
                circuit_breaker_state = ?circuit_breaker_state,
                failures = failure_count,
                "sending request to upstream"
            );
        }

        if !self.circuit_breaker.can_execute().await {
            return Err(UpstreamError::CircuitBreakerOpen);
        }

        let is_cheap = Self::is_cheap_method(&request.method);
        let timeout = self.get_timeout_for_method(&request.method);

        let body = serde_json::to_vec(&SentRequest::new(request)).map_err(|e| {
            UpstreamError::InvalidRequest(format!("Failed to serialize request: {e}"))
        })?;

        // The wait for other requests says nothing about how fast the upstream is
        let permit = self.http_client.wait_for_permit(&self.config.url).await?;
        let call = Call::new(&self.config.name, &request.method, reason);
        let start_time = Instant::now();
        let unanswered = UnansweredRequest { upstream: self, reason, sent: start_time };
        let result = self
            .http_client
            .send_with_permit(permit, call, &self.config.url, bytes::Bytes::from(body), timeout)
            .await;
        unanswered.finished();
        let response_bytes = match result {
            Ok(bytes) => bytes,
            Err(e) => {
                self.record_error(&e, is_cheap).await;
                return Err(e);
            }
        };

        let elapsed_ms = start_time.elapsed().as_millis();
        #[allow(clippy::cast_possible_truncation)]
        let response_time = elapsed_ms as u64;

        let json_response: JsonRpcResponse = match serde_json::from_slice(&response_bytes) {
            Ok(response) => JsonRpcResponse { id: Arc::clone(&request.id), ..response },
            Err(e) => {
                let error = UpstreamError::InvalidResponse(format!("Invalid JSON: {e}"));
                self.record_error(&error, is_cheap).await;
                return Err(error);
            }
        };

        if let Some(error) = json_response.error {
            let rpc_error = UpstreamError::RpcError(error.code, error.message, error.data);
            self.record_error(&rpc_error, is_cheap).await;
            return Err(rpc_error);
        }

        self.update_health(true, response_time).await;
        self.circuit_breaker.on_success().await;
        if let Some(block) = extract_block_number(request, &json_response) {
            self.height.fetch_max(block, Ordering::Relaxed);
        }
        Ok(json_response)
    }

    /// Sends a batch JSON-RPC request (raw bytes) to this upstream endpoint.
    ///
    /// Similar to `send_request` but handles pre-serialized batch data and returns
    /// raw response bytes without parsing. The caller is responsible for parsing the
    /// batch response array.
    ///
    /// # Errors
    ///
    /// Returns `UpstreamError::CircuitBreakerOpen` if the circuit breaker is open.
    /// Returns an error if the HTTP request fails.
    pub async fn send_batch_request(
        &self,
        batch_data: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, UpstreamError> {
        let circuit_breaker_state = self.circuit_breaker.get_state().await;

        if tracing::enabled!(tracing::Level::DEBUG) {
            let failure_count = self.circuit_breaker.get_failure_count().await;
            tracing::debug!(
                upstream = %self.config.name,
                circuit_breaker_state = ?circuit_breaker_state,
                failures = failure_count,
                "sending batch request to upstream"
            );
        }

        if !self.circuit_breaker.can_execute().await {
            return Err(UpstreamError::CircuitBreakerOpen);
        }

        let start_time = Instant::now();

        let response_bytes = match self
            .http_client
            .send_request(
                Call::batch(&self.config.name),
                &self.config.url,
                bytes::Bytes::copy_from_slice(batch_data),
                timeout,
            )
            .await
        {
            Ok(bytes) => bytes,
            Err(e) => {
                self.record_error(&e, false).await;
                self.count_error(&e);
                return Err(e);
            }
        };

        let elapsed_ms = start_time.elapsed().as_millis();
        #[allow(clippy::cast_possible_truncation)]
        let response_time = elapsed_ms as u64;

        self.update_health(true, response_time).await;
        self.circuit_breaker.on_success().await;
        Ok(response_bytes.to_vec())
    }

    /// Checks if this upstream is currently healthy and available for requests.
    ///
    /// Uses a 100ms cache to reduce lock contention on high-throughput workloads.
    /// Returns `true` only if both the health status is good and the circuit breaker
    /// is closed (allowing requests through).
    pub async fn is_healthy(&self) -> bool {
        // Fast path: check cache first (lock-free)
        let cache_time = self.health_cache_time.load(Ordering::Relaxed);
        let now_ms = now_ms();

        if now_ms.saturating_sub(cache_time) < HEALTH_CACHE_TTL_MS {
            return self.cached_is_healthy.load(Ordering::Relaxed);
        }

        // Slow path: acquire locks and update cache
        let health = self.health.read().await;
        let circuit_breaker_allows = self.circuit_breaker.can_execute().await;
        let is_healthy = health.is_healthy &&
            circuit_breaker_allows &&
            !self.is_excluded.load(Ordering::Relaxed);

        // Update cache (race is benign - worst case is redundant computation)
        self.cached_is_healthy.store(is_healthy, Ordering::Relaxed);
        self.health_cache_time.store(now_ms, Ordering::Relaxed);

        is_healthy
    }

    /// Returns the current health status including response time and error count.
    pub async fn get_health(&self) -> UpstreamHealth {
        let health = self.health.read().await.clone();
        let is_excluded = self.is_excluded.load(Ordering::Relaxed);
        UpstreamHealth { is_healthy: health.is_healthy && !is_excluded, ..health }
    }

    /// Invalidates the health cache, forcing the next `is_healthy()` call to recompute.
    /// This is useful after external state changes (like circuit breaker state changes)
    /// that affect health but don't go through `update_health()`.
    pub fn invalidate_health_cache(&self) {
        self.health_cache_time.store(0, Ordering::Relaxed);
    }

    /// Returns the checks that this upstream shares with the others.
    pub(super) fn answer_checks(&self) -> &AnswerChecks {
        self.answer_check.shared()
    }

    /// Returns a reference to the upstream configuration.
    ///
    /// The weight can change later, see [`Self::weight`].
    #[must_use]
    pub fn config(&self) -> &UpstreamConfig {
        &self.config
    }

    /// Returns the current weight. Upstreams with a higher weight are preferred.
    #[must_use]
    pub fn weight(&self) -> u32 {
        self.weight.load(Ordering::Relaxed)
    }

    /// Changes the weight.
    pub fn set_weight(&self, weight: u32) {
        self.weight.store(weight, Ordering::Relaxed);
    }

    /// Performs an active health check by sending an `eth_blockNumber` request.
    ///
    /// Updates the internal health status based on the result. Marks the upstream
    /// unhealthy after 2 consecutive failures or if the circuit breaker opens.
    pub async fn health_check(&self) -> bool {
        self.health_check_with_details().await.is_healthy
    }

    /// Finds out if a new upstream works. A single failed health check would not change anything.
    pub async fn first_health_check(&self) -> bool {
        self.health_check().await || self.health_check().await
    }

    /// Lets the upstream get no requests until it has answered a health check. This is for one
    /// that replaces another one that was down.
    pub async fn wait_for_health_check(&self) {
        self.health.write().await.is_healthy = false;
        self.invalidate_health_cache();
    }

    /// Performs an active health check and returns the result with the block number and the time
    /// that the upstream took for it.
    ///
    /// The block number is extracted from the `eth_blockNumber` response and can be used for
    /// scoring to track which upstreams are closest to the chain tip.
    ///
    /// Also queries the finalized block number if available and updates the health status.
    ///
    /// Uses singleflight pattern to deduplicate concurrent health checks - if a check is
    /// already in-flight, callers will wait for and share the result instead of making
    /// duplicate requests. If the running check is cancelled, one of the waiting callers starts
    /// a new one.
    pub async fn health_check_with_details(&self) -> HealthCheckResult {
        let finished = self.health_checks_finished.load(Ordering::Acquire);
        let mut last_health_check = self.last_health_check.lock().await;

        if self.health_checks_finished.load(Ordering::Acquire) != finished {
            if let Some(result) = last_health_check.as_ref() {
                tracing::trace!(
                    upstream = %self.config.name,
                    "singleflight: reusing in-flight health check result"
                );
                return result.clone();
            }
        }

        let result = self.do_health_check().await;
        *last_health_check = Some(result.clone());
        self.health_checks_finished.fetch_add(1, Ordering::Release);

        result
    }

    /// Internal implementation of health check logic.
    ///
    /// This is the actual health check implementation, separated from the singleflight
    /// coordination in `health_check_with_details`.
    async fn do_health_check(&self) -> HealthCheckResult {
        let start_time = Instant::now();

        if !self.circuit_breaker.can_execute().await {
            // The upstream was not asked, so this does not change its health. Otherwise it would
            // get no requests until the next health check, also if the circuit breaker allows them
            self.record_health_history(false, None, Some("Circuit breaker open".to_string()))
                .await;

            return HealthCheckResult::not_asked(false);
        }

        let health_request =
            JsonRpcRequest::new("eth_blockNumber", None, serde_json::Value::Number(1.into()));

        match self.send(&health_request).await {
            Ok(response) => {
                #[allow(clippy::cast_possible_truncation)]
                let latency_ms = start_time.elapsed().as_millis() as u64;
                let latest_block_number = response.result.as_ref().and_then(|result| {
                    result.as_str().and_then(|hex_str| {
                        let hex_str = hex_str.trim_start_matches("0x");
                        u64::from_str_radix(hex_str, 16).ok()
                    })
                });

                // The chain can also have become shorter
                self.height.store(latest_block_number.unwrap_or(0), Ordering::Relaxed);

                let finalized_block_number = self.query_finalized_block().await;

                let mut health = self.health.write().await;
                health.is_healthy = true;
                health.error_count = 0;
                health.latest_block = latest_block_number;
                health.finalized_block = finalized_block_number;

                // Record success in history
                self.record_health_history(true, Some(latency_ms), None).await;

                HealthCheckResult {
                    is_healthy: true,
                    block_number: latest_block_number,
                    latency_ms: Some(latency_ms),
                }
            }
            Err(e) => {
                #[allow(clippy::cast_possible_truncation)]
                let latency_ms = start_time.elapsed().as_millis() as u64;
                let cb_state = self.circuit_breaker.get_state().await;
                let mut health = self.health.write().await;

                // These say nothing about the health of the upstream: it refuses requests for a
                // moment, or the request was never sent
                if e.is_rate_limit() || matches!(e, UpstreamError::ConcurrencyLimit(_)) {
                    let is_healthy = health.is_healthy;
                    self.record_health_history(is_healthy, None, Some(e.to_string())).await;
                    return HealthCheckResult::not_asked(is_healthy);
                }

                health.error_count += 1;
                if health.error_count >= 2 || cb_state == CircuitBreakerState::Open {
                    health.is_healthy = false;
                }

                let error_msg = match &e {
                    UpstreamError::RpcError(code, message, _) => {
                        tracing::warn!(
                            upstream = %self.config.name,
                            code = code,
                            message = %message,
                            circuit_breaker_state = ?cb_state,
                            "health check failed for upstream"
                        );
                        format!("RPC error {code}: {message}")
                    }
                    _ => e.to_string(),
                };

                // Record failure in history
                self.record_health_history(false, Some(latency_ms), Some(error_msg)).await;

                HealthCheckResult {
                    is_healthy: false,
                    block_number: None,
                    latency_ms: Some(latency_ms),
                }
            }
        }
    }

    /// Returns `true` if the upstream has reported the configured chain ID.
    pub(super) fn has_right_chain_id(&self) -> bool {
        self.is_chain_id_checked.load(Ordering::Relaxed)
    }

    /// Returns `true` if the upstream has reported another chain ID than the configured one.
    pub(super) fn has_other_chain_id(&self) -> bool {
        self.other_chain_id.load(Ordering::Relaxed) != 0
    }

    /// Lets the upstream get no requests until this is called again, because its blocks are not
    /// from the same chain as those of the others. The health checks go on.
    pub(super) fn set_excluded(&self, is_excluded: bool) {
        if self.is_excluded.swap(is_excluded, Ordering::Relaxed) != is_excluded {
            // The next request has to notice it
            self.health_cache_time.store(0, Ordering::Relaxed);
            if is_excluded {
                tracing::error!(
                    upstream = %self.config.name,
                    "upstream seems to have another chain than the others, not using it"
                );
            } else {
                tracing::info!(upstream = %self.config.name, "using the upstream again");
            }
        }
    }

    /// Asks the upstream for its chain ID until it is the configured one, and warns if it is not.
    pub(super) async fn check_chain_id(&self) {
        if self.config.chain_id == 0 || self.is_chain_id_checked.load(Ordering::Relaxed) {
            return;
        }
        let request = JsonRpcRequest::new("eth_chainId", None, serde_json::Value::Number(4.into()));
        let Ok(response) = self.send(&request).await else {
            return;
        };
        let chain_id = response.result.as_ref().and_then(serde_json::Value::as_str);
        if let Some(chain_id) = chain_id.and_then(crate::utils::hex_buffer::parse_hex_u64) {
            let is_right = chain_id == self.config.chain_id;
            self.is_chain_id_checked.store(is_right, Ordering::Relaxed);
            let other = if is_right { 0 } else { chain_id };
            if self.other_chain_id.swap(other, Ordering::Relaxed) != other && !is_right {
                tracing::error!(
                    upstream = %self.config.name,
                    chain_id,
                    configured_chain_id = self.config.chain_id,
                    "upstream has another chain than configured, its answers can be wrong"
                );
            }
        }
    }

    /// Queries the finalized block number from the upstream.
    ///
    /// Returns `None` if the upstream doesn't support the "finalized" tag or if the query fails.
    /// This is a best-effort operation that won't affect upstream health status.
    async fn query_finalized_block(&self) -> Option<u64> {
        let finalized_request = JsonRpcRequest::new(
            "eth_getBlockByNumber",
            Some(serde_json::json!(["finalized", false])),
            serde_json::Value::Number(2.into()),
        );

        if let Ok(response) = self.send(&finalized_request).await {
            response.result.as_ref().and_then(|result| {
                result.get("number").and_then(|num| {
                    num.as_str().and_then(|hex_str| {
                        let hex_str = hex_str.trim_start_matches("0x");
                        u64::from_str_radix(hex_str, 16).ok()
                    })
                })
            })
        } else {
            tracing::debug!(
                upstream = %self.config.name,
                "upstream does not support 'finalized' block tag"
            );
            None
        }
    }

    /// Subscribes to `newHeads` via WebSocket for real-time block updates.
    ///
    /// The subscription enables automatic cache invalidation and reorganization
    /// detection by monitoring new blocks as they arrive. New blocks are also loaded for the
    /// cache, unless `consensus_engine` has to compare them.
    ///
    /// # Errors
    ///
    /// Returns an error if the WebSocket connection or the subscription fails, or if the
    /// connection ends before it was of any use. `Ok(())` means that a working connection ended.
    pub async fn subscribe_to_new_heads(
        &self,
        cache_manager: Arc<CacheManager>,
        reorg_manager: Arc<ReorgManager>,
        consensus_engine: Arc<ConsensusEngine>,
    ) -> Result<(), UpstreamError> {
        self.websocket_handler
            .subscribe_to_new_heads(cache_manager, reorg_manager, consensus_engine)
            .await
    }

    /// Returns whether new blocks are currently received via WebSocket.
    #[must_use]
    pub fn is_websocket_connected(&self) -> bool {
        self.websocket_handler.is_subscribed()
    }

    /// Returns whether a WebSocket subscription should be attempted.
    ///
    /// Based on backoff timing after previous failures to avoid repeated
    /// connection attempts to unavailable WebSocket endpoints.
    pub async fn should_attempt_websocket_subscription(&self) -> bool {
        self.websocket_handler.should_attempt_websocket_subscription().await
    }

    /// Records a WebSocket subscription failure for backoff calculation.
    pub async fn record_websocket_failure(&self) {
        self.websocket_handler.record_websocket_failure().await;
    }

    /// Records a successful WebSocket subscription, resetting failure tracking.
    pub async fn record_websocket_success(&self) {
        self.websocket_handler.record_websocket_success().await;
    }

    /// Returns the current circuit breaker state.
    pub async fn get_circuit_breaker_state(&self) -> CircuitBreakerState {
        self.circuit_breaker.get_state().await
    }

    /// Returns the current circuit breaker failure count.
    pub async fn get_circuit_breaker_failure_count(&self) -> u32 {
        self.circuit_breaker.get_failure_count().await
    }

    /// Returns a reference to the circuit breaker for testing and monitoring.
    #[must_use]
    pub fn circuit_breaker(&self) -> &Arc<CircuitBreaker> {
        &self.circuit_breaker
    }

    /// Resets the circuit breaker to a closed state.
    ///
    /// Used by the admin API to manually recover an upstream that has been
    /// marked as failing. This forces the circuit breaker back to the closed
    /// state and resets the failure count.
    pub async fn reset_circuit_breaker(&self) {
        self.circuit_breaker.on_success().await;
    }

    /// Records a health check result in the history buffer.
    ///
    /// Maintains a ring buffer of the last `HEALTH_HISTORY_SIZE` health check results.
    /// Older entries are automatically evicted when the buffer is full.
    async fn record_health_history(
        &self,
        healthy: bool,
        latency_ms: Option<u64>,
        error: Option<String>,
    ) {
        let mut history = self.health_history.write().await;

        // Add new entry
        history.push_back(HealthHistoryEntry {
            timestamp: chrono::Utc::now(),
            healthy,
            latency_ms,
            error,
        });

        // Evict oldest entry if buffer is full
        if history.len() > HEALTH_HISTORY_SIZE {
            history.pop_front();
        }
    }

    /// Returns recent health check history entries.
    ///
    /// # Arguments
    /// * `limit` - Maximum number of entries to return (default: 50)
    ///
    /// # Returns
    /// A vector of health history entries, newest first
    pub async fn get_health_history(&self, limit: usize) -> Vec<HealthHistoryEntry> {
        let history = self.health_history.read().await;

        // Return newest entries first
        history.iter().rev().take(limit).cloned().collect()
    }

    /// Checks if this upstream can serve the requested block number.
    ///
    /// Compares the requested block against the upstream's latest known block number
    /// from health checks, new heads and answers. Returns `false` if the upstream is behind the
    /// requested block or if block information is unavailable.
    ///
    /// # Arguments
    /// * `block_number` - The block number that needs to be served
    ///
    /// # Returns
    /// `true` if the upstream can serve this block, `false` otherwise
    pub async fn can_serve_block(&self, block_number: u64) -> bool {
        if self.is_excluded.load(Ordering::Relaxed) {
            return false;
        }
        // If we don't have latest block info, we can't determine availability
        block_number <= self.height.load(Ordering::Relaxed) ||
            self.health
                .read()
                .await
                .latest_block
                .is_some_and(|latest| block_number <= latest)
    }

    /// Returns the highest block for which [`Self::can_serve_block`] is `true`, or 0 if no block of
    /// the upstream is known.
    pub(super) async fn known_height(&self) -> u64 {
        let checked = self.health.read().await.latest_block.unwrap_or(0);
        checked.max(self.height.load(Ordering::Relaxed))
    }

    /// Like [`Self::can_serve_block`], but asks the upstream if it is not known to have the block.
    ///
    /// The health checks run too rarely to know about the newest blocks. An upstream is not asked
    /// again right after it has answered.
    pub(super) async fn has_block(self: &Arc<Self>, block_number: u64) -> bool {
        if self.can_serve_block(block_number).await {
            return true;
        }
        // Other requests for the same block wait here for the answer
        let mut last_check = self.last_height_check.lock().await;
        if self.can_serve_block(block_number).await {
            return true;
        }
        if last_check.is_some_and(|last| last.elapsed() < HEIGHT_CHECK_INTERVAL) {
            return false;
        }
        let request = JsonRpcRequest::new("eth_blockNumber", None, serde_json::json!(1));
        if tokio::time::timeout(HEIGHT_CHECK_TIMEOUT, self.send(&request)).await.is_err() {
            // Finds out if the upstream still works
            let upstream = Arc::clone(self);
            tokio::spawn(async move { upstream.health_check().await });
        }
        *last_check = Some(Instant::now());
        self.can_serve_block(block_number).await
    }

    /// Returns the timeout duration for a given RPC method.
    ///
    /// Fast methods like `eth_blockNumber` get 5s, standard queries get 10s,
    /// and `eth_getLogs` gets 30s due to potentially large result sets.
    fn get_timeout_for_method(&self, method: &str) -> Duration {
        match method {
            "eth_blockNumber" |
            "eth_chainId" |
            "eth_gasPrice" |
            "eth_maxPriorityFeePerGas" |
            "eth_blobBaseFee" => Duration::from_secs(5),
            "eth_getBlockByNumber" |
            "eth_getBlockByHash" |
            "eth_getTransactionByHash" |
            "eth_getTransactionReceipt" |
            "eth_getTransactionCount" |
            "eth_sendRawTransaction" => Duration::from_secs(10),
            "eth_getLogs" => Duration::from_secs(30),
            _ => Duration::from_secs(self.config.timeout_seconds),
        }
    }

    /// Updates the health status based on request success or failure.
    ///
    /// Successful requests reset the error count. After 3 consecutive failures,
    /// the upstream is marked unhealthy.
    async fn update_health(&self, success: bool, response_time_ms: u64) {
        let mut health = self.health.write().await;
        health.last_check = Instant::now();
        health.response_time_ms = Some(response_time_ms);

        if success {
            health.error_count = 0;
            health.is_healthy = true;
        } else {
            health.error_count += 1;

            if health.error_count >= 3 {
                health.is_healthy = false;
                tracing::warn!(
                    upstream = %self.config.name,
                    error_count = health.error_count,
                    "upstream is unhealthy after consecutive errors"
                );
            }
        }

        // Invalidate health cache so next is_healthy() call will recompute
        self.health_cache_time.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::UpstreamConfig;

    #[test]
    fn test_upstream_endpoint_creation() {
        let config = UpstreamConfig {
            url: "https://example.com".to_string(),
            name: Arc::from("test"),
            weight: 1,
            timeout_seconds: 30,
            supports_websocket: false,
            ws_url: None,
            circuit_breaker_threshold: 2,
            circuit_breaker_timeout_seconds: 1,
            chain_id: 0,
        };

        let endpoint = UpstreamEndpoint::new(config, Arc::new(HttpClient::new().unwrap()));
        assert_eq!(&*endpoint.config().name, "test");
    }

    #[tokio::test]
    async fn test_upstream_endpoint_with_circuit_breaker() {
        let config = UpstreamConfig {
            url: "http://localhost:8545".to_string(),
            name: Arc::from("test_upstream"),
            circuit_breaker_threshold: 2,
            circuit_breaker_timeout_seconds: 1,
            ..UpstreamConfig::default()
        };

        let endpoint = UpstreamEndpoint::new(config, Arc::new(HttpClient::new().unwrap()));

        assert!(endpoint.is_healthy().await);
        assert_eq!(endpoint.get_circuit_breaker_state().await, CircuitBreakerState::Closed);

        endpoint.circuit_breaker().on_failure().await;
        endpoint.circuit_breaker().on_failure().await;
        // Needed after changing the circuit breaker directly
        endpoint.invalidate_health_cache();

        assert_eq!(endpoint.get_circuit_breaker_state().await, CircuitBreakerState::Open);
        assert!(!endpoint.is_healthy().await);

        endpoint.circuit_breaker().on_success().await;
        // Needed after changing the circuit breaker directly
        endpoint.invalidate_health_cache();
        assert_eq!(endpoint.get_circuit_breaker_state().await, CircuitBreakerState::Closed);
        assert!(endpoint.is_healthy().await);
    }

    #[tokio::test]
    async fn test_circuit_breaker_integration() {
        let config = UpstreamConfig {
            url: "http://localhost:8545".to_string(),
            name: Arc::from("test_upstream"),
            circuit_breaker_threshold: 2,
            circuit_breaker_timeout_seconds: 1,
            ..UpstreamConfig::default()
        };

        let endpoint = UpstreamEndpoint::new(config, Arc::new(HttpClient::new().unwrap()));

        assert!(endpoint.is_healthy().await);
        assert_eq!(endpoint.get_circuit_breaker_state().await, CircuitBreakerState::Closed);
        assert_eq!(endpoint.get_circuit_breaker_failure_count().await, 0);

        endpoint.circuit_breaker().on_failure().await;
        // Needed after changing the circuit breaker directly
        endpoint.invalidate_health_cache();
        assert_eq!(endpoint.get_circuit_breaker_failure_count().await, 1);
        assert!(endpoint.is_healthy().await);

        endpoint.circuit_breaker().on_failure().await;
        // Needed after changing the circuit breaker directly
        endpoint.invalidate_health_cache();
        assert_eq!(endpoint.get_circuit_breaker_failure_count().await, 2);
        assert_eq!(endpoint.get_circuit_breaker_state().await, CircuitBreakerState::Open);
        assert!(!endpoint.is_healthy().await);

        endpoint.circuit_breaker().on_success().await;
        // Needed after changing the circuit breaker directly
        endpoint.invalidate_health_cache();
        assert_eq!(endpoint.get_circuit_breaker_state().await, CircuitBreakerState::Closed);
        assert!(endpoint.is_healthy().await);
        assert_eq!(endpoint.get_circuit_breaker_failure_count().await, 0);
    }

    #[tokio::test]
    async fn test_circuit_breaker_with_http_failures() {
        let config = UpstreamConfig {
            url: "http://localhost:9999".to_string(),
            name: Arc::from("failing_upstream"),
            circuit_breaker_threshold: 2,
            circuit_breaker_timeout_seconds: 1,
            ..UpstreamConfig::default()
        };

        let endpoint = UpstreamEndpoint::new(config, Arc::new(HttpClient::new().unwrap()));

        let request =
            JsonRpcRequest::new("eth_blockNumber", None, serde_json::Value::Number(1.into()));

        let result1 = endpoint.send_request(&request).await;
        assert!(result1.is_err());

        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

        let result2 = endpoint.send_request(&request).await;
        assert!(result2.is_err());

        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

        assert_eq!(endpoint.get_circuit_breaker_state().await, CircuitBreakerState::Open);
        assert!(!endpoint.is_healthy().await);

        let result3 = endpoint.send_request(&request).await;
        assert!(matches!(result3, Err(UpstreamError::CircuitBreakerOpen)));
    }

    /// A provider that answers every request with this result.
    async fn provider(result: &str) -> mockito::ServerGuard {
        let mut server = mockito::Server::new_async().await;
        let answer = serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": result});
        let mock = server.mock("POST", "/").with_body(answer.to_string());
        mock.expect_at_least(0).create_async().await;
        server
    }

    fn endpoint(url: String) -> UpstreamEndpoint {
        let config = UpstreamConfig {
            url,
            name: Arc::from("provider"),
            circuit_breaker_threshold: 1,
            circuit_breaker_timeout_seconds: 1,
            ..UpstreamConfig::default()
        };
        UpstreamEndpoint::new(config, Arc::new(HttpClient::new().unwrap()))
    }

    #[tokio::test]
    async fn test_health_check_with_an_open_circuit_breaker_does_not_extend_the_pause() {
        let server = provider("0x5").await;
        let endpoint = endpoint(server.url());
        endpoint.circuit_breaker().on_failure().await;

        let result = endpoint.health_check_with_details().await;
        assert!(!result.is_healthy);
        assert_eq!(result.latency_ms, None, "nothing was sent");
        endpoint.invalidate_health_cache();
        assert!(!endpoint.is_healthy().await);

        // The next request finds out if it works again
        tokio::time::sleep(Duration::from_millis(1100)).await;
        endpoint.invalidate_health_cache();
        assert!(endpoint.is_healthy().await);
    }

    #[tokio::test]
    async fn test_first_health_check_notices_a_provider_that_does_not_work() {
        let dead = UpstreamEndpoint::new(
            UpstreamConfig { url: "http://127.0.0.1:1".into(), ..UpstreamConfig::default() },
            Arc::new(HttpClient::new().unwrap()),
        );
        assert!(!dead.first_health_check().await);
        assert!(!dead.is_healthy().await);

        let server = provider("0x5").await;
        let endpoint = endpoint(server.url());
        endpoint.wait_for_health_check().await;
        assert!(!endpoint.is_healthy().await);
        assert!(endpoint.first_health_check().await);
        assert!(endpoint.is_healthy().await);
    }
}
