//! Request routing strategies for upstream management.
//!
//! This module provides the `SmartRouter` for intelligent request routing
//! with support for consensus, scoring, hedging, and response-time strategies.

mod hashes;
mod smart;
mod state;
mod transactions;

use smart::Selected;
pub use smart::SmartRouter;

use crate::{
    chain::ChainState,
    types::{JsonRpcRequest, JsonRpcResponse},
    upstream::{
        consensus::ConsensusEngine,
        endpoint::{UpstreamEndpoint, HEIGHT_CHECK_INTERVAL},
        errors::UpstreamError,
        hedging::HedgeExecutor,
        load_balancer::LoadBalancer,
        scoring::ScoringEngine,
    },
};
use futures::{future::join_all, stream::FuturesUnordered, StreamExt};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::time::{timeout_at, Instant};

/// How long to look for further upstreams with a block if there are enough for a consensus.
const FURTHER_UPSTREAMS_WAIT: Duration = Duration::from_millis(500);

/// Shared context required by request routers.
///
/// Contains all the dependencies needed for routing decisions,
/// avoiding the need to pass multiple parameters to each router.
///
/// # Context Pattern Design
///
/// This struct uses the **context pattern** to enable stateless router implementations:
///
/// - **Stateless routers**: The `SmartRouter` doesn't maintain its own state or dependencies. It
///   receives all necessary context through this struct at routing time.
///
/// - **Shared interface**: The `SmartRouter` uses the `route(request, ctx)` method, receiving all
///   context through this struct.
///
/// - **Flexible composition**: The router can select between different routing strategies
///   (consensus, scoring, hedging, simple) based on configuration.
///
/// # Field Guide
///
/// Each field represents a specific aspect of the routing decision:
///
/// - **`load_balancer`**: Maintains upstream health status and provides endpoint selection based on
///   availability, weights, and block availability filtering.
///
/// - **`scoring_engine`**: Tracks upstream performance metrics (latency, error rates) and
///   calculates quality scores for response-time-aware routing decisions.
///
/// - **`consensus_engine`**: Coordinates quorum-based validation across multiple upstreams to
///   detect discrepancies and ensure response correctness (used by `SmartRouter`).
///
/// - **`hedger`**: Executes hedged requests (parallel requests with staggered timing) to reduce
///   tail latency when enabled in configuration.
///
/// - **`chain_state`**: Provides lock-free access to current chain tip and finalized block for
///   block availability filtering and finality-aware routing decisions.
///
/// # Usage
///
/// The `SmartRouter` accesses these dependencies through the context to make routing decisions:
///
/// ```ignore
/// // SmartRouter.route() uses these fields:
/// let upstreams = ctx.get_capable_upstreams(request).await;  // load_balancer
/// let best = ctx.scoring_engine.select_best(&upstreams);     // scoring_engine
/// let response = best.send_request(request).await?;
/// ```
#[derive(Clone)]
pub struct RoutingContext {
    /// Load balancer for selecting upstreams
    pub load_balancer: Arc<LoadBalancer>,
    /// Scoring engine for upstream quality assessment
    pub scoring_engine: Arc<ScoringEngine>,
    /// Consensus engine for quorum-based validation
    pub consensus_engine: Arc<ConsensusEngine>,
    /// Hedging executor for tail latency reduction
    pub hedger: Arc<HedgeExecutor>,
    /// Shared chain state for finality tracking
    pub chain_state: Arc<ChainState>,
}

impl RoutingContext {
    /// Creates a new routing context.
    #[must_use]
    pub fn new(
        load_balancer: Arc<LoadBalancer>,
        scoring_engine: Arc<ScoringEngine>,
        consensus_engine: Arc<ConsensusEngine>,
        hedger: Arc<HedgeExecutor>,
        chain_state: Arc<ChainState>,
    ) -> Self {
        Self { load_balancer, scoring_engine, consensus_engine, hedger, chain_state }
    }

