//! Checks the answers of upstreams against their hashes, and decides what follows from a
//! difference.
//!
//! An answer that does not match is set aside, and the router asks other upstreams. See
//! [`crate::verification`] for the reasons. Nothing here takes an upstream out of service. If
//! another upstream has content that matches the same hash, the first one was wrong: this is
//! logged, lowers its score, and it is asked last for a while.

use super::{errors::UpstreamError, scoring::ScoringEngine};
use crate::{
    metrics::record_answer_check,
    types::{Agreement, JsonRpcRequest, JsonRpcResponse, UpstreamConfig},
    verification::{
        Check, Mismatch, Outcome, PartOutcome, Parts, Reason, ReceiptsMatch, Report, Requested,
        Verified, Verifier,
    },
};
use alloy_primitives::B256;
use lru::LruCache;
use parking_lot::Mutex;
use serde_json::Value;
use std::{
    fmt,
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

/// For how many blocks and transactions it is remembered who sent content that does not match.
const ACCUSATIONS: NonZeroUsize = NonZeroUsize::new(1000).unwrap();

/// How long an upstream that was wrong is only asked if there is no other.
const PAUSE_MS: u64 = 60_000;

/// How often the log says that answers are used although they do not match.
const WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// A part of a block, or a transaction, by its hash.
type Subject = (Check, B256);

/// An answer, and what its check has found out.
#[derive(Debug)]
pub(super) struct CheckedResponse {
    pub(super) response: JsonRpcResponse,
    /// Empty if there was nothing to check
    pub(super) parts: Parts,
}

/// An answer that does not match its hash, while other upstreams are asked.
pub struct SetAside {
    upstream: Arc<str>,
    mismatch: Mismatch,
    response: JsonRpcResponse,
    /// Whether the client gets it if no other upstream has an answer that matches
    may_be_used: bool,
}

impl SetAside {
    /// Returns the answer if it may be used. It must not be cached.
    pub(super) fn into_answer(self: Box<Self>) -> Result<JsonRpcResponse, UpstreamError> {
        if self.may_be_used {
            Ok(uncached(self.response))
        } else {
            Err(UpstreamError::HashMismatch(self))
        }
    }

    /// Returns `true` if the header matches its hash, but not the withdrawals.
    pub(super) fn has_other_withdrawals(&self) -> bool {
        self.mismatch.check == Check::Withdrawals
    }

    /// Returns `true` if this is another block than the requested one.
    pub(super) fn is_other_block(&self) -> bool {
        self.mismatch.is_other_block
    }

    pub(super) fn response(&self) -> &JsonRpcResponse {
        &self.response
    }
}

impl fmt::Display for SetAside {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the {} does not match", self.mismatch.what)
    }
}

/// Without the answer, which can be a whole block.
impl fmt::Debug for SetAside {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetAside")
            .field("mismatch", &self.mismatch)
            .field("may_be_used", &self.may_be_used)
            .finish_non_exhaustive()
    }
}

/// What an answer says about the one that was set aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Relation {
    /// It is used in its place, because its content matches the same hash
    Replacement,
    /// It matches, but it is about another block. One of both can be made up
    OtherBlock,
    /// It could not be checked, or it does not match either, but this calculation is suspended
    Unmatched,
    /// The upstream does not have the data
    None,
}

/// Marks an answer so that it is not cached, because it does not match its hash, or because it
/// replaces one like this and could not be checked.
pub(super) fn uncached(mut response: JsonRpcResponse) -> JsonRpcResponse {
    response.agreement = Some(Agreement::NONE);
    response
}

/// Returns `true` if this answer is only used because no upstream has one that matches. Consensus
/// uses the same mark later, so this is for answers from a single upstream.
pub(super) fn is_unmatched(response: &JsonRpcResponse) -> bool {
    response.agreement == Some(Agreement::NONE)
}

/// What happens to an upstream that was wrong. It has no influence on its health or its circuit
/// breaker.
#[derive(Clone)]
pub(super) struct Consequences {
    /// Until when (ms since epoch) the upstream is asked last
    avoid_until: Arc<AtomicU64>,
    failed_requests: Arc<AtomicU64>,
}

