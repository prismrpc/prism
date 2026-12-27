//! Smart adaptive routing strategy that combines all routing approaches.

use super::{asks_for_head, extract_block_number, may_exist_elsewhere, RoutingContext};
use crate::{
    types::{counted_method, Agreement, JsonRpcRequest, JsonRpcResponse},
    upstream::{consensus::SelectionMethod, endpoint::UpstreamEndpoint, errors::UpstreamError},
    utils::hex_buffer::format_hex_u64,
};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::{debug, warn};

/// How many upstreams are tried for one request.
const MAX_ATTEMPTS: usize = 3;

/// After this time no further upstream is tried. Attempts that are running can still finish.
const FAILOVER_WINDOW: Duration = Duration::from_secs(45);

/// How long a second upstream may take to find what the first one does not have.
const SECOND_OPINION_TIMEOUT: Duration = Duration::from_secs(5);

/// Smart router that automatically selects the best routing strategy.
///
/// Implements the current `send_request_auto()` logic with priority:
/// 1. Consensus (if required for this method)
/// 2. Scoring-based selection (if enabled)
/// 3. Hedged requests (if enabled and scoring disabled)
/// 4. Response-time-aware selection (fallback)
///
/// Without consensus, a request that fails because of the upstream is sent to the next one, and one
/// more upstream is asked if the first one does not have the block, transaction or receipt. If the
/// newest block was requested and another upstream has a newer one, that is the answer.
///
/// Transactions and the number of pending transactions are special, see
/// `send_transaction` and `highest_transaction_count`.
pub struct SmartRouter;

/// Why none of the upstreams answered a request.
pub(super) struct Failure {
    /// The most useful error.
    pub(super) error: UpstreamError,
    /// Whether an upstream may have done what was requested although it failed.
    pub(super) is_outcome_unknown: bool,
}

impl From<Failure> for UpstreamError {
    fn from(failure: Failure) -> Self {
        failure.error
    }
}

impl SmartRouter {
    /// Creates a new smart router.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Routes using consensus validation.
    async fn route_with_consensus(
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        let (capable_upstreams, unchecked) = ctx.get_upstreams_for_consensus(request).await;
        if capable_upstreams.is_empty() {
            return Err(ctx.unavailable_error(request).await);
        }

        // From before the request, because an upstream could catch up in the meantime
        let mut heights = HashMap::with_capacity(capable_upstreams.len() + unchecked.len());
        for upstream in capable_upstreams.iter().chain(&unchecked) {
            let name = Arc::clone(&upstream.config().name);
            heights.insert(name, upstream.get_health().await.latest_block);
        }
        let config = ctx.consensus_engine.get_config().await;
        let ignores_fields = config
            .ignore_fields
            .get(&request.method)
            .is_some_and(|fields| !fields.is_empty());

        let result = ctx
            .consensus_engine
            .execute_with_reserves(
                Arc::new(request.clone()),
                capable_upstreams,
                unchecked,
                &ctx.scoring_engine,
            )
            .await?;

        // The group of the selected response comes first
        let upstreams = result
            .metadata
            .response_groups
            .into_iter()
            .next()
            .map_or(vec![], |g| g.upstreams);
        let mut response = result.response;
        let method = result.metadata.selection_method;
        let mut confirmed: Vec<u64> =
            upstreams.iter().filter_map(|name| *heights.get(name)?).collect();
        confirmed.sort_unstable_by(|a, b| b.cmp(a));
        response.agreement = Some(Agreement {
            is_reached: matches!(method, SelectionMethod::Consensus),
            height: confirmed.get(config.min_count.saturating_sub(1)).copied(),
            only_for: ignores_fields.then(|| counted_method(&request.method)),
        });

        for upstream_name in &upstreams {
            Self::record_block(upstream_name, request, &response, ctx).await;
        }

        response.serving_upstream = upstreams.into_iter().next();
        Ok(response)
    }