    /// Returns healthy upstreams filtered by block availability if applicable.
    ///
    /// If the request targets a specific block number, only returns upstreams that have this
    /// block. If none is known to have it, they are asked for their height, because one that lags
    /// behind would answer `eth_getLogs` with an empty list. If none has the block, for example
    /// during a reorg, all healthy upstreams are returned to prevent spurious errors.
    ///
    /// The exception are logs of a block that exists: an empty list would look like a block without
    /// logs. The upstreams get a moment to catch up, and if none of them does, the result is empty.
    /// `unavailable_error` is the error for this case.
    ///
    /// Logs up to the newest block need an upstream that has this block.
    ///
    /// Upstreams that should be avoided at the moment come last.
    pub async fn get_capable_upstreams(
        &self,
        request: &JsonRpcRequest,
    ) -> Vec<Arc<UpstreamEndpoint>> {
        self.find_capable_upstreams(request, 1).await
    }

    /// Same as [`Self::get_capable_upstreams`] if `count` upstreams have to agree. Then the newest
    /// block is the newest one that this many of them have.
    async fn find_capable_upstreams(
        &self,
        request: &JsonRpcRequest,
        count: usize,
    ) -> Vec<Arc<UpstreamEndpoint>> {
        let mut upstreams = self.load_balancer.get_healthy_upstreams().await;
        if let Some(block) = self.required_block(request, count).await {
            let mut capable = Vec::new();
            for upstream in &upstreams {
                if upstream.can_serve_block(block).await {
                    capable.push(Arc::clone(upstream));
                }
            }
            // Clients that wait for the next block ask for it all the time
            let may_exist =
                block <= self.chain_state.current_tip() || request.method == "eth_getLogs";
            if capable.is_empty() && may_exist {
                capable.extend(Self::find_block(&upstreams, block).await);
            }
            if capable.is_empty() && self.logs_of_known_block(request, block).await {
                // They are not asked again before this time
                tokio::time::sleep(HEIGHT_CHECK_INTERVAL).await;
                capable.extend(Self::find_block(&upstreams, block).await);
                if capable.is_empty() {
                    tracing::warn!(block, "no healthy upstream has the block of a log request");
                    return capable;
                }
            }
            if capable.is_empty() && request.method == "eth_getLogs" {
                // The block does not exist yet, so the answer ends with the newest one
                let newest = self.newest_available_block(count).await;
                for upstream in &upstreams {
                    if upstream.can_serve_block(newest).await {
                        capable.push(Arc::clone(upstream));
                    }
                }
            }
            if capable.is_empty() {
                tracing::debug!(block, "no upstream is known to have the block, using all");
            } else {
                upstreams = capable;
            }
        }
        upstreams.sort_by_key(|upstream| upstream.should_be_avoided());
        upstreams
    }

    /// Returns the block that an upstream needs for this request, if there is one.
    ///
    /// This is the requested block. For logs up to the newest block, it is the newest one that
    /// `count` healthy upstreams are known to have: one that lags behind returns the logs it has
    /// without an error, and the client would never see the ones that are missing.
    async fn required_block(&self, request: &JsonRpcRequest, count: usize) -> Option<u64> {
        if !asks_for_newest_logs(request) {
            return extract_requested_block(request);
        }
        let from_block = request.params.as_ref()?.get(0)?.get("fromBlock");
        let from_block = from_block.and_then(parse_block_param).unwrap_or(0);
        let newest = self.newest_available_block(count).await;
        Some(newest.max(from_block)).filter(|block| *block > 0)
    }

    /// Returns `true` if this is a request for logs and its last block exists.
    ///
    /// The chain tip alone does not show this: it is rolled back if no working upstream has the
    /// newest block for a while. So blocks that a failed upstream had also exist.
    async fn logs_of_known_block(&self, request: &JsonRpcRequest, block: u64) -> bool {
        if request.method != "eth_getLogs" {
            return false;
        }
        if block <= self.chain_state.current_tip() {
            return true;
        }
        for upstream in self.load_balancer.get_all_upstreams().iter() {
            if upstream.can_serve_block(block).await {
                return true;
            }
        }
        false
    }

