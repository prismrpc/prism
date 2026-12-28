//! Consensus engine implementation for quorum-based RPC queries.
//!
//! This module provides the `ConsensusEngine` which orchestrates consensus
//! queries across multiple upstreams. The core consensus algorithm is
//! implemented in the [`super::quorum`] module.

use super::{
    caching::CachedData,
    config::{ConsensusConfig, DisputeBehavior, FailureBehavior, LowParticipantsBehavior},
    quorum,
    types::{ConsensusResult, ResponseGroup, SelectionMethod},
    validation,
};
use crate::{
    metrics::record_consensus_query,
    types::{Agreement, JsonRpcRequest, JsonRpcResponse},
    upstream::{
        answers::{is_unmatched, AnswerChecks, CheckedResponse, Relation, SetAside},
        endpoint::UpstreamEndpoint,
        errors::UpstreamError,
        router::{asks_for_head, extract_block_number, extract_requested_block},
        scoring::ScoringEngine,
    },
    utils::BlockParameter,
};
use alloy_primitives::B256;
use lru::LruCache;
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    num::NonZeroUsize,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{RwLock, Semaphore},
    task::JoinSet,
};
use tracing::{debug, info, warn};

use crate::upstream::misbehavior::MisbehaviorTracker;

/// How long to wait for upstreams whose answer cannot change the result anymore. Their answer is
/// still useful to find out if they disagree.
const STRAGGLER_WAIT: Duration = Duration::from_millis(500);

/// After each of these parts of the timeout, reserves are asked in place of upstreams that are
/// still silent. Some requests may take longer than the timeout, so waiting for their failure is no
/// option.
const PARTS_OF_TIMEOUT: u32 = 4;

/// How many times `max_count` upstreams are asked for one request, including the reserves. Clients
/// can cause requests that every upstream refuses.
const MAX_ROUNDS: usize = 2;

/// Returns `true` if the upstream has what was requested.
fn has_data(result: &Result<JsonRpcResponse, UpstreamError>) -> bool {
    let result = result.as_ref().ok().and_then(|response| response.result.as_ref());
    result.is_some_and(|result| !result.is_null())
}

/// What each upstream that was asked returned, or `None` if it did not answer in time.
type QueryResults<T = JsonRpcResponse> = Vec<Option<(Arc<str>, Result<T, UpstreamError>)>>;

/// The votes while upstreams still answer.
struct Tally<'a> {
    votes: quorum::Votes<'a>,
    /// With answers that do not match their hash. They only count here if there are no others
    all_votes: quorum::Votes<'a>,
    has_match: bool,
}

impl<'a> Tally<'a> {
    fn new(config: &'a ConsensusConfig, method: &str) -> Self {
        let votes = || quorum::Votes::new(config, method);
        Self { votes: votes(), all_votes: votes(), has_match: false }
    }

    fn votes(&self) -> &quorum::Votes<'a> {
        if self.has_match {
            &self.votes
        } else {
            &self.all_votes
        }
    }

    /// Returns `true` if another upstream should be asked in place of this one.
    fn add(
        &mut self,
        result: &Result<CheckedResponse, UpstreamError>,
        request: &JsonRpcRequest,
        checks: &AnswerChecks,
    ) -> bool {
        match result {
            Ok(answer) => {
                self.votes.add(&answer.response);
                self.all_votes.add(&answer.response);
                let data = answer.response.result.as_ref();
                self.has_match |= data.is_some_and(|data| !data.is_null());
                false
            }
            Err(UpstreamError::HashMismatch(answer)) if checks.may_be_used(answer) => {
                self.all_votes.add(answer.response());
                false
            }
            Err(e) => {
                if let Some(answer) = quorum::answer_of_error(e, &request.id) {
                    self.votes.add(&answer);
                    self.all_votes.add(&answer);
                }
                e.should_try_next_upstream(&request.method)
            }
        }
    }
}

pub struct ConsensusEngine {
    config: Arc<RwLock<ConsensusConfig>>,
    misbehavior_tracker: Option<Arc<MisbehaviorTracker>>,
    /// Semaphore for limiting concurrent consensus operations (backpressure)
    query_semaphore: Arc<Semaphore>,
    /// The hashes of blocks that enough upstreams have confirmed, by their number. Only blocks
    /// that are too old for a reorg
    agreed_blocks: Mutex<LruCache<u64, B256>>,
}

/// For how many blocks it is remembered that upstreams agree on them.
const AGREED_BLOCKS: NonZeroUsize = NonZeroUsize::new(10_000).unwrap();

/// Blocks up to this far below the chain tip are so new that a correct upstream may not have them
/// yet.
const RECENT_BLOCKS: u64 = 64;

/// Down to this far below the chain tip, correct upstreams can have different blocks for a moment
/// because of a reorg.
const FORK_DEPTH: u64 = 12;