impl Consequences {
    pub(super) fn new(avoid_until: Arc<AtomicU64>, failed_requests: Arc<AtomicU64>) -> Self {
        Self { avoid_until, failed_requests }
    }
}

/// An upstream that sent content that does not match.
struct Accused {
    upstream: Arc<str>,
    mismatch: Mismatch,
    consequences: Consequences,
}

/// Checks the answers of all upstreams of a chain.
pub struct AnswerChecks {
    verifier: Arc<Verifier>,
    scoring: Option<Arc<ScoringEngine>>,
    accused: Mutex<LruCache<Subject, Vec<Accused>>>,
    /// Limits how many long checks run at the same time
    long_checks: Arc<Semaphore>,
    last_warning: Mutex<Option<Instant>>,
}

impl Default for AnswerChecks {
    fn default() -> Self {
        Self::new(Arc::default())
    }
}

impl AnswerChecks {
    /// Creates the checks for all upstreams that share this verifier.
    #[must_use]
    pub fn new(verifier: Arc<Verifier>) -> Self {
        let threads = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        Self {
            verifier,
            scoring: None,
            accused: Mutex::new(LruCache::new(ACCUSATIONS)),
            long_checks: Arc::new(Semaphore::new(threads)),
            last_warning: Mutex::new(None),
        }
    }

    /// Lowers the scores of upstreams that were wrong.
    #[must_use]
    pub fn with_scoring(mut self, scoring: Arc<ScoringEngine>) -> Self {
        self.scoring = Some(scoring);
        self
    }

    /// Returns what compares the answers with their hashes.
    #[must_use]
    pub fn verifier(&self) -> &Verifier {
        &self.verifier
    }

    /// Forgets what a provider sent before it was removed or replaced.
    pub(super) fn forget_upstream(&self, name: &str) {
        self.verifier.forget_upstream(name);
        for (_, accused) in self.accused.lock().iter_mut() {
            accused.retain(|accused| *accused.upstream != *name);
        }
    }

    /// Returns `true` if another upstream had content that matches the same hash, in the same form.
    /// This can have changed since the answer was set aside.
    pub(super) fn is_wrong(&self, answer: &SetAside) -> bool {
        self.verifier.is_wrong(&answer.mismatch, &answer.upstream)
    }

    /// Returns `true` if the client may get this answer although it does not match.
    pub(super) fn may_be_used(&self, answer: &SetAside) -> bool {
        answer.may_be_used && !self.is_wrong(answer)
    }

    /// Finds out what another answer says about the one that was set aside.
    pub(super) fn compare(
        &self,
        first: &SetAside,
        request: &JsonRpcRequest,
        answer: &CheckedResponse,
    ) -> Relation {
        let Mismatch { check, subject, is_other_block, .. } = first.mismatch;
        let (requested, result) = match (Requested::by(request), &answer.response.result) {
            (Some(requested), Some(result)) if !result.is_null() => (requested, result),
            _ => return Relation::None,
        };
        if result.as_array().is_some_and(Vec::is_empty) {
            // An upstream that lags behind can return an empty list as well
            return if self.verifier.has_no_receipts(subject) {
                Relation::Replacement
            } else {
                Relation::None
            };
        }
        let has_verified = |check| answer.parts.contains(&(check, PartOutcome::Verified));
        if has_verified(Check::Chain) {
            // It is the proven block. After a reorg, a transaction can be in another one
            let is_same_height = first.mismatch.block.is_some() &&
                requested.block_in(result).map(|(number, _)| number) == first.mismatch.block;
            if is_same_height || matches!(requested, Requested::Transaction(_)) {
                return Relation::Replacement;
            }
        }
        let is_verified = has_verified(check);
        if is_verified && (is_other_block || requested.hash_in(result) == Some(subject)) {
            return Relation::Replacement;
        }
        if is_verified {
            Relation::OtherBlock
        } else {
            Relation::Unmatched
        }
    }