    /// Sends the request to one upstream after the other until one of them answers.
    ///
    /// The next upstream is tried if the previous one failed, limits its requests or does not
    /// serve this one. Invalid requests and reverts are returned, because they are the same
    /// everywhere. The upstream is selected by score if scoring is enabled, and by response time
    /// otherwise.
    async fn route_with_failover(
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        let candidates = ctx.get_capable_upstreams(request).await;
        let error = if candidates.is_empty() {
            ctx.unavailable_error(request).await
        } else {
            UpstreamError::NoHealthyUpstreams
        };
        Ok(Self::try_upstreams(request, candidates, error, ctx).await?)
    }

    /// Sends the request to these upstreams until one of them answers. If all of them fail, the
    /// others that also have the requested block are tried.
    pub(super) async fn try_upstreams(
        request: &JsonRpcRequest,
        mut candidates: Vec<Arc<UpstreamEndpoint>>,
        mut last_error: UpstreamError,
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, Failure> {
        let mut is_outcome_unknown = false;
        let start = Instant::now();
        let known = Self::names(&candidates);
        let mut has_searched = false;
        let mut attempts = 0;

        while attempts < MAX_ATTEMPTS && start.elapsed() < FAILOVER_WINDOW {
            let Some(upstream) = Self::select_upstream(&candidates, ctx).await else {
                if has_searched {
                    break;
                }
                has_searched = true;
                candidates = ctx.find_other_upstreams(request, &known).await;
                continue;
            };
            candidates.retain(|candidate| !Arc::ptr_eq(candidate, &upstream));

            match Self::send_to_upstream(&upstream, request, ctx).await {
                Ok(response) => return Ok(response),
                Err(e) if e.should_try_next_upstream(&request.method) => {
                    let upstream = &upstream.config().name;
                    let (method, others) = (&request.method, candidates.len());
                    if e.is_request_error() {
                        // Clients can cause these at will
                        debug!(%upstream, %method, error = %e, others, "upstream refused the request");
                    } else if !matches!(e, UpstreamError::CircuitBreakerOpen) {
                        warn!(%upstream, %method, error = %e, others, "request to upstream failed");
                    }
                    // Nothing is sent if the circuit breaker is open, so that is not an attempt
                    attempts += usize::from(!matches!(e, UpstreamError::CircuitBreakerOpen));
                    is_outcome_unknown |= e.is_outcome_unknown();
                    last_error = last_error.or_more_useful(e);
                }
                Err(error) => return Err(Failure { error, is_outcome_unknown }),
            }
        }

        Err(Failure { error: last_error, is_outcome_unknown })
    }

    fn names(upstreams: &[Arc<UpstreamEndpoint>]) -> Vec<Arc<str>> {
        upstreams.iter().map(|upstream| Arc::clone(&upstream.config().name)).collect()
    }

    /// Selects the best of the given upstreams. One that should be avoided at the moment is only
    /// selected if there is no other.
    async fn select_upstream(
        candidates: &[Arc<UpstreamEndpoint>],
        ctx: &RoutingContext,
    ) -> Option<Arc<UpstreamEndpoint>> {
        let (avoided, preferred): (Vec<_>, Vec<_>) =
            candidates.iter().cloned().partition(|upstream| upstream.should_be_avoided());

        for upstreams in [preferred, avoided] {
            let selected = if ctx.scoring_engine.is_enabled() {
                let top_n = ctx.scoring_engine.get_config().top_n;
                ctx.load_balancer
                    .get_next_by_score_from(&ctx.scoring_engine, top_n, &upstreams)
                    .await
            } else {
                ctx.load_balancer.get_next_by_response_time_from(&upstreams).await
            };
            if selected.is_some() {
                return selected;
            }
        }
        None
    }

    /// Sends the request to this upstream and records the outcome for scoring.
    ///
    /// The upstream applies its own timeout for the method. A second, shorter timeout here would
    /// cancel the request before the failure is recorded. After a timeout, a health check finds
    /// out if the upstream still works or if only this request was too expensive.
    pub(super) async fn send_to_upstream(
        upstream: &Arc<UpstreamEndpoint>,
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        let upstream_name = &upstream.config().name;
        let start = Instant::now();

        let mut result = upstream.send_request(request).await;
        Self::record_outcome(upstream_name, request, start.elapsed(), &result, ctx).await;

        match &mut result {
            // Set the serving upstream name in the response for metrics tracking
            Ok(response) => response.serving_upstream = Some(Arc::clone(upstream_name)),
            Err(e) if e.is_timeout() => {
                let upstream = Arc::clone(upstream);
                tokio::spawn(async move { upstream.health_check().await });
            }
            Err(_) => {}
        }
        result
    }

    /// Records the outcome of a request for the score of the upstream.
    async fn record_outcome(
        upstream_name: &str,
        request: &JsonRpcRequest,
        latency: Duration,
        result: &Result<JsonRpcResponse, UpstreamError>,
        ctx: &RoutingContext,
    ) {
        ctx.scoring_engine.record_result(upstream_name, latency, result);
        if let Ok(response) = result {
            Self::record_block(upstream_name, request, response, ctx).await;
        }
    }

    /// Records the block number in a response, if there is one, for the upstream and as chain tip.
    async fn record_block(
        upstream_name: &str,
        request: &JsonRpcRequest,
        response: &JsonRpcResponse,
        ctx: &RoutingContext,
    ) {
        if let Some(block) = extract_block_number(request, response) {
            let _ = ctx.chain_state.update_tip_simple(block).await;
            ctx.scoring_engine.observe_block(upstream_name, block, asks_for_head(request));
        }
    }

    /// Routes using hedging for tail latency reduction.
    async fn route_with_hedge(
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        // The best upstream is asked first, and the others are its backups in this order
        let mut candidates = ctx.get_capable_upstreams(request).await;
        let mut upstreams = Vec::with_capacity(candidates.len());
        while let Some(upstream) = Self::select_upstream(&candidates, ctx).await {
            candidates.retain(|candidate| !Arc::ptr_eq(candidate, &upstream));
            upstreams.push(upstream);
        }
        let Some(primary) = upstreams.first() else {
            return Err(ctx.unavailable_error(request).await);
        };

        let primary_name = Arc::clone(&primary.config().name);
        let known = Self::names(&upstreams);
        let start = Instant::now();
        let result = ctx.hedger.execute_hedged(Arc::new(request.clone()), upstreams).await;

        let serving_name = match &result {
            Ok(response) => response.serving_upstream.as_ref().unwrap_or(&primary_name),
            Err(_) => &primary_name,
        };
        Self::record_outcome(serving_name, request, start.elapsed(), &result, ctx).await;
        match result {
            Err(e)
                if e.should_try_next_upstream(&request.method) &&
                    start.elapsed() < FAILOVER_WINDOW =>
            {
                let others = ctx.find_other_upstreams(request, &known).await;
                if others.is_empty() {
                    return Err(e);
                }
                Ok(Self::try_upstreams(request, others, e, ctx).await?)
            }
            result => result,
        }
    }

    /// Asks another upstream if the first one does not have what was requested.
    ///
    /// Keeps the first response if the other one does not have it either, fails or is too slow.
    async fn with_second_opinion(
        request: &JsonRpcRequest,
        response: JsonRpcResponse,
        ctx: &RoutingContext,
    ) -> JsonRpcResponse {
        if !may_exist_elsewhere(request, &response, ctx.chain_state.current_tip()) {
            return response;
        }
        let mut others = ctx.get_capable_upstreams(request).await;
        others.retain(|other| Some(&other.config().name) != response.serving_upstream.as_ref());
        if others.is_empty() {
            others = ctx.find_other_upstreams(request, response.serving_upstream.as_slice()).await;
        }
        let Some(second) = Self::ask_other(request, &others, ctx).await else {
            return response;
        };
        debug!(
            missing_at = response.serving_upstream.as_deref().unwrap_or("unknown"),
            found_at = second.serving_upstream.as_deref().unwrap_or("unknown"),
            method = %request.method,
            "another upstream has the requested data"
        );
        second
    }

    /// Sends the request to the best of these upstreams, and returns its response if it has what
    /// was requested. Returns `None` if it does not, fails or is too slow.
    async fn ask_other(
        request: &JsonRpcRequest,
        others: &[Arc<UpstreamEndpoint>],
        ctx: &RoutingContext,
    ) -> Option<JsonRpcResponse> {
        let other = Self::select_upstream(others, ctx).await?;
        let response = Self::send_to_upstream(&other, request, ctx);
        let response = tokio::time::timeout(SECOND_OPINION_TIMEOUT, response).await.ok()?.ok()?;
        response
            .result
            .as_ref()
            .is_some_and(|result| !result.is_null())
            .then_some(response)
    }

    /// Replaces the answer to `eth_blockNumber` or to a request for the block `latest` or its
    /// receipts if another upstream has a newer block.
    ///
    /// Otherwise clients would see new blocks late if the upstream that answers lags behind, and
    /// the chain would go back and forth between upstreams of different height.
    ///
    /// The number is known. The block, or its receipts, are requested by that number from an
    /// upstream that has it, and the first response is kept if that fails or is too slow.
    async fn with_newest_block(
        request: &JsonRpcRequest,
        mut response: JsonRpcResponse,
        ctx: &RoutingContext,
    ) -> JsonRpcResponse {
        let Some(newest) = ctx.newer_block(request, &response).await else {
            return response;
        };
        let newest = serde_json::Value::String(format_hex_u64(newest));
        if request.method == "eth_blockNumber" {
            response.result = Some(newest);
            return response;
        }

        let mut by_number = request.clone();
        let Some(block) = by_number.params.as_mut().and_then(|params| params.get_mut(0)) else {
            return response;
        };
        *block = newest;
        let mut others = ctx.get_capable_upstreams(&by_number).await;
        others.retain(|other| Some(&other.config().name) != response.serving_upstream.as_ref());
        Self::ask_other(&by_number, &others, ctx).await.unwrap_or(response)
    }

    /// Routes a request to the appropriate upstream(s) and returns the response.
    ///
    /// Applies routing strategies in priority order:
    /// 1. Consensus (if required for this method)
    /// 2. Scoring-based selection (if enabled)
    /// 3. Hedged requests (if enabled)
    /// 4. Response-time-aware selection (fallback)
    ///
    /// # Errors
    /// Returns `UpstreamError` if routing fails or no upstreams are available
    pub async fn route(
        &self,
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        // Early validation - fail fast if no upstreams available
        if !ctx.has_healthy_upstreams().await {
            return Err(UpstreamError::NoHealthyUpstreams);
        }

        // These have their own rules, whatever is configured
        if request.method == "eth_sendRawTransaction" {
            return Self::send_transaction(request, ctx).await;
        }
        if Self::asks_for_pending_count(request) {
            return Self::highest_transaction_count(request, ctx).await;
        }

        // Priority 1: Check if consensus is required for this method
        if ctx.consensus_engine.requires_consensus(&request.method).await {
            return Self::route_with_consensus(request, ctx).await;
        }

        // Priority 2 and 4: By score if scoring is enabled, or else by response time.
        // Priority 3: Hedging, which is not used together with scoring.
        let hedge = !ctx.scoring_engine.is_enabled() && ctx.hedger.get_config().enabled;
        let response = if hedge {
            Self::route_with_hedge(request, ctx).await?
        } else {
            Self::route_with_failover(request, ctx).await?
        };
        let response = Self::with_newest_block(request, response, ctx).await;
        Ok(Self::with_second_opinion(request, response, ctx).await)
    }
}

impl Default for SmartRouter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_smart_router_creation() {
        let router = SmartRouter::new();
        let default_router = SmartRouter;
        // Both should create valid routers
        assert_eq!(std::mem::size_of_val(&router), std::mem::size_of_val(&default_router));
    }
}