/// Returns `true` if the answer depends on a block that moves on, like the latest or the finalized
/// one. Without a block, upstreams use the latest one.
fn asks_for_moving_block(request: &JsonRpcRequest) -> bool {
    let param = |index: usize| request.params.as_ref().and_then(|params| params.get(index));
    let block = match request.method.as_str() {
        "eth_blockNumber" => return true,
        "eth_getBlockByNumber" | "eth_getBlockReceipts" => param(0),
        "eth_getBalance" |
        "eth_getCode" |
        "eth_getTransactionCount" |
        "eth_call" |
        "eth_estimateGas" => param(1),
        "eth_getStorageAt" | "eth_getProof" => param(2),
        "eth_getLogs" => match param(0) {
            Some(filter) if filter.get("blockHash").is_some_and(|hash| !hash.is_null()) => {
                return false;
            }
            filter => filter.and_then(|filter| filter.get("toBlock")),
        },
        _ => return false,
    };
    match block {
        None | Some(serde_json::Value::Null) => true,
        // Some requests have the tag in an object, as in EIP-1898
        Some(block) => block
            .get("blockNumber")
            .unwrap_or(block)
            .as_str()
            .is_some_and(|tag| matches!(tag, "latest" | "pending" | "safe" | "finalized")),
    }
}

/// Returns `true` for estimates, suggestions and simulations. Each client software calculates them
/// in its own way, and some providers use their own formula, so different answers are not wrong.
///
/// Simulated blocks contain a time, a hash and error messages that the client software chooses.
fn is_estimate(method: &str) -> bool {
    matches!(
        method,
        "eth_estimateGas" |
            "eth_gasPrice" |
            "eth_maxPriorityFeePerGas" |
            "eth_blobBaseFee" |
            "eth_feeHistory" |
            "eth_createAccessList" |
            "eth_simulateV1"
    )
}

/// How the answers to a consensus query compare, for the metrics.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// At least `min_count` upstreams have the same answer
    Agreed,
    /// The answers contradict each other
    Conflict,
    /// There are different answers, but all of them can be from correct upstreams
    Timing,
    /// There are not enough answers to compare
    TooFew,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Agreed => "agreed",
            Self::Conflict => "conflict",
            Self::Timing => "timing",
            Self::TooFew => "too_few",
        }
    }
}

/// Returns the block that the block, transaction or receipts in this answer belong to.
fn block_of_data(response: &JsonRpcResponse) -> Option<u64> {
    let result = response.result.as_ref()?;
    // The receipts of a block are a list
    let result = result.get(0).unwrap_or(result);
    let number = result.get("number").or_else(|| result.get("blockNumber"))?;
    BlockParameter::from_json_value(number)
}

/// Returns `true` if the upstream does not know the data, or only as a pending transaction.
fn is_not_in_a_block(response: &JsonRpcResponse) -> bool {
    match &response.result {
        None | Some(serde_json::Value::Null) => response.error.is_none(),
        Some(result) => result.get("blockNumber").is_some_and(serde_json::Value::is_null),
    }
}

/// Returns `true` if two correct upstreams can give these answers because one of them got a new
/// block or transaction earlier than the other.
fn may_be_timing(
    request: &JsonRpcRequest,
    first: &JsonRpcResponse,
    second: &JsonRpcResponse,
    tip: u64,
) -> bool {
    let requested = extract_requested_block(request);
    if requested.is_some_and(|block| block > tip) {
        return true;
    }
    if !is_not_in_a_block(first) && !is_not_in_a_block(second) {
        return false;
    }
    // If no block is known, for example for a pending transaction, the data is new
    requested
        .or_else(|| block_of_data(first))
        .or_else(|| block_of_data(second))
        .is_none_or(|block| block.saturating_add(RECENT_BLOCKS) >= tip)
}

/// Returns `true` if only the block with this hash can be the answer.
fn names_block_by_hash(request: &JsonRpcRequest) -> bool {
    let param = request.params.as_ref().and_then(|params| params.get(0));
    match request.method.as_str() {
        "eth_getBlockByHash" => true,
        "eth_getBlockReceipts" => param.is_some_and(|block| {
            // Tags and numbers are shorter
            block
                .get("blockHash")
                .unwrap_or(block)
                .as_str()
                .is_some_and(|text| text.len() == 66)
        }),
        "eth_getLogs" => param
            .and_then(|filter| filter.get("blockHash"))
            .is_some_and(|hash| !hash.is_null()),
        _ => false,
    }
}

/// Returns the number and the hash of the block that a block, transaction, receipt or log is about.
fn block_id(data: &serde_json::Value) -> Option<(u64, &str)> {
    // The hash of a transaction is not the one of its block
    let (number, hash) = match data.get("blockNumber") {
        Some(number) => (number, data.get("blockHash")?),
        None => (data.get("number")?, data.get("hash")?),
    };
    Some((BlockParameter::from_json_value(number)?, hash.as_str()?))
}

/// Returns the elements of a list, or the only result.
fn elements(response: &JsonRpcResponse) -> &[serde_json::Value] {
    match &response.result {
        Some(serde_json::Value::Array(list)) => list,
        Some(single) => std::slice::from_ref(single),
        None => &[],
    }
}