    /// Logs that the client gets an answer that does not match, but not for each request.
    pub(super) fn warn_unmatched(&self, method: &str, upstream: Option<&Arc<str>>) {
        let mut last_warning = self.last_warning.lock();
        if last_warning.is_some_and(|last| last.elapsed() < WARNING_INTERVAL) {
            return;
        }
        *last_warning = Some(Instant::now());
        tracing::warn!(
            method,
            upstream = upstream.map(AsRef::as_ref),
            "no provider has an answer that matches its hash, so one that does not is used, but not \
             cached. Set verification.strict to return an error instead"
        );
    }

    /// Penalizes an upstream, because another one had content that matches the same hash.
    fn penalize(&self, accused: &Accused) {
        let check = accused.mismatch.check;
        let Accused { upstream, .. } = accused;
        if check == Check::Chain {
            tracing::warn!(
                %upstream,
                block = accused.mismatch.block,
                "provider sent a block that is not part of the chain, the light client has proven \
                 another one"
            );
        } else {
            tracing::warn!(
                %upstream,
                check = check.as_str(),
                "provider sent wrong content, another one has content that matches the same hash"
            );
        }
        self.punish(check, upstream, &accused.consequences);
    }

    /// Counts wrong content, and lets the upstream be asked last for a while.
    fn punish(&self, check: Check, upstream: &Arc<str>, consequences: &Consequences) {
        record_answer_check(upstream, check.as_str(), "wrong");
        consequences.failed_requests.fetch_add(1, Ordering::Relaxed);
        let until = super::endpoint::now_ms() + PAUSE_MS;
        consequences.avoid_until.fetch_max(until, Ordering::Relaxed);
        if let Some(scoring) = &self.scoring {
            scoring.record_error(upstream);
        }
    }

    /// Penalizes those who sent content that is wrong, now that another upstream has content that
    /// matches.
    fn resolve(&self, verified: &Verified, parts: &Parts) {
        for (check, _) in parts.iter().filter(|(_, outcome)| *outcome == PartOutcome::Verified) {
            let subject = (*check, verified.hash);
            let Some(accused) = self.accused.lock().pop(&subject) else {
                continue;
            };
            let is_wrong =
                |accused: &Accused| self.verifier.is_wrong(&accused.mismatch, &accused.upstream);
            let (wrong, others): (Vec<_>, Vec<_>) = accused.into_iter().partition(is_wrong);
            for accused in &wrong {
                self.penalize(accused);
            }
            for accused in others {
                self.accuse(accused);
            }
        }
    }

    fn accuse(&self, accused: Accused) {
        let subject = (accused.mismatch.check, accused.mismatch.subject);
        let mut all = self.accused.lock();
        let others = all.get_or_insert_mut(subject, Vec::new);
        if !others.iter().any(|other| other.upstream == accused.upstream) {
            others.push(accused);
        }
    }
}

/// Checks the answers of one upstream.
#[derive(Clone)]
pub(super) struct AnswerCheck {
    shared: Arc<AnswerChecks>,
    upstream: Arc<str>,
    chain_id: u64,
    consequences: Consequences,
}

impl AnswerCheck {
    pub(super) fn new(
        shared: Arc<AnswerChecks>,
        config: &UpstreamConfig,
        consequences: Consequences,
    ) -> Self {
        let (upstream, chain_id) = (Arc::clone(&config.name), config.chain_id);
        Self { shared, upstream, chain_id, consequences }
    }

    pub(super) fn shared(&self) -> &AnswerChecks {
        &self.shared
    }

    /// Returns `true` if the light client has proven another block for this number.
    pub(super) fn has_other_proven_block(&self, number: u64, hash: [u8; 32]) -> bool {
        self.shared.verifier.proven_blocks().has_other((number, hash.into()))
    }

    /// Counts whether the state of an account matches the proven block.
    pub(super) fn record_state(&self, is_proven: bool) {
        let outcome = if is_proven {
            PartOutcome::Verified
        } else {
            PartOutcome::Mismatch
        };
        record_answer_check(&self.upstream, Check::State.as_str(), outcome.as_str());
    }