#[cfg(test)]
mod priority_tests {
    use super::*;
    use crate::{
        chain::ChainState,
        upstream::{
            consensus::{ConsensusConfig, ConsensusEngine},
            hedging::{HedgeConfig, HedgeExecutor},
            load_balancer::LoadBalancer,
            scoring::{ScoringConfig, ScoringEngine},
        },
    };
    use std::sync::Arc;

    /// Helper to create a `RoutingContext` with configurable features
    fn create_routing_context(
        consensus_enabled: bool,
        consensus_methods: Vec<String>,
        scoring_enabled: bool,
        hedging_enabled: bool,
    ) -> RoutingContext {
        let chain_state = Arc::new(ChainState::new());

        let consensus_config = ConsensusConfig {
            enabled: consensus_enabled,
            methods: consensus_methods,
            ..ConsensusConfig::default()
        };

        let scoring_config = ScoringConfig { enabled: scoring_enabled, ..ScoringConfig::default() };

        let hedge_config = HedgeConfig { enabled: hedging_enabled, ..HedgeConfig::default() };

        RoutingContext {
            load_balancer: Arc::new(LoadBalancer::new()),
            scoring_engine: Arc::new(ScoringEngine::new(scoring_config, chain_state.clone())),
            consensus_engine: Arc::new(ConsensusEngine::new(consensus_config)),
            hedger: Arc::new(HedgeExecutor::new(hedge_config)),
            chain_state,
        }
    }