/// Returns `true` if the answers are about different blocks near the chain tip. Two correct
/// upstreams can have them during a reorg.
///
/// In lists, the first difference decides, because the newest blocks come last.
fn may_be_fork(
    request: &JsonRpcRequest,
    first: &JsonRpcResponse,
    second: &JsonRpcResponse,
    tip: u64,
) -> bool {
    if names_block_by_hash(request) {
        return false;
    }
    elements(first)
        .iter()
        .zip(elements(second))
        .filter_map(|(first, second)| Some((block_id(first)?, block_id(second)?)))
        .find(|((_, first), (_, second))| !first.eq_ignore_ascii_case(second))
        .is_some_and(|((first, _), (second, _))| {
            first.min(second).saturating_add(FORK_DEPTH) >= tip
        })
}

impl ConsensusEngine {
    /// Creates a new consensus engine with the given configuration.
    ///
    /// Initializes the misbehavior tracker if `dispute_threshold` is configured
    /// and creates a semaphore for backpressure control.
    #[must_use]
    pub fn new(config: ConsensusConfig) -> Self {
        let misbehavior_tracker = if config.misbehavior_enabled() {
            let tracker = Arc::new(MisbehaviorTracker::new(config.misbehavior_config()));
            info!("misbehavior tracking enabled for consensus engine");
            Some(tracker)
        } else {
            None
        };

        let query_semaphore = Arc::new(Semaphore::new(config.max_concurrent_queries));

        Self {
            config: Arc::new(RwLock::new(config)),
            misbehavior_tracker,
            query_semaphore,
            agreed_blocks: Mutex::new(LruCache::new(AGREED_BLOCKS)),
        }
    }

    /// Returns whether consensus is enabled.
    pub async fn is_enabled(&self) -> bool {
        self.config.read().await.enabled
    }

    /// Returns whether a method requires consensus.
    pub async fn requires_consensus(&self, method: &str) -> bool {
        let config = self.config.read().await;
        config.enabled && config.methods.iter().any(|m| m == method)
    }

    /// Returns whether an answer may be stored in this part of the cache.
    ///
    /// `agreement` is [`JsonRpcResponse::agreement`]. If enough upstreams agreed, the answer can be
    /// used for all methods, and if they did not, for none. An answer from one upstream can be
    /// stored unless one of the methods that use this data needs consensus. The same applies to an
    /// answer with fields that were not compared, except for the method that was requested.
    pub async fn may_cache(&self, agreement: Option<Agreement>, data: CachedData) -> bool {
        let checked_for = match agreement {
            Some(Agreement { is_reached: false, .. }) => return false,
            Some(Agreement { only_for: None, .. }) => return true,
            Some(Agreement { only_for, .. }) => only_for,
            None => None,
        };
        let config = self.config.read().await;
        let needs_consensus = |method: &&str| {
            Some(*method) != checked_for && config.methods.iter().any(|other| other == method)
        };
        !config.enabled || !data.methods().iter().any(needs_consensus)
    }

    /// Updates the consensus configuration at runtime.
    ///
    /// Also updates the misbehavior tracker configuration if tracking is enabled. What is in the
    /// cache stays there, although it may not have been compared. Clear the cache if a method needs
    /// consensus from now on.
    pub async fn update_config(&self, config: ConsensusConfig) {
        // Update misbehavior tracker config if it exists
        if let Some(tracker) = &self.misbehavior_tracker {
            tracker.update_config(config.misbehavior_config()).await;
        }

        *self.config.write().await = config;
        info!("consensus configuration updated");
    }

    /// Returns a copy of the current configuration.
    pub async fn get_config(&self) -> ConsensusConfig {
        self.config.read().await.clone()
    }

    /// Returns the hash of an older block that enough upstreams have confirmed before.
    pub(crate) fn agreed_block(&self, number: u64) -> Option<B256> {
        self.agreed_blocks.lock().get(&number).copied()
    }

    /// Remembers that enough upstreams have confirmed this block, unless a reorg could replace it.
    pub(crate) fn remember_agreed_block(&self, number: u64, hash: B256, tip: u64) {
        if number.saturating_add(FORK_DEPTH) <= tip {
            self.agreed_blocks.lock().put(number, hash);
        }
    }

    /// Counts a request for which enough upstreams have confirmed the hash of the block.
    pub(crate) fn record_agreement(method: &str) {
        record_consensus_query(method, Outcome::Agreed.as_str());
    }

    /// Forgets the disputes of an upstream that was removed or replaced.
    pub(crate) fn remove_upstream(&self, name: &str) {
        if let Some(tracker) = &self.misbehavior_tracker {
            tracker.remove(name);
        }
    }

    /// Filters out upstreams currently in sit-out due to misbehavior.
    ///
    /// Returns only upstreams that are available for consensus queries.
    /// Optimized to avoid intermediate allocations by checking sit-out status inline.
    pub(crate) async fn filter_available_upstreams(
        &self,
        upstreams: Vec<Arc<UpstreamEndpoint>>,
    ) -> Vec<Arc<UpstreamEndpoint>> {
        if let Some(tracker) = &self.misbehavior_tracker {
            // Single-pass filter: check each upstream's sit-out status directly
            // Avoids 4 intermediate Vec/HashSet allocations from previous implementation
            let mut available = Vec::with_capacity(upstreams.len());
            for upstream in upstreams {
                if !tracker.is_in_sit_out(upstream.config().name.as_ref()).await {
                    available.push(upstream);
                }
            }
            available
        } else {
            // No misbehavior tracking - all upstreams available
            upstreams
        }
    }