    /// Returns the receipts of this block again, unless only those may be cached that were compared
    /// completely, and these were not.
    pub(super) async fn cacheable_receipts(&self, block: B256, receipts: Value) -> Option<Value> {
        let verifier = Arc::clone(&self.shared.verifier);
        if !verifier.caches_only_checked_receipts() {
            return Some(receipts);
        }
        let check = tokio::task::spawn_blocking(move || {
            let result = verifier.compare_receipts(block, receipts.as_array()?);
            (result == ReceiptsMatch::Yes).then_some(receipts)
        });
        check.await.ok().flatten()
    }

    /// Penalizes the upstream, because what it sent for this block is certainly wrong.
    pub(super) fn penalize_wrong(&self, check: Check, block: u64) {
        tracing::warn!(
            upstream = %self.upstream,
            block,
            check = check.as_str(),
            "provider sent content that does not match the block"
        );
        self.shared.punish(check, &self.upstream, &self.consequences);
    }

    /// Returns the answer, or [`UpstreamError::HashMismatch`] if it does not match its hash.
    pub(super) async fn check(
        &self,
        request: &JsonRpcRequest,
        mut response: JsonRpcResponse,
    ) -> Result<CheckedResponse, UpstreamError> {
        let Some(requested) = Requested::by(request) else {
            return Ok(CheckedResponse { response, parts: Parts::new() });
        };
        let Some(result) = response.result.take() else {
            return Ok(CheckedResponse { response, parts: Parts::new() });
        };
        let (result, checked) = self.examine(requested, result).await;
        response.result = Some(result);
        match checked {
            Ok(parts) => Ok(CheckedResponse { response, parts }),
            Err(mismatch) => {
                let upstream = Arc::clone(&self.upstream);
                response.serving_upstream = Some(Arc::clone(&upstream));
                let may_be_used = !mismatch.is_wrong && !self.shared.verifier.is_strict();
                let answer = SetAside { upstream, mismatch: *mismatch, response, may_be_used };
                Err(UpstreamError::HashMismatch(Box::new(answer)))
            }
        }
    }

    /// Checks a result. Returns it again, with what was found out about its parts, or with the
    /// difference if it does not match its hash.
    pub(super) async fn examine(
        &self,
        requested: Requested,
        result: Value,
    ) -> (Value, Result<Parts, Box<Mismatch>>) {
        if result.is_null() || !self.shared.verifier.is_enabled() {
            return (result, Ok(Parts::new()));
        }
        let (result, Report { outcome, parts }) = self.run(requested, result).await;
        for (check, outcome) in &parts {
            record_answer_check(&self.upstream, check.as_str(), outcome.as_str());
        }
        let checked = match outcome {
            Outcome::Unchecked(_) => Ok(parts),
            Outcome::Verified(verified) => {
                self.shared.resolve(&verified, &parts);
                Ok(parts)
            }
            Outcome::Mismatch(mismatch) => {
                tracing::debug!(upstream = %self.upstream, ?mismatch, "answer does not match its hash");
                let (upstream, consequences) =
                    (Arc::clone(&self.upstream), self.consequences.clone());
                let accused = Accused { upstream, mismatch: mismatch.clone(), consequences };
                if mismatch.is_wrong {
                    self.shared.penalize(&accused);
                } else if mismatch.check != Check::Chain {
                    // A replaced block is normal during a reorg
                    self.shared.accuse(accused);
                }
                Err(Box::new(mismatch))
            }
        };
        (result, checked)
    }