    #[tokio::test]
    async fn test_priority_1_consensus_required_takes_precedence() {
        // When consensus is enabled AND the method requires consensus,
        // consensus routing should be used regardless of other settings.
        let ctx = create_routing_context(
            true,                                     // consensus enabled
            vec!["eth_getBlockByNumber".to_string()], // consensus methods
            true,                                     // scoring also enabled
            true,                                     // hedging also enabled
        );

        // Verify consensus is required for this method
        assert!(
            ctx.consensus_engine.requires_consensus("eth_getBlockByNumber").await,
            "eth_getBlockByNumber should require consensus"
        );

        // Even though scoring and hedging are enabled, consensus should take priority
        // because the method requires it
    }

    #[tokio::test]
    async fn test_priority_1_consensus_not_required_allows_fallthrough() {
        // When consensus is enabled but method doesn't require it,
        // should fall through to next priority level
        let ctx = create_routing_context(
            true,                                     // consensus enabled
            vec!["eth_getBlockByNumber".to_string()], // only this method requires consensus
            false,                                    // scoring disabled
            false,                                    // hedging disabled
        );

        // eth_blockNumber doesn't require consensus
        assert!(
            !ctx.consensus_engine.requires_consensus("eth_blockNumber").await,
            "eth_blockNumber should NOT require consensus"
        );
    }

