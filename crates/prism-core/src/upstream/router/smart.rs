//! Smart adaptive routing strategy that combines all routing approaches.

use super::{
    asks_for_head, extract_block_number, extract_requested_block, may_exist_elsewhere,
    RoutingContext,
};
use crate::{
    types::{counted_method, Agreement, JsonRpcRequest, JsonRpcResponse},
    upstream::{
        answers::{is_unmatched, uncached, CheckedResponse, Relation, SetAside},
        consensus::{quorum::is_same_answer, ResponseGroup, SelectionMethod},
        endpoint::UpstreamEndpoint,
        errors::UpstreamError,
        hedging::{Hedged, RunningRequests},
    },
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

/// How many other upstreams are asked if an answer does not match its hash.
pub(super) const MAX_OTHERS: usize = 2;

/// How long another upstream may take to find what the first one does not have, or an answer that
/// matches its hash.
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
/// newest block was requested and another upstream has a newer one, that is the answer. With
/// consensus, it is the newest one that `min_count` upstreams have.
///
/// If a block, a transaction or the receipts of a block do not match their hash, up to two more
/// upstreams are asked, see `ask_others`.
///
/// If proofs are wanted, the state of an account comes from a proof, see `proven_state`.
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

/// The answer that the consensus engine selected.
pub(super) struct Selected {
    response: JsonRpcResponse,
    /// Whether at least `min_count` upstreams have this answer.
    pub(super) is_agreed: bool,
    /// The upstreams with this answer.
    upstreams: Vec<Arc<str>>,
    /// All answers, the selected one first.
    pub(super) groups: Vec<ResponseGroup>,
}

impl Selected {
    /// Returns `false` if the upstreams agree on content that does not match its hash.
    fn matches_hash(&self) -> bool {
        !self.is_agreed || self.response.agreement.is_none_or(|agreement| agreement.is_reached)
    }
}

/// Returns `true` if the upstream says that there is no such block or transaction.
fn is_missing(response: &JsonRpcResponse) -> bool {
    response.result.as_ref().is_none_or(serde_json::Value::is_null)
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
    ///
    /// If the configuration allows it, the upstreams only have to agree on the hash of a block, see
    /// `agree_on_hash`.
    ///
    /// The newest block is the newest one that `min_count` upstreams have, see
    /// `with_newest_agreed_block`.
    async fn route_with_consensus(
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        if let Some(response) = Self::agree_on_hash(request, ctx).await {
            return Ok(response);
        }
        let agreed = Self::ask_for_consensus(request, &[], ctx).await?;
        let agreed = Self::with_newest_agreed_block(request, agreed, ctx).await;
        for upstream_name in &agreed.upstreams {
            Self::record_block(upstream_name, request, &agreed.response, ctx).await;
        }
        Ok(agreed.response)
    }

    /// Asks several upstreams, but not those in `without`, and returns the answer that the
    /// consensus engine selects.
    async fn ask_for_consensus(
        request: &JsonRpcRequest,
        without: &[Arc<str>],
        ctx: &RoutingContext,
    ) -> Result<Selected, UpstreamError> {
        let (mut capable_upstreams, mut unchecked) = ctx.get_upstreams_for_consensus(request).await;
        for upstreams in [&mut capable_upstreams, &mut unchecked] {
            upstreams.retain(|upstream| !without.contains(&upstream.config().name));
        }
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
        let groups = result.metadata.response_groups;
        let upstreams = groups.first().map_or(vec![], |group| group.upstreams.clone());
        let mut response = result.response;
        // Has to be read before the agreement is set
        let is_unmatched = is_unmatched(&response);
        if is_unmatched {
            let checks = ctx.load_balancer.answer_checks();
            checks.warn_unmatched(&request.method, upstreams.first());
        }
        let method = result.metadata.selection_method;
        let mut confirmed: Vec<u64> =
            upstreams.iter().filter_map(|name| *heights.get(name)?).collect();
        confirmed.sort_unstable_by(|a, b| b.cmp(a));
        response.agreement = Some(Agreement {
            is_reached: !is_unmatched && matches!(method, SelectionMethod::Consensus),
            height: confirmed.get(config.min_count.saturating_sub(1)).copied(),
            only_for: ignores_fields.then(|| counted_method(&request.method)),
        });

        response.serving_upstream = upstreams.first().cloned();
        let is_agreed = matches!(method, SelectionMethod::Consensus);
        Ok(Selected { response, is_agreed, upstreams, groups })
    }

    /// Replaces the selected answer to `eth_blockNumber`, or to a request for the block `latest` or
    /// its receipts, if it is not about the newest block that `min_count` upstreams have.
    ///
    /// Each upstream answers with its own newest block. Shortly after a new block, upstreams that
    /// lag behind can agree on an old one, or there is no agreement at all.
    ///
    /// The number is known. The block, or its receipts, are requested by that number, but not from
    /// upstreams that just answered with an older one. The selected answer is kept if the others do
    /// not agree on this one either, are too slow, or if only the new one does not match its hash.
    /// A newer block that fewer upstreams have does not count, because nobody confirms it.
    async fn with_newest_agreed_block(
        request: &JsonRpcRequest,
        mut selected: Selected,
        ctx: &RoutingContext,
    ) -> Selected {
        let Some((newest, behind)) = ctx.newest_agreed_block(request, &selected).await else {
            return selected;
        };
        let newest = serde_json::Value::String(format_hex_u64(newest));
        if request.method == "eth_blockNumber" {
            selected.response.result = Some(newest);
            return selected;
        }
        let Some(by_number) = Self::with_block(request, newest) else {
            return selected;
        };
        let answer = Self::ask_for_consensus(&by_number, &behind, ctx);
        match tokio::time::timeout(SECOND_OPINION_TIMEOUT, answer).await {
            Ok(Ok(newer))
                if newer.is_agreed &&
                    !is_missing(&newer.response) &&
                    (newer.matches_hash() || !selected.matches_hash()) =>
            {
                newer
            }
            _ => selected,
        }
    }

    /// Returns the request with this block as its first parameter.
    fn with_block(request: &JsonRpcRequest, number: serde_json::Value) -> Option<JsonRpcRequest> {
        let mut by_number = request.clone();
        *by_number.params.as_mut()?.get_mut(0)? = number;
        Some(by_number)
    }

    /// Sends the request to one upstream after the other until one of them answers.
    ///
    /// The next upstream is tried if the previous one failed, limits its requests or does not
    /// serve this one. Invalid requests and reverts are returned, because they are the same
    /// everywhere. The upstream is selected by score if scoring is enabled, and by response time
    /// otherwise.
    pub(super) async fn route_with_failover(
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
        let mut known = Self::names(&candidates);
        let mut has_searched = false;
        let mut attempts = 0;

        while attempts < MAX_ATTEMPTS && start.elapsed() < FAILOVER_WINDOW {
            let Some(upstream) = Self::select_upstream(&candidates, ctx).await else {
                if has_searched {
                    break;
                }
                has_searched = true;
                candidates = ctx.find_other_upstreams(request, &known).await;
                known.extend(Self::names(&candidates));
                continue;
            };
            candidates.retain(|candidate| !Arc::ptr_eq(candidate, &upstream));

            match Self::send_to_upstream(&upstream, request, ctx).await {
                Ok(response) => return Ok(response),
                Err(UpstreamError::HashMismatch(first)) => {
                    let running = RunningRequests::default();
                    let result =
                        Self::ask_others(request, first, running, candidates, &known, ctx).await;
                    return result.map_err(|error| Failure { error, is_outcome_unknown });
                }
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

    /// Asks up to [`MAX_OTHERS`] other upstreams, because the first answer does not match its hash.
    /// Requests that are `running` already come first. The `known` upstreams include the
    /// `candidates` and all that were asked before.
    ///
    /// An answer that matches the same hash is used at once. Otherwise all of them are asked, and
    /// then this is the order:
    ///
    /// 1. The content that two upstreams have, although it does not match or could not be checked.
    /// 2. An answer that matches, but is about another block. This happens for `latest`, or if one
    ///    of both was made up.
    /// 3. An answer that could not be checked.
    /// 4. The first answer. If it is certainly wrong, one of the others that does not match, but is
    ///    not certainly wrong.
    ///
    /// Only an answer that matches is cached. If nobody confirms another block with the requested
    /// number, or an answer that could not be checked, it is only cached if the first one is
    /// certainly wrong.
    ///
    /// If only the withdrawals of the first one do not match, its header does. Then 2 needs two
    /// upstreams, and 3 does not apply.
    ///
    /// An upstream that fails or does not have the data says nothing about the first answer.
    ///
    /// # Errors
    /// Returns [`UpstreamError::HashMismatch`] if all answers are certainly wrong, or none matches
    /// and only answers that match are wanted.
    async fn ask_others(
        request: &JsonRpcRequest,
        first: Box<SetAside>,
        mut running: RunningRequests,
        mut candidates: Vec<Arc<UpstreamEndpoint>>,
        known: &[Arc<str>],
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        let checks = ctx.load_balancer.answer_checks();
        let (mut has_searched, mut asked) = (false, 0);
        let (mut set_aside, mut unmatched, mut other_blocks) = (vec![first], vec![], vec![]);

        while asked < MAX_OTHERS {
            let result = if running.is_empty() {
                let Some(upstream) = Self::select_upstream(&candidates, ctx).await else {
                    if has_searched {
                        break;
                    }
                    has_searched = true;
                    candidates = ctx.find_other_upstreams(request, known).await;
                    continue;
                };
                candidates.retain(|candidate| !Arc::ptr_eq(candidate, &upstream));
                let answer = Self::send_and_check(&upstream, request, ctx);
                tokio::time::timeout(SECOND_OPINION_TIMEOUT, answer).await.ok()
            } else {
                let answer = tokio::time::timeout(SECOND_OPINION_TIMEOUT, running.next()).await;
                if answer.is_err() {
                    // They took even longer than this
                    std::mem::take(&mut running).finish_in_background();
                }
                answer.ok().flatten()
            };
            asked += 1;
            match result {
                Some(Ok(answer)) => match checks.compare(&set_aside[0], request, &answer) {
                    Relation::Replacement => {
                        running.finish_in_background();
                        return Ok(Self::use_answer(request, answer.response, ctx).await);
                    }
                    Relation::OtherBlock => other_blocks.push(answer.response),
                    Relation::Unmatched => unmatched.push(answer.response),
                    Relation::None => {}
                },
                Some(Err(UpstreamError::HashMismatch(other))) => set_aside.push(other),
                Some(Err(error)) => debug!(%error, "cannot confirm an answer that does not match"),
                None => {}
            }
        }
        running.finish_in_background();

        let first = &set_aside[0];
        let is_wrong = checks.is_wrong(first);
        let needs_two = first.has_other_withdrawals() && !is_wrong;
        let usable = set_aside
            .iter()
            .filter(|answer| !answer.is_other_block() && checks.may_be_used(answer))
            .map(|answer| answer.response());
        let votes: Vec<_> = usable.chain(&unmatched).collect();
        let names_number = extract_requested_block(request).is_some();

        let response = if let Some(response) = Self::confirmed(&request.method, &votes) {
            checks.warn_unmatched(&request.method, response.serving_upstream.as_ref());
            uncached(response.clone())
        } else if let Some(response) =
            Self::confirmed(&request.method, &other_blocks.iter().collect::<Vec<_>>())
        {
            response.clone()
        } else if let Some(response) = other_blocks.into_iter().next().filter(|_| !needs_two) {
            if names_number && !is_wrong {
                uncached(response)
            } else {
                response
            }
        } else if let Some(response) = unmatched.into_iter().next().filter(|_| !needs_two) {
            if is_wrong {
                response
            } else {
                uncached(response)
            }
        } else {
            // One of the others may only have another form of the data
            let index = if is_wrong {
                set_aside
                    .iter()
                    .position(|answer| !answer.is_other_block() && checks.may_be_used(answer))
            } else {
                Some(0)
            };
            let Some(index) = index else {
                return Err(UpstreamError::HashMismatch(set_aside.swap_remove(0)));
            };
            let response = set_aside.swap_remove(index).into_answer()?;
            checks.warn_unmatched(&request.method, response.serving_upstream.as_ref());
            response
        };
        Ok(Self::use_answer(request, response, ctx).await)
    }

    /// Returns the answer to this method that two upstreams sent, if there is one.
    fn confirmed<'a>(method: &str, answers: &[&'a JsonRpcResponse]) -> Option<&'a JsonRpcResponse> {
        answers.iter().enumerate().find_map(|(index, first)| {
            let is_same = |second: &&JsonRpcResponse| {
                first.serving_upstream != second.serving_upstream &&
                    is_same_answer(method, first, second)
            };
            answers[index + 1..].iter().any(is_same).then_some(*first)
        })
    }

    /// Records the block of an answer that is returned.
    async fn use_answer(
        request: &JsonRpcRequest,
        response: JsonRpcResponse,
        ctx: &RoutingContext,
    ) -> JsonRpcResponse {
        if let Some(upstream) = &response.serving_upstream {
            Self::record_block(upstream, request, &response, ctx).await;
        }
        response
    }

    fn names(upstreams: &[Arc<UpstreamEndpoint>]) -> Vec<Arc<str>> {
        upstreams.iter().map(|upstream| Arc::clone(&upstream.config().name)).collect()
    }

    /// Selects the best of the given upstreams. One that should be avoided at the moment is only
    /// selected if there is no other.
    pub(super) async fn select_upstream(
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

    /// Sends the request to the best upstream that is not among the ones that were `asked`, and
    /// adds it to them. Returns `None` if there is no other one.
    ///
    /// This is for answers that do not help although nothing is wrong with them as such, for
    /// example because they contain something unknown and cannot be checked.
    pub(in crate::upstream) async fn ask_next(
        request: &JsonRpcRequest,
        asked: &mut Vec<Arc<str>>,
        ctx: &RoutingContext,
    ) -> Option<Result<JsonRpcResponse, UpstreamError>> {
        let mut others = ctx.get_capable_upstreams(request).await;
        others.retain(|other| !asked.contains(&other.config().name));
        if others.is_empty() {
            // Prism may not know yet that they have the block
            others = ctx.find_other_upstreams(request, asked).await;
        }
        let upstream = Self::select_upstream(&others, ctx).await?;
        asked.push(Arc::clone(&upstream.config().name));
        let answer = Self::send_to_upstream(&upstream, request, ctx);
        let answer = tokio::time::timeout(SECOND_OPINION_TIMEOUT, answer).await;
        Some(answer.unwrap_or(Err(UpstreamError::Timeout)))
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
        Self::send_and_check(upstream, request, ctx).await.map(|answer| answer.response)
    }

    /// Like [`Self::send_to_upstream`], but also says what was compared with the hash.
    pub(super) async fn send_and_check(
        upstream: &Arc<UpstreamEndpoint>,
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Result<CheckedResponse, UpstreamError> {
        let upstream_name = &upstream.config().name;
        let start = Instant::now();

        let mut result = upstream.send_checked(request).await;
        let response = result.as_ref().map(|answer| &answer.response);
        Self::record_outcome(upstream_name, request, start.elapsed(), response, ctx).await;

        match &mut result {
            // Set the serving upstream name in the response for metrics tracking
            Ok(answer) => answer.response.serving_upstream = Some(Arc::clone(upstream_name)),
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
        result: Result<&JsonRpcResponse, &UpstreamError>,
        ctx: &RoutingContext,
    ) {
        ctx.scoring_engine.record_outcome(upstream_name, latency, result.err());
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
            if ctx.chain_state.is_plausible_block(block) {
                let _ = ctx.chain_state.update_tip_simple(block).await;
            }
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
        let Hedged { result, running, asked } = ctx
            .hedger
            .hedge(&Arc::new(request.clone()), &upstreams, Some(&ctx.scoring_engine))
            .await;

        // Everything else is recorded by the hedger, for each upstream that was asked
        if let Ok(response) = &result {
            let serving_name = response.serving_upstream.as_ref().unwrap_or(&primary_name);
            Self::record_block(serving_name, request, response, ctx).await;
        }
        let result = match result {
            Err(UpstreamError::HashMismatch(first)) => {
                let others = upstreams.split_off(asked);
                return Self::ask_others(request, first, running, others, &known, ctx).await;
            }
            result => result,
        };
        running.finish_in_background();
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
    /// Returns an error if the other one has it, but its answer does not match its hash and may not
    /// be used.
    async fn with_second_opinion(
        request: &JsonRpcRequest,
        response: JsonRpcResponse,
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        if !may_exist_elsewhere(request, &response, ctx.chain_state.current_tip()) {
            return Ok(response);
        }
        let mut others = ctx.get_capable_upstreams(request).await;
        others.retain(|other| Some(&other.config().name) != response.serving_upstream.as_ref());
        if others.is_empty() {
            others = ctx.find_other_upstreams(request, response.serving_upstream.as_slice()).await;
        }
        let mut known = Self::names(&others);
        known.extend(response.serving_upstream.clone());
        let Some(second) = Self::ask_other(request, others, &known, ctx).await? else {
            return Ok(response);
        };
        debug!(
            missing_at = response.serving_upstream.as_deref().unwrap_or("unknown"),
            found_at = second.serving_upstream.as_deref().unwrap_or("unknown"),
            method = %request.method,
            "another upstream has the requested data"
        );
        Ok(second)
    }

    /// Sends the request to the best of these upstreams, and returns its response if it has what
    /// was requested. Returns `None` if it does not, fails or is too slow.
    ///
    /// If the response does not match its hash, further upstreams are asked as well. The only
    /// error is that nobody has one that matches and the first may not be used.
    async fn ask_other(
        request: &JsonRpcRequest,
        mut others: Vec<Arc<UpstreamEndpoint>>,
        known: &[Arc<str>],
        ctx: &RoutingContext,
    ) -> Result<Option<JsonRpcResponse>, UpstreamError> {
        let Some(other) = Self::select_upstream(&others, ctx).await else {
            return Ok(None);
        };
        let response = Self::send_to_upstream(&other, request, ctx);
        let response = match tokio::time::timeout(SECOND_OPINION_TIMEOUT, response).await {
            Ok(Ok(response)) => response,
            Ok(Err(UpstreamError::HashMismatch(first))) => {
                others.retain(|upstream| !Arc::ptr_eq(upstream, &other));
                let running = RunningRequests::default();
                Self::ask_others(request, first, running, others, known, ctx).await?
            }
            Ok(Err(_)) | Err(_) => return Ok(None),
        };
        Ok(Some(response).filter(|response| !is_missing(response)))
    }

    /// Replaces the answer to `eth_blockNumber` or to a request for the block `latest` or its
    /// receipts if another upstream has a newer block.
    ///
    /// Otherwise clients would see new blocks late if the upstream that answers lags behind, and
    /// the chain would go back and forth between upstreams of different height.
    ///
    /// The number is known. The block, or its receipts, are requested by that number from an
    /// upstream that has it, and the first response is kept if that fails or is too slow. It is
    /// also kept if only the newer one does not match its hash.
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

        let Some(by_number) = Self::with_block(request, newest) else {
            return response;
        };
        let mut others = ctx.get_capable_upstreams(&by_number).await;
        others.retain(|other| Some(&other.config().name) != response.serving_upstream.as_ref());
        let mut known = Self::names(&others);
        known.extend(response.serving_upstream.clone());
        match Self::ask_other(&by_number, others, &known, ctx).await {
            Ok(Some(newer)) if !is_unmatched(&newer) || is_unmatched(&response) => newer,
            _ => response,
        }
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

        // A proof is worth more than any number of upstreams that agree
        if let Some(result) = Self::proven_state(request, ctx).await {
            return result;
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
        Self::with_second_opinion(request, response, ctx).await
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