    /// Runs the check, on another thread if it takes long.
    async fn run(&self, requested: Requested, result: Value) -> (Value, Report) {
        let verifier = Arc::clone(&self.shared.verifier);
        let (chain_id, upstream) = (self.chain_id, Arc::clone(&self.upstream));
        if !Verifier::takes_long(&result) {
            let report = verifier.check(chain_id, &upstream, requested, &result);
            return (result, report);
        }
        // Never closed, so this cannot fail
        let permit = Arc::clone(&self.shared.long_checks).acquire_owned().await;
        let result = Arc::new(result);
        let checked = Arc::clone(&result);
        let report = tokio::task::spawn_blocking(move || {
            // The check goes on if the client closes the connection, and counts until it ends
            let _permit = permit;
            verifier.check(chain_id, &upstream, requested, &checked)
        });
        let report = report.await.unwrap_or_else(|error| {
            tracing::error!(%error, "check of an answer failed");
            Report { outcome: Outcome::Unchecked(Reason::Unreadable), parts: Parts::new() }
        });
        // The task has ended, so this does not copy
        (Arc::unwrap_or_clone(result), report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        upstream::scoring::ScoringConfig,
        verification::{
            test_data::{hoodi, TestBlock},
            RequestedBlock::Tag,
        },
    };
    use serde_json::json;

    struct Setup {
        checks: Arc<AnswerChecks>,
        scoring: Arc<ScoringEngine>,
        data: TestBlock,
    }

    impl Setup {
        fn new() -> Self {
            let scoring = Arc::new(ScoringEngine::new(ScoringConfig::default(), Arc::default()));
            let checks = AnswerChecks::default().with_scoring(Arc::clone(&scoring));
            let [data, _] = hoodi();
            Self { checks: Arc::new(checks), scoring, data }
        }

        fn upstream(&self, name: &str) -> AnswerCheck {
            let config = UpstreamConfig { name: name.into(), ..UpstreamConfig::default() };
            let consequences = Consequences::new(Arc::default(), Arc::default());
            AnswerCheck::new(Arc::clone(&self.checks), &config, consequences)
        }

        fn wrong_block(&self) -> Value {
            let mut block = self.data.block.clone();
            block["transactions"].as_array_mut().unwrap().pop();
            block
        }
    }

    /// Returns whether the block matches its hash.
    async fn send(upstream: &AnswerCheck, block: &Value) -> bool {
        let (returned, mismatch) = upstream.examine(Requested::Block(Tag), block.clone()).await;
        assert!(returned == *block, "the answer has changed");
        mismatch.is_ok()
    }

    fn failures(upstream: &AnswerCheck) -> u64 {
        let Consequences { avoid_until, failed_requests } = &upstream.consequences;
        let failures = failed_requests.load(Ordering::Relaxed);
        assert_eq!(avoid_until.load(Ordering::Relaxed) > 0, failures > 0);
        failures
    }

    #[tokio::test]
    async fn test_an_upstream_is_only_penalized_if_another_one_had_other_content() {
        let setup = Setup::new();
        let (a, b, late) = (setup.upstream("a"), setup.upstream("b"), setup.upstream("late"));

        for _ in 0..2 {
            assert!(!send(&a, &setup.wrong_block()).await);
        }
        // This says nothing about the transactions
        assert!(send(&b, &setup.data.with_hashes()).await);
        // It proves nothing about itself
        assert!(send(&a, &setup.data.block).await);
        assert_eq!(failures(&a), 0);

        assert!(!send(&a, &setup.wrong_block()).await);
        assert!(send(&b, &setup.data.block).await);
        assert_eq!((failures(&a), failures(&b)), (1, 0));
        assert!(send(&b, &setup.data.block).await);
        assert_eq!(failures(&a), 1);

        assert!(!send(&late, &setup.wrong_block()).await);
        assert_eq!(failures(&late), 1);
        assert!(setup.scoring.get_metrics("a").is_some());
        assert!(setup.scoring.get_metrics("b").is_none());
    }

    /// An answer without all fields does not show that another one is wrong.
    #[tokio::test]
    async fn test_incomplete_content_proves_nothing() {
        let setup = Setup::new();
        let (a, b) = (setup.upstream("a"), setup.upstream("b"));
        let mut other_position = setup.data.block.clone();
        other_position["transactions"][0]["transactionIndex"] = json!("0x5");
        assert!(!send(&a, &other_position).await);
        let mut incomplete = setup.data.block.clone();
        for transaction in incomplete["transactions"].as_array_mut().unwrap() {
            transaction.as_object_mut().unwrap().remove("transactionIndex");
        }
        assert!(send(&b, &incomplete).await);
        assert_eq!(failures(&a), 0);
        assert!(send(&b, &setup.data.block).await);
        assert_eq!(failures(&a), 1);
    }

    #[tokio::test]
    async fn test_what_another_answer_says() {
        let setup = Setup::new();
        let [_, other] = hoodi();
        let (a, b) = (setup.upstream("a"), setup.upstream("b"));
        let request =
            JsonRpcRequest::new("eth_getBlockByNumber", Some(json!(["latest", true])), json!(1));
        let response = |result| JsonRpcResponse::success(result, Arc::new(json!(1)));
        let mut other_withdrawals = setup.data.block.clone();
        other_withdrawals["withdrawals"].as_array_mut().unwrap().pop();
        let mut unchecked = setup.data.block.clone();
        unchecked["fieldOfANewFork"] = json!("0x1");

        for first in [setup.wrong_block(), other_withdrawals] {
            let Err(UpstreamError::HashMismatch(first)) = b.check(&request, response(first)).await
            else {
                panic!("the change was not found");
            };
            for (block, relation) in [
                (Value::Null, Relation::None),
                (setup.data.block.clone(), Relation::Replacement),
                (other.block.clone(), Relation::OtherBlock),
                (unchecked.clone(), Relation::Unmatched),
            ] {
                let answer = a.check(&request, response(block)).await.unwrap();
                assert_eq!(setup.checks.compare(&first, &request, &answer), relation);
            }
        }
    }

    /// An empty list can also come from an upstream that lags behind.
    #[tokio::test]
    async fn test_an_empty_list_replaces_receipts_only_if_the_block_is_empty() {
        let setup = Setup::new();
        let empty_root = alloy_consensus::EMPTY_ROOT_HASH.to_string();
        let upstream = setup.upstream("a");
        for is_empty in [true, false] {
            let mut data = setup.data.clone();
            if is_empty {
                data.block["transactions"] = json!([]);
                data.block["transactionsRoot"] = json!(empty_root);
                data.block["receiptsRoot"] = json!(empty_root);
            }
            let hash = B256::from(crate::verification::block_hash(&data.block).unwrap());
            data.block["hash"] = json!(hash.to_string());
            assert!(send(&upstream, &data.block).await || !is_empty);
            let mut receipts = data.receipts.clone();
            receipts[0]["blockHash"] = json!(hash.to_string());
            receipts[0]["status"] = json!("0x0");

            let request =
                JsonRpcRequest::new("eth_getBlockReceipts", Some(json!(["latest"])), json!(1));
            let response = |result| JsonRpcResponse::success(result, Arc::new(json!(1)));
            let first = upstream.check(&request, response(receipts)).await;
            let Err(UpstreamError::HashMismatch(first)) = first else {
                panic!("the change was not found");
            };
            let answer = upstream.check(&request, response(json!([]))).await.unwrap();
            let relation = setup.checks.compare(&first, &request, &answer);
            assert_eq!(relation == Relation::Replacement, is_empty);
        }
    }

    #[tokio::test]
    async fn test_checks_are_counted() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let setup = Setup::new();
        let node = setup.upstream("node");
        send(&node, &setup.data.with_hashes()).await;
        send(&node, &setup.wrong_block()).await;
        send(&node, &json!({"hash": setup.data.block["hash"], "other": 1})).await;
        send(&node, &Value::Null).await;
        send(&setup.upstream("other"), &setup.data.block).await;

        let output = recorder.handle().render();
        for (upstream, check, outcome, count) in [
            ("node", "header", "verified", 2),
            ("node", "header", "unchecked", 1),
            ("node", "withdrawals", "verified", 2),
            ("node", "transactions", "mismatch", 1),
            ("node", "transactions", "unchecked", 1),
            ("node", "transactions", "wrong", 1),
            ("other", "transactions", "verified", 1),
            ("other", "fields", "verified", 1),
        ] {
            let line = format!(
                "rpc_answer_checks_total{{upstream=\"{upstream}\",check=\"{check}\",\
                 outcome=\"{outcome}\"}} {count}\n"
            );
            assert!(output.contains(&line), "{line} is missing in:\n{output}");
        }
    }
}