    #[tokio::test]
    async fn test_priority_1_consensus_disabled_allows_fallthrough() {
        // When consensus is disabled, even methods in the list shouldn't use consensus
        let ctx = create_routing_context(
            false,                                    // consensus DISABLED
            vec!["eth_getBlockByNumber".to_string()], // method in list but disabled
            false,
            false,
        );

        // Method is in list but consensus is disabled
        assert!(
            !ctx.consensus_engine.requires_consensus("eth_getBlockByNumber").await,
            "Consensus disabled means no method requires consensus"
        );
    }

    #[tokio::test]
    async fn test_priority_2_scoring_enabled_takes_precedence_over_hedging() {
        // When consensus is not required but scoring is enabled,
        // scoring should be used even if hedging is also enabled
        let ctx = create_routing_context(
            false,  // consensus disabled
            vec![], // no consensus methods
            true,   // scoring ENABLED
            true,   // hedging also enabled
        );

        // Verify scoring is enabled
        assert!(ctx.scoring_engine.is_enabled(), "Scoring should be enabled");

        // Verify consensus is not required
        assert!(
            !ctx.consensus_engine.requires_consensus("eth_blockNumber").await,
            "Method should not require consensus"
        );

        // Since scoring is enabled, it should take priority over hedging
        // (This is verified by the SmartRouter.route() implementation)
    }

    #[tokio::test]
    async fn test_priority_2_scoring_disabled_allows_fallthrough() {
        let ctx = create_routing_context(
            false,  // consensus disabled
            vec![], // no consensus methods
            false,  // scoring DISABLED
            true,   // hedging enabled
        );

        assert!(!ctx.scoring_engine.is_enabled(), "Scoring should be disabled");
    }

    #[tokio::test]
    async fn test_priority_3_hedging_enabled_takes_precedence() {
        let ctx = create_routing_context(
            false,  // consensus disabled
            vec![], // no consensus methods
            false,  // scoring disabled
            true,   // hedging ENABLED
        );

        let hedge_config = ctx.hedger.get_config();
        assert!(hedge_config.enabled, "Hedging should be enabled");

        // With consensus and scoring disabled, hedging should be used
    }