    /// Records disputes for disagreeing upstreams in the misbehavior tracker.
    ///
    /// Called after consensus is determined to track upstreams that provided
    /// incorrect responses.
    async fn record_disputes(&self, disagreeing_upstreams: &[Arc<str>], method: &str) {
        if let Some(tracker) = &self.misbehavior_tracker {
            for upstream_name in disagreeing_upstreams {
                let sit_out_triggered = tracker.record_dispute(upstream_name, Some(method)).await;
                if sit_out_triggered {
                    warn!(
                        upstream = %upstream_name,
                        method = %method,
                        "upstream entered sit-out due to excessive consensus disputes"
                    );
                }
            }
        }
    }

    /// Executes a consensus query across multiple upstreams.
    ///
    /// Acquires a permit from the backpressure semaphore before executing.
    /// This prevents overwhelming upstreams during traffic spikes.
    ///
    /// The outcome of every query is recorded in the scoring engine.
    ///
    /// # Errors
    ///
    /// Returns `UpstreamError` variants:
    /// - `Timeout`: No permit was available, or no upstream answered in time
    /// - `NoHealthyUpstreams`: All upstreams are sitting out, or all of them failed
    /// - `ConsensusFailure`: Not enough upstreams, or no quorum, and the configuration asks for an
    ///   error in this case
    /// - `RpcError`: The upstreams rejected the request, or agree on an error like a revert
    pub async fn execute_consensus(
        &self,
        request: Arc<JsonRpcRequest>,
        upstreams: Vec<Arc<UpstreamEndpoint>>,
        scoring_engine: &Arc<ScoringEngine>,
    ) -> Result<ConsensusResult, UpstreamError> {
        self.execute_with_reserves(request, upstreams, Vec::new(), scoring_engine).await
    }

    /// Like [`Self::execute_consensus`], with further upstreams that may not have the requested
    /// block. They are the last reserves, and only then asked if they have it.
    pub(crate) async fn execute_with_reserves(
        &self,
        request: Arc<JsonRpcRequest>,
        upstreams: Vec<Arc<UpstreamEndpoint>>,
        unchecked: Vec<Arc<UpstreamEndpoint>>,
        scoring_engine: &Arc<ScoringEngine>,
    ) -> Result<ConsensusResult, UpstreamError> {
        let start = Instant::now();
        // Clone config immediately to release lock before any async operations.
        // This prevents blocking config updates during long-running consensus queries
        // (which include network calls that can take seconds under timeout).
        // The per-query allocation (~200 bytes) is acceptable vs lock contention.
        let config = self.config.read().await.clone();

        // Acquire backpressure permit with timeout to prevent unbounded queue growth
        let _permit = tokio::time::timeout(
            Duration::from_secs(config.timeout_seconds),
            self.query_semaphore.acquire(),
        )
        .await
        .map_err(|_| {
            warn!(
                method = %request.method,
                available_permits = self.query_semaphore.available_permits(),
                "consensus query permit acquisition timeout - backpressure applied"
            );
            UpstreamError::Timeout
        })?
        .map_err(|_| {
            // Semaphore closed - should not happen in normal operation
            UpstreamError::ConsensusFailure("consensus engine shutting down".to_string())
        })?;

        // Filter out upstreams currently in sit-out due to misbehavior
        let mut upstreams = self.filter_available_upstreams(upstreams).await;

        if upstreams.is_empty() {
            return Err(UpstreamError::NoHealthyUpstreams);
        }

        let mut only_leader = false;
        if upstreams.len() < config.min_count {
            match config.low_participants_behavior {
                LowParticipantsBehavior::ReturnError => {
                    record_consensus_query(&request.method, Outcome::TooFew.as_str());
                    return Err(UpstreamError::ConsensusFailure(format!(
                        "Insufficient upstreams: {} available, {} required",
                        upstreams.len(),
                        config.min_count
                    )));
                }
                LowParticipantsBehavior::OnlyBlockHeadLeader => {
                    upstreams = self
                        .select_block_head_leader(&upstreams, scoring_engine)
                        .await
                        .into_iter()
                        .collect();
                    only_leader = true;
                }
                LowParticipantsBehavior::AcceptAvailable => {}
            }
        }
        let mut upstreams = Self::by_preference(upstreams, scoring_engine);
        let checked = upstreams.len();
        if !only_leader {
            let unchecked = self.filter_available_upstreams(unchecked).await;
            upstreams.extend(Self::by_preference(unchecked, scoring_engine));
        }

        debug!(
            method = %request.method,
            upstream_count = checked.min(config.max_count),
            "executing consensus query"
        );

        let results =
            Self::query_upstreams(&request, &upstreams, checked, scoring_engine, &config).await;
        let mut result = self
            .decide(&request, &upstreams, results, config, only_leader, scoring_engine)
            .await?;
        result.metadata.duration_ms =
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(result)
    }