    /// Returns the error for a request for which [`Self::get_capable_upstreams`] found nothing.
    pub(super) async fn unavailable_error(&self, request: &JsonRpcRequest) -> UpstreamError {
        match self.required_block(request, 1).await {
            Some(block)
                if self.logs_of_known_block(request, block).await &&
                    self.has_healthy_upstreams().await =>
            {
                UpstreamError::RpcError(
                    -32000,
                    format!("block {block} is not available from any provider yet, try again"),
                    None,
                )
            }
            _ => UpstreamError::NoHealthyUpstreams,
        }
    }

    /// Asks all of these upstreams for their height, and returns the first that has the block.
    async fn find_block(
        upstreams: &[Arc<UpstreamEndpoint>],
        block: u64,
    ) -> Option<Arc<UpstreamEndpoint>> {
        // In tasks, so that the other answers are recorded as well
        let mut checks: FuturesUnordered<_> = upstreams
            .iter()
            .map(|upstream| {
                let upstream = Arc::clone(upstream);
                tokio::spawn(async move { upstream.has_block(block).await.then_some(upstream) })
            })
            .collect();
        while let Some(found) = checks.next().await {
            if let Ok(Some(upstream)) = found {
                return Some(upstream);
            }
        }
        None
    }

    /// Returns healthy upstreams that have the requested block, but were not known to have it when
    /// [`Self::get_capable_upstreams`] was called. `known` are the ones it returned.
    pub(super) async fn find_other_upstreams(
        &self,
        request: &JsonRpcRequest,
        known: &[Arc<str>],
    ) -> Vec<Arc<UpstreamEndpoint>> {
        let Some(block) = self.required_block(request, 1).await else {
            return Vec::new();
        };
        let mut others = self.load_balancer.get_healthy_upstreams().await;
        others.retain(|upstream| !known.contains(&upstream.config().name));
        let have_block = join_all(others.iter().map(|upstream| upstream.has_block(block))).await;
        others
            .into_iter()
            .zip(have_block)
            .filter_map(|(u, has)| has.then_some(u))
            .collect()
    }

    /// Returns healthy upstreams that can answer a request which needs consensus.
    ///
    /// These are the ones of [`Self::get_capable_upstreams`]. One of them that has the block is not
    /// enough here. So if fewer than `max_count` can take part, the others are asked if they have
    /// it, until there are enough. Once there are `min_count`, this does not take longer than
    /// [`FURTHER_UPSTREAMS_WAIT`].
    ///
    /// The second list contains the healthy upstreams that may have the block as well, but that did
    /// not have to be asked, or have not answered yet.
    pub(super) async fn get_upstreams_for_consensus(
        &self,
        request: &JsonRpcRequest,
    ) -> (Vec<Arc<UpstreamEndpoint>>, Vec<Arc<UpstreamEndpoint>>) {
        let engine = &self.consensus_engine;
        let config = engine.get_config().await;
        let mut upstreams = self.find_capable_upstreams(request, config.min_count).await;
        let Some(block) = extract_requested_block(request) else {
            return (upstreams, Vec::new());
        };
        let known = engine.filter_available_upstreams(upstreams.clone()).await.len();
        let mut others = self.load_balancer.get_healthy_upstreams().await;
        others.retain(|other| !upstreams.iter().any(|upstream| Arc::ptr_eq(upstream, other)));
        let others = engine.filter_available_upstreams(others).await;
        if known >= config.max_count {
            return (upstreams, others);
        }

        // In tasks, so that the answers after that are recorded as well
        let mut checks: FuturesUnordered<_> = others
            .iter()
            .enumerate()
            .map(|(index, upstream)| {
                let upstream = Arc::clone(upstream);
                tokio::spawn(async move { (index, upstream.has_block(block).await) })
            })
            .collect();

        let deadline = Instant::now() + FURTHER_UPSTREAMS_WAIT;
        let (mut found, mut without_block) = (Vec::new(), Vec::new());
        while known + found.len() < config.max_count {
            let check = if known + found.len() < config.min_count {
                checks.next().await
            } else {
                timeout_at(deadline, checks.next()).await.ok().flatten()
            };
            match check {
                Some(Ok((index, true))) => found.push(index),
                Some(Ok((index, false))) => without_block.push(index),
                Some(Err(_)) => {}
                None => break,
            }
        }
        let mut unchecked = Vec::new();
        for (index, upstream) in others.into_iter().enumerate() {
            if found.contains(&index) {
                upstreams.push(upstream);
            } else if !without_block.contains(&index) {
                unchecked.push(upstream);
            }
        }
        (upstreams, unchecked)
    }