    #[tokio::test]
    async fn test_priority_3_hedging_disabled_falls_to_simple() {
        let ctx = create_routing_context(
            false,  // consensus disabled
            vec![], // no consensus methods
            false,  // scoring disabled
            false,  // hedging DISABLED
        );

        let hedge_config = ctx.hedger.get_config();
        assert!(!hedge_config.enabled, "Hedging should be disabled");

        // All strategies disabled → should use simple response-time routing
    }

    #[tokio::test]
    async fn test_priority_4_simple_routing_fallback() {
        // When all other strategies are disabled, simple routing should be used
        let ctx = create_routing_context(
            false,  // consensus disabled
            vec![], // no consensus methods
            false,  // scoring disabled
            false,  // hedging disabled
        );

        // Verify all routing strategies are disabled
        assert!(
            !ctx.consensus_engine.requires_consensus("eth_blockNumber").await,
            "Consensus should not be required"
        );
        assert!(!ctx.scoring_engine.is_enabled(), "Scoring should be disabled");
        let hedge_config = ctx.hedger.get_config();
        assert!(!hedge_config.enabled, "Hedging should be disabled");

        // Simple routing (response-time selection) should be used as fallback
    }

    #[tokio::test]
    async fn test_priority_cascade_documentation() {
        // Test case: All enabled → Consensus wins for consensus methods
        {
            let ctx = create_routing_context(true, vec!["eth_getLogs".to_string()], true, true);
            assert!(ctx.consensus_engine.requires_consensus("eth_getLogs").await);
        }

        // Test case: Consensus disabled, Scoring + Hedging enabled → Scoring wins
        {
            let ctx = create_routing_context(
                false,
                vec![],
                true, // scoring enabled
                true, // hedging also enabled but lower priority
            );
            assert!(ctx.scoring_engine.is_enabled());
        }

        // Test case: Consensus + Scoring disabled, Hedging enabled → Hedging wins
        {
            let ctx = create_routing_context(
                false,
                vec![],
                false, // scoring disabled
                true,  // hedging enabled
            );
            assert!(ctx.hedger.get_config().enabled);
        }

        // Test case: All disabled → Simple routing
        {
            let ctx = create_routing_context(false, vec![], false, false);
            assert!(!ctx.consensus_engine.is_enabled().await);
            assert!(!ctx.scoring_engine.is_enabled());
            assert!(!ctx.hedger.get_config().enabled);
            // Simple routing is implicit fallback
        }
    }

    #[tokio::test]
    async fn test_per_method_consensus_configuration() {
        let ctx = create_routing_context(
            true,
            vec!["eth_getBlockByNumber".to_string(), "eth_getLogs".to_string()],
            false,
            false,
        );

        // Methods in the consensus list require consensus
        assert!(ctx.consensus_engine.requires_consensus("eth_getBlockByNumber").await);
        assert!(ctx.consensus_engine.requires_consensus("eth_getLogs").await);

        // Methods NOT in the list don't require consensus
        assert!(!ctx.consensus_engine.requires_consensus("eth_blockNumber").await);
        assert!(!ctx.consensus_engine.requires_consensus("eth_chainId").await);
        assert!(!ctx.consensus_engine.requires_consensus("eth_call").await);
    }

    #[tokio::test]
    async fn test_runtime_config_updates() {
        let ctx = create_routing_context(false, vec![], false, false);

        // Initially, nothing requires consensus
        assert!(!ctx.scoring_engine.is_enabled());

        // Update scoring config at runtime
        let new_scoring_config = ScoringConfig { enabled: true, ..ScoringConfig::default() };
        ctx.scoring_engine.update_config(new_scoring_config);

        // Now scoring should be enabled and affect routing
        assert!(ctx.scoring_engine.is_enabled());
    }

    #[tokio::test]
    async fn test_non_consensus_method_with_scoring() {
        let ctx = create_routing_context(
            true,                                     // consensus enabled
            vec!["eth_getBlockByNumber".to_string()], // only this method
            true,                                     // scoring enabled
            false,                                    // hedging disabled
        );

        // eth_blockNumber is NOT in consensus methods
        assert!(!ctx.consensus_engine.requires_consensus("eth_blockNumber").await);

        // So it should fall through to scoring
        assert!(ctx.scoring_engine.is_enabled());
    }
}