    /// Finds the result for the answers of the upstreams, and penalizes those that are wrong.
    ///
    /// With `only_leader`, one upstream was asked and there is nothing to compare.
    async fn decide(
        &self,
        request: &JsonRpcRequest,
        upstreams: &[Arc<UpstreamEndpoint>],
        results: QueryResults<CheckedResponse>,
        mut config: ConsensusConfig,
        only_leader: bool,
        scoring_engine: &ScoringEngine,
    ) -> Result<ConsensusResult, UpstreamError> {
        let (results, wrong) = Self::use_unmatched(request, results, upstreams, &config);
        if let Some(wrong) = wrong {
            let answers = results.iter().flatten().filter(|(_, result)| has_data(result)).count();
            let is_strict = matches!(config.failure_behavior, FailureBehavior::ReturnError);
            if answers == 0 || (is_strict && answers < config.min_count) {
                Self::record_outcome(request, &[], false, scoring_engine);
                return Err(UpstreamError::HashMismatch(wrong));
            }
        }
        let any_failed = results.iter().any(|result| !matches!(result, Some((_, Ok(_)))));
        let errors: Vec<_> = results
            .iter()
            .flatten()
            .filter_map(|(name, result)| {
                let error = result.as_ref().err()?;
                Some((Arc::clone(name), quorum::answer_of_error(error, &request.id)?))
            })
            .collect();
        // If a failure is an error, the results of the others still show the outcome
        let is_strict = matches!(config.failure_behavior, FailureBehavior::ReturnError);
        let other_results: Vec<_> = if is_strict && any_failed {
            let answered = |(name, result): &(Arc<str>, Result<JsonRpcResponse, _>)| {
                Some((Arc::clone(name), result.as_ref().ok()?.clone()))
            };
            results.iter().flatten().filter_map(answered).collect()
        } else {
            Vec::new()
        };
        let mut answers = match validation::process_query_results(results, &config) {
            Ok((answers, _)) => answers,
            Err(e) => {
                let answers = other_results.into_iter().chain(errors).collect();
                let agreed = Self::evaluate_failure(request, answers, config, scoring_engine);
                return Err(match e {
                    UpstreamError::ConsensusFailure(_) => e,
                    e => agreed.unwrap_or(e),
                });
            }
        };
        answers.extend(errors);

        // An answer is chosen even if it is not used, to find out how the answers compare
        let dispute_behavior = config.dispute_behavior;
        config.dispute_behavior = match dispute_behavior {
            _ if any_failed &&
                matches!(config.failure_behavior, FailureBehavior::UseHighestScore) =>
            {
                DisputeBehavior::PreferHighestScore
            }
            DisputeBehavior::RejectConflicts | DisputeBehavior::ReturnError => {
                DisputeBehavior::PreferBlockHeadLeader
            }
            chosen => chosen,
        };

        let result = if only_leader {
            let accept = ConsensusConfig {
                dispute_behavior: DisputeBehavior::PreferBlockHeadLeader,
                prefer_non_empty: false,
                ..config
            };
            let result = quorum::find_consensus(answers, &accept, &request.method, |_| 0.0)?;
            let groups = &result.metadata.response_groups;
            Self::record_outcome(request, groups, false, scoring_engine);
            result
        } else {
            let mut ranks = Self::ranks(upstreams, config.dispute_behavior, scoring_engine).await;
            if matches!(config.dispute_behavior, DisputeBehavior::PreferBlockHeadLeader) &&
                asks_for_head(request)
            {
                // The known height can be from before a reorg, or from another node of the provider
                Self::rank_by_answer(&mut ranks, request, &answers);
            }
            let result = quorum::find_consensus(answers, &config, &request.method, |name| {
                ranks.get(name).copied().unwrap_or_default()
            })?;
            let groups = &result.metadata.response_groups;
            let is_agreed = matches!(result.metadata.selection_method, SelectionMethod::Consensus);
            let outcome = Self::record_outcome(request, groups, is_agreed, scoring_engine);
            let is_accepted = result.consensus_achieved ||
                match dispute_behavior {
                    DisputeBehavior::ReturnError => false,
                    DisputeBehavior::RejectConflicts => outcome != Outcome::Conflict,
                    _ => true,
                };
            if !is_accepted {
                return Err(quorum::no_agreement(groups, &config));
            }
            // If the content does not match its hash, a majority does not show who is right
            if !is_unmatched(&result.response) {
                self.penalize(&result, request, scoring_engine, &config).await;
            }
            result
        };
        if let Some(error) = result.response.error {
            return Err(UpstreamError::RpcError(error.code, error.message, error.data));
        }
        Ok(result)
    }