    /// Returns the newest block that `count` healthy upstreams are known to have, or all of them
    /// if there are fewer.
    ///
    /// It is never above the chain tip: a reorg lowers the tip at once, but the known heights only
    /// with the next health check.
    async fn newest_available_block(&self, count: usize) -> u64 {
        let mut upstreams = self.load_balancer.get_healthy_upstreams().await;
        if count > 1 {
            upstreams = self.consensus_engine.filter_available_upstreams(upstreams).await;
        }
        let mut heights = join_all(upstreams.iter().map(|upstream| upstream.known_height())).await;
        heights.sort_unstable_by(|a, b| b.cmp(a));
        let height = heights.get(count.saturating_sub(1)).or(heights.last());
        height.copied().unwrap_or(0).min(self.chain_state.current_tip())
    }

    /// Returns the newest block that a healthy upstream has, if this response is about the newest
    /// block and contains an older one because the upstream that answered lags behind.
    pub(super) async fn newer_block(
        &self,
        request: &JsonRpcRequest,
        response: &JsonRpcResponse,
    ) -> Option<u64> {
        if !asks_for_head(request) {
            return None;
        }
        let answer = extract_block_number(request, response)?;
        let newest = self.newest_available_block(1).await;
        if newest <= answer {
            return None;
        }
        tracing::debug!(
            upstream = response.serving_upstream.as_deref().unwrap_or("unknown"),
            method = %request.method,
            answer,
            newest,
            "upstream lags behind, another one has a newer block"
        );
        Some(newest)
    }

    /// Returns the newest block that `min_count` upstreams have, if this request is about the
    /// newest block and the selected answer is not about that one, or nobody confirms it. The
    /// second value are the upstreams that answered with an older one.
    ///
    /// The answers to this request show the heights of the upstreams that were asked. For the
    /// others, it is the known height, but not above the chain tip, see
    /// [`Self::newest_available_block`].
    async fn newest_agreed_block(
        &self,
        request: &JsonRpcRequest,
        selected: &Selected,
    ) -> Option<(u64, Vec<Arc<str>>)> {
        if !asks_for_head(request) {
            return None;
        }
        let answers: HashMap<_, _> = selected
            .groups
            .iter()
            .filter_map(|group| Some((group, extract_block_number(request, &group.response)?)))
            .flat_map(|(group, block)| group.upstreams.iter().map(move |name| (name, block)))
            .collect();
        // Also `None` for the pending block, and for an empty list of receipts
        let answer = selected
            .groups
            .first()
            .and_then(|group| extract_block_number(request, &group.response));
        if answers.is_empty() || (answer.is_none() && selected.is_agreed) {
            return None;
        }

        let min_count = self.consensus_engine.get_config().await.min_count;
        let tip = self.chain_state.current_tip();
        let upstreams = self.load_balancer.get_healthy_upstreams().await;
        let mut heights = Vec::with_capacity(upstreams.len());
        for upstream in self.consensus_engine.filter_available_upstreams(upstreams).await {
            heights.push(match answers.get(&upstream.config().name) {
                Some(block) => *block,
                None => upstream.known_height().await.min(tip),
            });
        }
        heights.sort_unstable_by(|a, b| b.cmp(a));
        let newest = *heights.get(min_count.saturating_sub(1)).filter(|block| **block > 0)?;

        let is_newest = if selected.is_agreed {
            answer.is_some_and(|answer| newest <= answer)
        } else {
            // Enough upstreams have a block with this number, but not the same one
            answer == Some(newest) &&
                answers.values().filter(|block| **block == newest).count() >= min_count
        };
        if is_newest {
            return None;
        }
        tracing::debug!(
            method = %request.method,
            ?answer,
            newest,
            "another block is the newest that enough upstreams have"
        );
        let behind = answers.into_iter().filter(|(_, block)| *block < newest);
        Some((newest, behind.map(|(name, _)| Arc::clone(name)).collect()))
    }