    /// Turns answers that do not match their hash into normal ones, which are not cached. So one
    /// answer that matches, but is about another block, does not win against a majority.
    ///
    /// Answers that are certainly wrong, or may not be used because of the configuration, are left
    /// out. The second value is the first of them.
    ///
    /// If an answer only has another form than one in `results` that matches the same hash, the one
    /// that matches is preferred. But if every failure or disagreement is an error, and the others
    /// are not enough, it is still a vote.
    fn use_unmatched(
        request: &JsonRpcRequest,
        results: QueryResults<CheckedResponse>,
        upstreams: &[Arc<UpstreamEndpoint>],
        config: &ConsensusConfig,
    ) -> (QueryResults, Option<Box<SetAside>>) {
        let Some(checks) = upstreams.first().map(|upstream| upstream.answer_checks()) else {
            return (Vec::new(), None);
        };
        let answers: Vec<_> = results
            .iter()
            .flatten()
            .filter_map(|(_, result)| result.as_ref().ok())
            .collect();
        let needs_all = matches!(config.failure_behavior, FailureBehavior::ReturnError) ||
            matches!(config.dispute_behavior, DisputeBehavior::ReturnError);
        let is_replaced = |answer: &SetAside| {
            let is_better = |other: &&CheckedResponse| {
                checks.compare(answer, request, other) == Relation::Replacement
            };
            let count = answers.iter().copied().filter(|other| is_better(other)).count();
            count >= if needs_all { config.min_count } else { 1 }
        };
        let is_left_out: Vec<bool> = results
            .iter()
            .map(|result| match result {
                Some((_, Err(UpstreamError::HashMismatch(answer)))) => {
                    !checks.may_be_used(answer) || is_replaced(answer)
                }
                _ => false,
            })
            .collect();

        let mut wrong = None;
        let results = results.into_iter().zip(is_left_out).filter_map(|(result, is_left_out)| {
            let Some((name, result)) = result else {
                return Some(None);
            };
            let result = match result {
                Err(UpstreamError::HashMismatch(answer)) if is_left_out => {
                    wrong.get_or_insert(answer);
                    return None;
                }
                Err(UpstreamError::HashMismatch(answer)) => answer.into_answer(),
                result => result.map(|answer| answer.response),
            };
            Some(Some((name, result)))
        });
        (results.collect(), wrong)
    }

    /// Records the outcome of a query without a result, or with a failure that is an error.
    ///
    /// Returns the error that enough upstreams agree on, if there is one.
    fn evaluate_failure(
        request: &JsonRpcRequest,
        answers: Vec<(Arc<str>, JsonRpcResponse)>,
        mut config: ConsensusConfig,
        scoring_engine: &ScoringEngine,
    ) -> Option<UpstreamError> {
        // This one never returns an error itself
        config.dispute_behavior = DisputeBehavior::AcceptAnyValid;
        let result = quorum::find_consensus(answers, &config, &request.method, |_| 0.0).ok();
        let is_agreed = result.as_ref().is_some_and(|result| {
            matches!(result.metadata.selection_method, SelectionMethod::Consensus)
        });
        let groups = result.as_ref().map_or(&[][..], |result| &result.metadata.response_groups);
        Self::record_outcome(request, groups, is_agreed, scoring_engine);
        let error = result.filter(|_| is_agreed)?.response.error?;
        Some(UpstreamError::RpcError(error.code, error.message, error.data))
    }

    /// Returns the upstreams in the order in which they should be asked.
    ///
    /// Those that should be avoided at the moment come last. If scoring is enabled, a better score
    /// comes first. Upstreams without a score come before the others, so that they can get one.
    fn by_preference(
        upstreams: Vec<Arc<UpstreamEndpoint>>,
        scoring_engine: &ScoringEngine,
    ) -> Vec<Arc<UpstreamEndpoint>> {
        let score = |upstream: &UpstreamEndpoint| {
            let is_enabled = scoring_engine.is_enabled();
            let score = is_enabled.then(|| scoring_engine.get_score(&upstream.config().name));
            score.flatten().map_or(f64::INFINITY, |score| score.composite_score)
        };
        let mut rated: Vec<_> = upstreams
            .into_iter()
            .map(|upstream| (upstream.should_be_avoided(), score(&upstream), upstream))
            .collect();
        rated.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.total_cmp(&a.1)));
        rated.into_iter().map(|(_, _, upstream)| upstream).collect()
    }

    /// Queries multiple upstreams in parallel.
    ///
    /// Asks the first `max_count` upstreams. As many others are reserves: one of them is asked for
    /// each upstream that fails, refuses the request or is silent for too long, and as many as
    /// could decide the result if there is no agreement after all answers. More answers do not help
    /// if any failure is an error, or if each upstream has its own answer, see [`is_estimate`].
    ///
    /// Only the first `checked` upstreams are known to have the requested block. The others are
    /// asked for it before they get the request. If they do not have it, the next one is asked, and
    /// they do not count.
    ///
    /// Waits for all answers, but not longer than the configured timeout, and only for
    /// [`STRAGGLER_WAIT`] once the missing answers cannot change the result anymore. The result is
    /// `None` for upstreams that did not answer by then. It has the order of the upstreams, and
    /// only contains those that were asked.
    async fn query_upstreams(
        request: &Arc<JsonRpcRequest>,
        upstreams: &[Arc<UpstreamEndpoint>],
        checked: usize,
        scoring_engine: &Arc<ScoringEngine>,
        config: &ConsensusConfig,
    ) -> QueryResults<CheckedResponse> {
        let timeout = Duration::from_secs(config.timeout_seconds);
        let mut deadline = tokio::time::Instant::now() + timeout;
        // An interval of zero is not allowed
        let part = (timeout / PARTS_OF_TIMEOUT).max(Duration::from_millis(1));
        let mut replace_silent = tokio::time::interval(part);
        replace_silent.tick().await; // The first tick is immediate
        let requested_block = extract_requested_block(request);

        let mut queries = JoinSet::new();
        let mut results = Vec::with_capacity(upstreams.len());
        let mut without_block = Vec::new();
        let ask = |count: usize,
                   without_block: &[usize],
                   queries: &mut JoinSet<_>,
                   results: &mut Vec<_>| {
            let limit = config.max_count * MAX_ROUNDS + without_block.len();
            for upstream in upstreams.iter().take(limit).skip(results.len()).take(count) {
                let index = results.len();
                results.push(None);
                let request = Arc::clone(request);
                let upstream = Arc::clone(upstream);
                let scoring_engine = Arc::clone(scoring_engine);
                let unknown_block = requested_block.filter(|_| index >= checked);
                queries.spawn(async move {
                    if let Some(block) = unknown_block {
                        if !upstream.has_block(block).await {
                            return (index, None);
                        }
                    }
                    let result = Self::query_upstream(&upstream, &request, &scoring_engine).await;
                    (index, Some(result))
                });
            }
        };
        ask(config.max_count.min(checked), &without_block, &mut queries, &mut results);

        let mut tally = Tally::new(config, &request.method);
        // With `ReturnError`, every missing answer can still turn the result into an error
        let accepts_failures = !matches!(config.failure_behavior, FailureBehavior::ReturnError);

        loop {
            let finished = tokio::select! {
                biased;
                finished = queries.join_next() => match finished {
                    Some(finished) => finished,
                    None => break,
                },
                () = tokio::time::sleep_until(deadline) => break,
                _ = replace_silent.tick() => {
                    if accepts_failures && !tally.votes().is_decided(queries.len()) {
                        ask(queries.len(), &without_block, &mut queries, &mut results);
                    }
                    continue;
                }
            };

            let mut has_failed = false;
            if let Ok((index, None)) = finished {
                without_block.push(index);
                has_failed = true;
            } else if let Ok((index, Some(result))) = finished {
                has_failed = tally.add(&result, request, upstreams[index].answer_checks());
                results[index] = Some((Arc::clone(&upstreams[index].config().name), result));
            }

            if !accepts_failures {
                continue;
            }
            let votes = tally.votes();
            if votes.is_decided(queries.len()) {
                deadline = deadline.min(tokio::time::Instant::now() + STRAGGLER_WAIT);
                continue;
            }
            let mut more = usize::from(has_failed);
            if queries.is_empty() && !is_estimate(&request.method) {
                more = more.max(votes.missing_for_agreement());
            }
            ask(more, &without_block, &mut queries, &mut results);
        }

        if !queries.is_empty() {
            debug!(
                method = %request.method,
                missing = queries.len(),
                "not all upstreams answered the consensus query in time"
            );
        }
        // The other queries end by their own timeout. Without this they would be cancelled, and
        // nothing would notice that these upstreams do not answer.
        queries.detach_all();
        let asked = results.into_iter().enumerate();
        asked
            .filter_map(|(index, result)| (!without_block.contains(&index)).then_some(result))
            .collect()
    }

    /// Queries one upstream and records the outcome for its score.
    async fn query_upstream(
        upstream: &Arc<UpstreamEndpoint>,
        request: &JsonRpcRequest,
        scoring_engine: &ScoringEngine,
    ) -> Result<CheckedResponse, UpstreamError> {
        let name = &upstream.config().name;
        let start = Instant::now();
        let result = upstream.send_checked(request).await;
        scoring_engine.record_outcome(name, start.elapsed(), result.as_ref().err());

        match &result {
            // The chain tip is only updated for the selected answer
            Ok(CheckedResponse { response, .. }) => {
                if let Some(block) = extract_block_number(request, response) {
                    scoring_engine.observe_block(name, block, asks_for_head(request));
                }
            }
            Err(e) if e.is_timeout() => {
                let upstream = Arc::clone(upstream);
                tokio::spawn(async move { upstream.health_check().await });
            }
            Err(_) => {}
        }
        result
    }

    /// Finds out how the answers compare, and counts it. A conflict is also logged, without the
    /// parameters of the request.
    fn record_outcome(
        request: &JsonRpcRequest,
        groups: &[ResponseGroup],
        is_agreed: bool,
        scoring_engine: &ScoringEngine,
    ) -> Outcome {
        let tip = scoring_engine.chain_tip();
        let can_all_be_correct = || {
            is_estimate(&request.method) ||
                asks_for_moving_block(request) ||
                groups.iter().enumerate().all(|(index, first)| {
                    groups[index + 1..].iter().all(|second| {
                        may_be_timing(request, &first.response, &second.response, tip)
                    })
                })
        };
        let outcome = if is_agreed {
            Outcome::Agreed
        } else if groups.len() < 2 {
            Outcome::TooFew
        } else if can_all_be_correct() {
            Outcome::Timing
        } else {
            let answers: Vec<_> = groups.iter().map(|group| &group.upstreams).collect();
            warn!(method = %request.method, ?answers, "upstreams contradict each other");
            Outcome::Conflict
        };
        record_consensus_query(&request.method, outcome.as_str());
        outcome
    }

    /// Returns how much each upstream is trusted if there is no consensus.
    #[allow(clippy::cast_precision_loss)]
    async fn ranks(
        upstreams: &[Arc<UpstreamEndpoint>],
        dispute_behavior: DisputeBehavior,
        scoring_engine: &ScoringEngine,
    ) -> HashMap<Arc<str>, f64> {
        let mut ranks = HashMap::with_capacity(upstreams.len());
        for upstream in upstreams {
            let name = &upstream.config().name;
            let rank = match dispute_behavior {
                DisputeBehavior::PreferBlockHeadLeader => {
                    validation::newest_block(upstream, scoring_engine).await as f64
                }
                DisputeBehavior::PreferHighestScore => {
                    scoring_engine.get_score(name).map_or(0.0, |score| score.composite_score)
                }
                DisputeBehavior::RejectConflicts |
                DisputeBehavior::ReturnError |
                DisputeBehavior::AcceptAnyValid => 0.0,
            };
            ranks.insert(Arc::clone(name), rank);
        }
        ranks
    }

    /// Ranks upstreams by the block in their answer to a request for the newest one.
    #[allow(clippy::cast_precision_loss)]
    fn rank_by_answer(
        ranks: &mut HashMap<Arc<str>, f64>,
        request: &JsonRpcRequest,
        answers: &[(Arc<str>, JsonRpcResponse)],
    ) {
        for (name, response) in answers {
            if let Some(block) = extract_block_number(request, response) {
                ranks.insert(Arc::clone(name), block as f64);
            }
        }
    }

    /// Penalizes upstreams whose answer differs from the consensus.
    ///
    /// Disagreeing upstreams receive two complementary penalties:
    ///
    /// 1. **Scoring penalty** (`record_error`): Counts as a failed request and reduces the score,
    ///    which makes it less likely that the upstream is selected. Off if `disagreement_penalty`
    ///    is 0.
    ///
    /// 2. **Misbehavior tracking** (`record_disputes`): After `dispute_threshold` disputes, the
    ///    upstream is temporarily excluded from consensus queries.
    ///
    /// Without a quorum nothing shows which upstream is wrong, so nobody is penalized.
    ///
    /// Correct upstreams see new blocks and transactions at different times. So there is no penalty
    /// for requests that depend on the latest, safe or finalized block, and none if one side does
    /// not have a block, transaction or receipt that is new. Estimates and simulations are no
    /// reason either, see [`is_estimate`].
    ///
    /// The same applies to answers about different blocks near the tip, see [`may_be_fork`].
    ///
    /// Each provider has its own limits, for example for the gas of a call. So there is no penalty
    /// for an error, and none for a result that others did not get because of their limits.
    async fn penalize(
        &self,
        result: &ConsensusResult,
        request: &JsonRpcRequest,
        scoring_engine: &ScoringEngine,
        config: &ConsensusConfig,
    ) {
        if result.disagreeing_upstreams.is_empty() ||
            !matches!(result.metadata.selection_method, SelectionMethod::Consensus) ||
            asks_for_moving_block(request) ||
            is_estimate(&request.method)
        {
            return;
        }

        // The group of the selected response comes first
        let Some((selected, others)) = result.metadata.response_groups.split_first() else {
            return;
        };
        if selected.response.error.as_ref().is_some_and(|error| !quorum::is_revert(error)) {
            return;
        }
        let tip = scoring_engine.chain_tip();
        let is_wrong = |group: &&ResponseGroup| {
            !group.is_error() &&
                !may_be_timing(request, &selected.response, &group.response, tip) &&
                !may_be_fork(request, &selected.response, &group.response, tip)
        };
        let wrong: Vec<Arc<str>> = others
            .iter()
            .filter(is_wrong)
            .flat_map(|group| group.upstreams.iter().map(Arc::clone))
            .collect();

        if config.disagreement_penalty > 0.0 {
            for upstream_name in &wrong {
                scoring_engine.record_error(upstream_name);
                debug!(upstream = %upstream_name, "penalizing disagreeing upstream (scoring)");
            }
        }
        self.record_disputes(&wrong, &request.method).await;
    }

    /// Selects the upstream with the highest block number.
    #[allow(clippy::unused_self)]
    pub(crate) async fn select_block_head_leader(
        &self,
        upstreams: &[Arc<UpstreamEndpoint>],
        scoring_engine: &Arc<ScoringEngine>,
    ) -> Option<Arc<UpstreamEndpoint>> {
        validation::select_block_head_leader(upstreams, scoring_engine).await
    }
}