    /// Checks if any healthy upstreams are available.
    pub async fn has_healthy_upstreams(&self) -> bool {
        !self.load_balancer.get_healthy_upstreams().await.is_empty()
    }
}

/// Extracts the requested block number from a JSON-RPC request.
///
/// Used for block availability pre-filtering to ensure requests are only
/// routed to upstreams that have synced to the required block.
///
/// Supports extracting block numbers from:
/// - `eth_getBlockByNumber`: first param is block number/tag
/// - `eth_getBlockReceipts`: first param is block number/tag/hash, or an object with `blockNumber`
/// - `eth_getBalance`, `eth_getCode`, `eth_getTransactionCount`, `eth_call`, `eth_estimateGas`,
///   `eth_createAccessList`, `eth_simulateV1`: the same as second param
/// - `eth_getStorageAt`, `eth_getProof`: the same as third param
/// - `eth_feeHistory`: second param is the newest block of the range
/// - `eth_getLogs`: `toBlock` from filter object (uses the higher bound)
/// - `eth_getTransactionReceipt`, `eth_getTransactionByHash`: returns None (no block param)
#[must_use]
pub fn extract_requested_block(request: &JsonRpcRequest) -> Option<u64> {
    let params = request.params.as_ref()?;

    match request.method.as_str() {
        "eth_getBlockByNumber" | "eth_getBlockReceipts" => {
            let block_param = params.get(0).or_else(|| params.as_array()?.first())?;
            parse_block_param(block_param)
        }
        "eth_getBalance" |
        "eth_getCode" |
        "eth_getTransactionCount" |
        "eth_call" |
        "eth_estimateGas" |
        "eth_createAccessList" |
        "eth_simulateV1" |
        "eth_feeHistory" => {
            let block_param = params.get(1).or_else(|| params.as_array()?.get(1))?;
            parse_block_param(block_param)
        }
        "eth_getStorageAt" | "eth_getProof" => parse_block_param(params.get(2)?),
        "eth_getLogs" => {
            let filter = params.get(0).or_else(|| params.as_array()?.first())?;
            if let Some(to_block) = filter.get("toBlock") {
                parse_block_param(to_block)
            } else if let Some(from_block) = filter.get("fromBlock") {
                parse_block_param(from_block)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Returns `true` if this is a request for logs up to the newest block.
fn asks_for_newest_logs(request: &JsonRpcRequest) -> bool {
    let filter = request.params.as_ref().and_then(|params| params.get(0)?.as_object());
    let Some(filter) = filter.filter(|_| request.method == "eth_getLogs") else {
        return false;
    };
    let field = |name| filter.get(name).filter(|value| !value.is_null());
    let is_newest =
        field("toBlock").is_none_or(|to| matches!(to.as_str(), Some("latest" | "pending")));
    is_newest && field("blockHash").is_none()
}

/// Length of a block hash as a hex string with `0x`.
const BLOCK_HASH_LENGTH: usize = 66;

/// Returns the text of a block parameter: a number, a tag or a hash, or the `blockNumber` in an
/// object as in EIP-1898.
fn block_param_text(value: &serde_json::Value) -> Option<&str> {
    value.get("blockNumber").unwrap_or(value).as_str()
}

/// Parses a block parameter value (hex string or tag, or an object with `blockNumber` as in
/// EIP-1898) into a block number.
///
/// Returns None for special tags like "latest", "pending", "earliest" since
/// these don't require a specific block number from the upstream, and for block hashes.
fn parse_block_param(value: &serde_json::Value) -> Option<u64> {
    use crate::utils::BlockParameter;

    let s = block_param_text(value)?;
    // With many leading zeros, a hash would look like a small number
    if s.len() == BLOCK_HASH_LENGTH {
        return None;
    }
    BlockParameter::parse_number(s)
}

/// Returns `true` if the response to this request contains the newest block of the upstream.
#[must_use]
pub fn asks_for_head(request: &JsonRpcRequest) -> bool {
    match request.method.as_str() {
        "eth_blockNumber" => true,
        "eth_getBlockByNumber" | "eth_getBlockReceipts" => request
            .params
            .as_ref()
            .and_then(|params| params.get(0))
            .and_then(block_param_text)
            .is_some_and(|block| matches!(block, "latest" | "pending")),
        _ => false,
    }
}

/// Extracts block number from a JSON-RPC response if available.
///
/// Supports extracting block numbers from:
/// - `eth_blockNumber` responses
/// - `eth_getBlockByNumber` responses (block.number field)
/// - `eth_getBlockByHash` responses (block.number field)
/// - `eth_getBlockReceipts` responses (blockNumber field of the first receipt)
///
/// The pending block does not exist yet, so it does not count.
#[must_use]
pub fn extract_block_number(request: &JsonRpcRequest, response: &JsonRpcResponse) -> Option<u64> {
    use crate::utils::BlockParameter;

    let first_param = request.params.as_ref().and_then(|params| params.get(0));
    if first_param.and_then(block_param_text) == Some("pending") {
        return None;
    }

    match request.method.as_str() {
        "eth_blockNumber" => response.result.as_ref().and_then(BlockParameter::from_json_value),
        "eth_getBlockByNumber" | "eth_getBlockByHash" => response
            .result
            .as_ref()
            .and_then(|result| result.get("number").and_then(BlockParameter::from_json_value)),
        "eth_getBlockReceipts" => response
            .result
            .as_ref()
            .and_then(|receipts| receipts.get(0)?.get("blockNumber"))
            .and_then(BlockParameter::from_json_value),
        _ => None,
    }
}

/// Whether an upstream says that something does not exist which another one may have.
///
/// Upstreams that lag behind or lack old data answer `null` for blocks, transactions and receipts
/// that exist. Blocks above the known chain tip are not expected to exist, and clients that wait
/// for the next block ask for them all the time.
#[must_use]
pub fn may_exist_elsewhere(request: &JsonRpcRequest, response: &JsonRpcResponse, tip: u64) -> bool {
    if response.error.is_some() || response.result.as_ref().is_some_and(|r| !r.is_null()) {
        return false;
    }
    match request.method.as_str() {
        "eth_getBlockByHash" | "eth_getTransactionByHash" | "eth_getTransactionReceipt" => true,
        "eth_getBlockByNumber" => {
            extract_requested_block(request).is_some_and(|number| number <= tip)
        }
        // Blocks that are named by a hash or a tag are expected to exist
        "eth_getBlockReceipts" => {
            extract_requested_block(request).is_none_or(|number| number <= tip)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_requested_block_is_the_second_parameter() {
        let requested = |method, block| {
            extract_requested_block(&JsonRpcRequest::new(
                method,
                Some(json!([{}, block])),
                json!(1),
            ))
        };
        for method in [
            "eth_getBalance",
            "eth_getTransactionCount",
            "eth_call",
            "eth_estimateGas",
            "eth_createAccessList",
            "eth_simulateV1",
        ] {
            assert_eq!(requested(method, json!("0x10")), Some(16), "{method}");
            assert_eq!(requested(method, json!({"blockNumber": "0x10"})), Some(16), "{method}");
            assert_eq!(requested(method, json!({"blockHash": "0x10"})), None, "{method}");
            assert_eq!(requested(method, json!("latest")), None, "{method}");
            assert_eq!(requested(method, json!(null)), None, "{method}");
        }
        assert_eq!(requested("eth_feeHistory", json!("0x10")), Some(16));
        assert_eq!(requested("eth_sendRawTransaction", json!("0x10")), None);
        assert_eq!(requested("eth_maxPriorityFeePerGas", json!("0x10")), None);
        assert_eq!(requested("eth_blobBaseFee", json!("0x10")), None);
    }

    #[test]
    fn test_requested_block_of_storage_and_proofs_is_the_third_parameter() {
        // The slot must not be taken for the block
        for (method, slot) in [("eth_getStorageAt", json!("0x5")), ("eth_getProof", json!(["0x5"]))]
        {
            let requested = |block: Option<serde_json::Value>| {
                let mut params = vec![json!("0xaa"), slot.clone()];
                params.extend(block);
                extract_requested_block(&JsonRpcRequest::new(method, Some(params.into()), json!(1)))
            };
            assert_eq!(requested(Some(json!("0x10"))), Some(16), "{method}");
            assert_eq!(requested(Some(json!({"blockNumber": "0x10"}))), Some(16), "{method}");
            assert_eq!(requested(Some(json!("latest"))), None, "{method}");
            assert_eq!(requested(None), None, "{method}");
            assert_eq!(extract_requested_block(&JsonRpcRequest::new(method, None, json!(1))), None);
        }
    }

    /// A hash that would be 255 as a number.
    const HASH: &str = "0x00000000000000000000000000000000000000000000000000000000000000ff";

    fn block_receipts(block: &serde_json::Value) -> JsonRpcRequest {
        JsonRpcRequest::new("eth_getBlockReceipts", Some(json!([block])), json!(1))
    }

    #[test]
    fn test_requested_block_of_receipts() {
        let requested = |block| extract_requested_block(&block_receipts(&block));
        assert_eq!(requested(json!("0x10")), Some(16));
        assert_eq!(requested(json!({"blockNumber": "0x10"})), Some(16));
        for other in [json!("latest"), json!(HASH), json!({"blockHash": HASH}), json!(null)] {
            assert_eq!(requested(other.clone()), None, "{other}");
        }
    }

    #[test]
    fn test_tags_count_in_an_object_as_well() {
        let answer = JsonRpcResponse::success(
            json!([{"blockNumber": "0x65"}]),
            std::sync::Arc::new(json!(1)),
        );
        for (tag, is_head, number) in [
            ("latest", true, Some(0x65)),
            ("pending", true, None),
            ("finalized", false, Some(0x65)),
            ("0x65", false, Some(0x65)),
        ] {
            for block in [json!(tag), json!({"blockNumber": tag})] {
                let request = block_receipts(&block);
                assert_eq!(asks_for_head(&request), is_head, "{block}");
                assert_eq!(extract_block_number(&request, &answer), number, "{block}");
            }
        }
    }

    #[test]
    fn test_missing_receipts_of_a_block_may_exist_elsewhere() {
        let answer = |result| JsonRpcResponse::success(result, std::sync::Arc::new(json!(1)));
        let missing =
            |block| may_exist_elsewhere(&block_receipts(&block), &answer(json!(null)), 100);
        for block in [
            json!("0x64"),
            json!({"blockNumber": "0x64"}),
            json!(HASH),
            json!({"blockHash": HASH}),
            json!("latest"),
        ] {
            assert!(missing(block.clone()), "{block}");
        }
        assert!(!missing(json!("0x65")));
        assert!(!missing(json!({"blockNumber": "0x65"})));
        // A block without transactions
        assert!(!may_exist_elsewhere(&block_receipts(&json!("0x64")), &answer(json!([])), 100));
    }
}
