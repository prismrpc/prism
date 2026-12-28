//! Checks blocks, transactions and receipts against their hashes.
//!
//! The hash of a block covers its header, and the header covers its transactions and receipts. So
//! an answer that was changed or mixed up does not match its own hash. This says nothing about
//! whether the block with this hash is part of the chain, and no hash is available for the results
//! of calls, for balances or for the logs of a filter.
//!
//! With the [light client](crate::light_client), the hashes of the blocks are proven as well. Then
//! an answer about another block than the proven one is a difference like the others.
//!
//! # A difference is no judgement
//!
//! Not every chain calculates hashes like Ethereum, and a hard fork can change it. So a difference
//! only means that other providers are asked. If the answer of one matches, it is used. If no
//! answer matches, one that does not is used as if there was no check, but it is not cached. The
//! exception is content that is certainly wrong: another provider had content in the same form that
//! matches the same hash. This is an error if there is nothing better, and the provider that sent
//! it is asked last for a while. It is never taken out of service.
//!
//! On a chain with other rules, this would cost further calls for every request. So a rule is
//! suspended if two providers agree on content that does not fit, for several blocks, or if nothing
//! has matched for a while. One answer that fits ends this. With
//! [`strict`](VerificationConfig::strict), nothing is suspended.
//!
//! # What a lying provider can reach
//!
//! It cannot change content without a difference, but it can invent a whole block with a hash that
//! fits, or add a field that Prism does not know, so that nothing is checked. Both work without
//! this module as well. With it, the liar can also
//!
//! - prevent that a rule is suspended, or lift it, by sending invented blocks that fit. This costs
//!   up to two further calls for each request on a chain that has other rules, and answers that do
//!   not match are not cached
//! - be asked on such a chain although another provider has answered already. Its answer is not
//!   used if two other providers have the same content, and it is not cached
//!
//! It cannot take another provider out of service, because nothing here does. It cannot make
//! another provider look wrong either: that needs content that matches the same hash. The exception
//! is a chain that has normal transactions whose sender did not sign them. There, an answer with
//! the signer instead of the sender matches.

mod content;
mod doubts;
mod fields;
mod header;
pub(crate) mod logs;
pub(crate) mod proven;
mod receipt;
mod rules;
pub(crate) mod state;
#[cfg(test)]
pub(crate) mod test_data;
#[cfg(test)]
mod tests;
mod transaction;

use crate::{types::JsonRpcRequest, utils::BlockParameter};
use alloy_primitives::B256;
use content::{Comparison, Comparisons, KnownBlock, KnownBlocks, KnownTransactions};
use doubts::{Difference, Doubts};
use logs::LogQuery;
use lru::LruCache;
use parking_lot::Mutex;
use proven::{Proven, ProvenBlocks};
use rules::{Form, Rule, Weight};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use smallvec::{smallvec, SmallVec};
use std::{
    collections::HashSet,
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

/// How many blocks are remembered to check their receipts later. One takes about 400 bytes.
const KNOWN_BLOCKS: NonZeroUsize = NonZeroUsize::new(10_000).unwrap();

/// How many transactions are remembered to check their receipts and to reuse their senders. One
/// takes about 130 bytes.
const KNOWN_TRANSACTIONS: usize = 40_000;

/// For how many hashes it is remembered who had content that matches.
const MATCHES: NonZeroUsize = NonZeroUsize::new(10_000).unwrap();

/// From this size on, a check runs on another thread. See [`Verifier::takes_long`].
const LONG_CHECK: usize = 32 * 1024;

/// Settings for the check of answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct VerificationConfig {
    /// Whether blocks, transactions and the receipts of a block are checked against their hashes.
    /// If one does not match, up to two other providers are asked. Defaults to `true`.
    pub enabled: bool,

    /// Whether the client gets an error if no provider has an answer that matches, also on chains
    /// that calculate their hashes in another way. Otherwise it gets one that does not match,
    /// which is not cached, unless it is certainly wrong. Defaults to `false`.
    pub strict: bool,

    /// Whether balances, nonces, code and storage are requested with a proof, which is checked
    /// against a block that the light client has proven. `latest` is the newest proven block then.
    /// Defaults to `false`.
    pub state_proofs: bool,

    /// Whether single receipts are compared with all receipts of their block, which are requested
    /// in addition. Defaults to `false`.
    pub receipts: bool,

    /// Whether the logs for `eth_getLogs` are taken from the receipts of the blocks, which are
    /// requested instead of the logs. Defaults to `false`.
    pub logs: bool,

    /// For more blocks than this in one request, the logs are not checked. Defaults to 100.
    pub max_log_blocks: u64,
}

impl Default for VerificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            strict: false,
            state_proofs: false,
            receipts: false,
            logs: false,
            max_log_blocks: 100,
        }
    }
}

/// A part of an answer that is compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Check {
    /// The block without its transactions
    Header,
    /// All transactions of a block
    Transactions,
    /// The withdrawals of a block
    Withdrawals,
    /// A single transaction
    Transaction,
    /// All receipts of a block with their logs
    Receipts,
    /// Hash, sender and recipient in the receipts of a block, which their root does not contain
    ReceiptTransactions,
    /// Fields that no hash covers, but that can be calculated
    Fields,
    /// Whether the block is the one that the light client has proven for its number
    Chain,
    /// The state of an account, which was compared with a proven block
    State,
}

impl Check {
    /// Returns the name for logs and metrics.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Header => "header",
            Self::Transactions => "transactions",
            Self::Withdrawals => "withdrawals",
            Self::Transaction => "transaction",
            Self::Receipts => "receipts",
            Self::ReceiptTransactions => "receipt_transactions",
            Self::Fields => "fields",
            Self::Chain => "chain",
            Self::State => "state",
        }
    }
}

/// Whether receipts are all the receipts of a block, and everything in them is right that can be
/// calculated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReceiptsMatch {
    Yes,
    No,
    /// The block is not known, or something in the receipts. Or a field is missing or wrong that
    /// no hash covers
    Unknown,
}

/// Returns `true` if one of these receipts of a transaction has wrong content.
pub(crate) fn is_other_receipt(first: &Value, second: &Value) -> bool {
    content::is_other_receipt(first, second)
}

/// What was found out about each part of an answer.
pub(crate) type Parts = SmallVec<[(Check, PartOutcome); 4]>;

/// The result of a check, and what belongs into the metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// What was found out about the answer.
    pub outcome: Outcome,
    /// What was found out about each part.
    pub parts: SmallVec<[(Check, PartOutcome); 4]>,
}

/// What was found out about a part of an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartOutcome {
    /// Everything that belongs to the part was compared and matches.
    Verified,
    /// The content does not match the hash.
    Mismatch,
    /// There is a difference that does not matter for the hash.
    Differs,
    /// Nothing is known about the part, or not all of it was compared.
    Unchecked,
    /// There is a difference, but the calculation does not fit this chain.
    Suspended,
}

impl PartOutcome {
    /// Returns the name for metrics.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Mismatch => "mismatch",
            Self::Differs => "differs",
            Self::Unchecked => "unchecked",
            Self::Suspended => "suspended",
        }
    }
}

/// What a check has found out about an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The content fits the hash.
    Verified(Verified),
    /// The content does not fit the hash.
    Mismatch(Mismatch),
    /// Nothing is known. The answer has to be treated as if there was no check.
    Unchecked(Reason),
}

/// An answer whose content fits its hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// The part that was compared.
    pub content: Content,
    /// Fields in this part that were not compared, because the answer does not have them or
    /// because no hash covers them.
    pub not_compared: Vec<&'static str>,
    /// Hash of the block or transaction that the answer is about.
    pub(crate) hash: B256,
}

/// The part of an answer that was compared with its hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    /// Only the header of the block
    Header,
    /// The header and all transactions. If the withdrawals were not compared or differ, they are
    /// in [`Verified::not_compared`]
    Block,
    /// The transaction, and its position if the transactions of its block are known
    Transaction,
    /// The receipts of a block with all logs, except for hash, sender and recipient of the
    /// transactions
    ReceiptsRoot,
    /// The receipts of a block with all logs, also compared with the transactions
    Receipts,
}

/// Why an answer could not be checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// The block does not exist yet, so it has no hash.
    Pending,
    /// There is a field that Prism does not know. It can be a part of what is hashed.
    UnknownField,
    /// There is a type of transactions that Prism does not know, or a transaction without a valid
    /// signature that was created by the chain itself.
    UnknownType,
    /// A field is missing or has another format.
    Unreadable,
    /// The header that the receipts belong to is not known, or did not match its hash.
    UnknownBlock,
    /// The block has only the hashes of its transactions.
    OnlyHashes,
    /// There is a difference, but the calculation does not fit this chain.
    Suspended,
}

/// A difference between content and hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    /// The part of the answer that differs.
    pub check: Check,
    /// What was compared.
    pub what: &'static str,
    /// The number of the block, if it is known.
    pub block: Option<u64>,
    /// Whether another provider had content in the same form that matches the same hash, so that
    /// this answer is certainly wrong.
    pub is_wrong: bool,
    /// Whether this is another block or transaction than the requested one.
    pub is_other_block: bool,
    pub(crate) form: Form,
    /// Hash of the block or transaction that the answer is about.
    pub(crate) subject: B256,
    /// The value that was expected.
    pub(crate) expected: B256,
    /// The value that was found.
    pub(crate) found: B256,
}

/// How a request names a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedBlock {
    /// By its hash
    Hash(B256),
    /// By its number
    Number(u64),
    /// By a tag like `latest`, so nothing is known about it
    Tag,
}

/// What a request asks for, if the answer can be checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requested {
    /// A block
    Block(RequestedBlock),
    /// The transaction with this hash
    Transaction(B256),
    /// The receipts of a block
    Receipts(RequestedBlock),
}

impl Requested {
    /// Returns `None` if the answer to this request cannot be checked.
    #[must_use]
    pub fn by(request: &JsonRpcRequest) -> Option<Self> {
        let param = request.params.as_ref()?.get(0)?;
        let value = param.get("blockHash").or_else(|| param.get("blockNumber")).unwrap_or(param);
        let hash = fields::read(value).ok();
        let number_or_tag = || match value.as_str()? {
            // The pending block has no hash yet
            "pending" => None,
            text => Some(
                BlockParameter::parse_number(text)
                    .map_or(RequestedBlock::Tag, RequestedBlock::Number),
            ),
        };
        match request.method.as_str() {
            // A number with many zeros in front of it can look like a hash
            "eth_getBlockByNumber" => number_or_tag().map(Self::Block),
            "eth_getBlockByHash" => hash.map(|hash| Self::Block(RequestedBlock::Hash(hash))),
            "eth_getTransactionByHash" => hash.map(Self::Transaction),
            "eth_getBlockReceipts" => {
                hash.map(RequestedBlock::Hash).or_else(number_or_tag).map(Self::Receipts)
            }
            _ => None,
        }
    }

    /// Returns the hash that this answer claims to be about.
    pub(crate) fn hash_in(self, result: &Value) -> Option<B256> {
        let hash = match self {
            Self::Block(_) | Self::Transaction(_) => result.get("hash"),
            Self::Receipts(_) => result.get(0).and_then(|receipt| receipt.get("blockHash")),
        };
        fields::read(hash?).ok()
    }

    /// Returns the number and the hash of the block that this answer is about. If the request
    /// contains a number, this one counts and not the one in the answer.
    pub(crate) fn block_in(self, result: &Value) -> Option<(u64, B256)> {
        let (names, object) = match self {
            Self::Block(_) => (["number", "hash"], result),
            Self::Transaction(_) => (["blockNumber", "blockHash"], result),
            Self::Receipts(_) => (["blockNumber", "blockHash"], result.get(0)?),
        };
        let number = match self {
            Self::Block(RequestedBlock::Number(number)) |
            Self::Receipts(RequestedBlock::Number(number)) => number,
            _ => fields::read(object.get(names[0])?).ok()?,
        };
        Some((number, fields::read(object.get(names[1])?).ok()?))
    }

    /// Returns `true` if exactly this block is wanted, also if it is not part of the chain.
    fn names_block_by_hash(self) -> bool {
        matches!(
            self,
            Self::Block(RequestedBlock::Hash(_)) | Self::Receipts(RequestedBlock::Hash(_))
        )
    }

    /// Returns the part that is checked first.
    fn first_check(self) -> Check {
        match self {
            Self::Block(_) => Check::Header,
            Self::Transaction(_) => Check::Transaction,
            Self::Receipts(_) => Check::Receipts,
        }
    }
}

/// The transactions of the blocks that were checked last. Limited by the number of transactions,
/// because a block can have any number of them.
struct TransactionMemory {
    blocks: LruCache<B256, KnownTransactions>,
    count: usize,
}

impl TransactionMemory {
    fn put(&mut self, hash: B256, transactions: KnownTransactions) {
        if transactions.len() > KNOWN_TRANSACTIONS {
            return;
        }
        // An empty block takes some memory as well
        let size = |transactions: &KnownTransactions| transactions.len() + 1;
        self.count += size(&transactions);
        if let Some(previous) = self.blocks.put(hash, transactions) {
            self.count -= size(&previous);
        }
        while self.count > KNOWN_TRANSACTIONS {
            let Some((_, oldest)) = self.blocks.pop_lru() else {
                break;
            };
            self.count -= size(&oldest);
        }
    }
}

/// Calculates the hash of a block from its header. Returns `None` if there is anything in the
/// header that Prism does not know.
///
/// Useful for tests and tools. [`Verifier`] says if the hash of an answer is right.
#[must_use]
pub fn block_hash(block: &Value) -> Option<[u8; 32]> {
    content::block_hash(block).map(Into::into)
}

/// Blocks that matched their hash.
struct Memory {
    blocks: Mutex<LruCache<B256, KnownBlock>>,
    transactions: Mutex<TransactionMemory>,
}

impl KnownBlocks for Memory {
    fn block(&self, hash: &B256) -> Option<KnownBlock> {
        self.blocks.lock().get(hash).copied()
    }

    fn transactions(&self, hash: &B256) -> Option<KnownTransactions> {
        self.transactions.lock().blocks.get(hash).cloned()
    }
}

/// The providers that had content that matches, for each part and hash, and its form.
type Matches = LruCache<(Check, B256), SmallVec<[(Arc<str>, Form); 2]>>;

/// How many of them are remembered. Two are enough to know if it was somebody else, for each of two
/// forms.
const MAX_MATCHES: usize = 4;

/// The chain ID of Ethereum, the only chain that the light client knows.
pub(crate) const MAINNET: u64 = 1;

/// The chains that store nothing else than the withdrawals in their root: Ethereum, Sepolia, Hoodi
/// and Gnosis.
const CHAINS_WITH_WITHDRAWALS: [u64; 4] = [MAINNET, 11_155_111, 560_048, 100];

/// Checks answers, and remembers what matched.
///
/// All providers of a chain have to share one, because they are compared with each other.
pub struct Verifier {
    is_enabled: AtomicBool,
    is_strict: AtomicBool,
    has_state_proofs: AtomicBool,
    has_checked_receipts: AtomicBool,
    has_checked_logs: AtomicBool,
    max_log_blocks: AtomicU64,
    doubts: Doubts,
    memory: Memory,
    /// Who had content that matches
    matches: Mutex<Matches>,
    /// What the light client has proven. Empty without it
    proven: ProvenBlocks,
    /// What was logged already
    reported: Mutex<HashSet<(u64, Check, Reason)>>,
}

impl Default for Verifier {
    fn default() -> Self {
        Self::new(&VerificationConfig::default())
    }
}

impl Verifier {
    /// Creates a verifier for the providers of one chain.
    #[must_use]
    pub fn new(config: &VerificationConfig) -> Self {
        let transactions = TransactionMemory { blocks: LruCache::unbounded(), count: 0 };
        Self {
            is_enabled: AtomicBool::new(config.enabled),
            is_strict: AtomicBool::new(config.strict),
            has_state_proofs: AtomicBool::new(config.state_proofs),
            has_checked_receipts: AtomicBool::new(config.receipts),
            has_checked_logs: AtomicBool::new(config.logs),
            max_log_blocks: AtomicU64::new(config.max_log_blocks),
            doubts: Doubts::default(),
            memory: Memory {
                blocks: Mutex::new(LruCache::new(KNOWN_BLOCKS)),
                transactions: Mutex::new(transactions),
            },
            matches: Mutex::new(LruCache::new(MATCHES)),
            proven: ProvenBlocks::default(),
            reported: Mutex::default(),
        }
    }

    /// Changes the configuration at runtime. What was remembered stays.
    pub fn update_config(&self, config: &VerificationConfig) {
        self.is_enabled.store(config.enabled, Ordering::Relaxed);
        self.is_strict.store(config.strict, Ordering::Relaxed);
        self.has_state_proofs.store(config.state_proofs, Ordering::Relaxed);
        self.has_checked_receipts.store(config.receipts, Ordering::Relaxed);
        self.has_checked_logs.store(config.logs, Ordering::Relaxed);
        self.max_log_blocks.store(config.max_log_blocks, Ordering::Relaxed);
    }

    /// Returns the current configuration.
    #[must_use]
    pub fn config(&self) -> VerificationConfig {
        VerificationConfig {
            enabled: self.is_enabled(),
            strict: self.is_strict(),
            state_proofs: self.has_state_proofs.load(Ordering::Relaxed),
            receipts: self.has_checked_receipts.load(Ordering::Relaxed),
            logs: self.has_checked_logs.load(Ordering::Relaxed),
            max_log_blocks: self.max_log_blocks.load(Ordering::Relaxed),
        }
    }

    /// Returns whether answers should be checked.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.is_enabled.load(Ordering::Relaxed)
    }

    /// Returns whether an answer that does not match is an error if no provider has another one.
    #[must_use]
    pub fn is_strict(&self) -> bool {
        self.is_strict.load(Ordering::Relaxed)
    }

    /// Returns whether the state of accounts should be requested with a proof.
    #[must_use]
    pub fn has_state_proofs(&self) -> bool {
        self.is_enabled() && self.has_state_proofs.load(Ordering::Relaxed)
    }

    /// Returns whether single receipts should be compared with their block.
    #[must_use]
    pub fn has_checked_receipts(&self) -> bool {
        self.is_enabled() && self.has_checked_receipts.load(Ordering::Relaxed)
    }

    /// Returns for how many blocks in one request the logs should be checked, if they should.
    #[must_use]
    pub fn max_checked_log_blocks(&self) -> Option<u64> {
        (self.is_enabled() && self.has_checked_logs.load(Ordering::Relaxed))
            .then(|| self.max_log_blocks.load(Ordering::Relaxed))
    }

    /// Returns `true` if only receipts and logs that were compared with their block may be cached.
    /// So everything in the cache is checked, and does not have to be checked again.
    pub(crate) fn caches_only_checked_receipts(&self) -> bool {
        self.has_checked_receipts() || self.max_checked_log_blocks().is_some()
    }

    /// Returns the number of a block whose header matches its hash, if it is remembered, and if
    /// wanted also its transactions.
    pub(crate) fn number_of(&self, hash: B256, with_transactions: bool) -> Option<u64> {
        let block = self.memory.block(&hash)?;
        (!with_transactions || self.memory.transactions(&hash).is_some()).then_some(block.number)
    }

    /// Returns the hash of the block before this one, if this one is remembered.
    pub(crate) fn parent_of(&self, hash: B256) -> Option<B256> {
        self.memory.block(&hash).map(|block| block.parent)
    }

    /// Returns `false` if this block certainly has no log that belongs to the filter.
    pub(crate) fn may_have_logs(&self, hash: B256, query: &LogQuery) -> bool {
        self.memory.block(&hash).is_none_or(|block| block.may_have_logs(query))
    }

    /// Compares receipts with the block that has this hash. Nothing is remembered or suspended.
    pub(crate) fn compare_receipts(&self, hash: B256, receipts: &[Value]) -> ReceiptsMatch {
        let requested = RequestedBlock::Hash(hash);
        let Ok(comparisons) = content::compare_receipts(receipts, requested, &self.memory) else {
            return ReceiptsMatch::Unknown;
        };
        // The position of a log is not hashed, but clients use it to identify the log
        let matters = |rule: Rule| rule.weight() == Weight::Hash || rule == Rule::LogIndex;
        let mut differences = comparisons.list.iter().filter(|other| other.difference.is_some());
        let has_any = differences.clone().next().is_some();
        if differences.any(|other| matters(other.rule)) {
            ReceiptsMatch::No
        } else if comparisons.has_transactions && comparisons.missing.is_empty() && !has_any {
            ReceiptsMatch::Yes
        } else {
            ReceiptsMatch::Unknown
        }
    }

    /// Returns the blocks that are proven to be part of the chain.
    pub(crate) fn proven_blocks(&self) -> &ProvenBlocks {
        &self.proven
    }

    /// Forgets what was specific for a provider that was removed or replaced. Under another name,
    /// the same server must not count as another provider.
    pub(crate) fn forget_upstream(&self, name: &str) {
        for (_, providers) in self.matches.lock().iter_mut() {
            providers.retain(|(other, _)| **other != *name);
        }
        self.doubts.forget_upstream(name);
    }

    /// Returns `true` if the check should not run on a thread that serves requests: for blocks with
    /// transactions, whose signatures take the most time, and for all large answers.
    #[must_use]
    pub fn takes_long(result: &Value) -> bool {
        /// Returns what is left of the limit.
        fn subtract(value: &Value, limit: usize) -> Option<usize> {
            match value {
                Value::String(text) => limit.checked_sub(text.len()),
                Value::Array(list) => {
                    list.iter().try_fold(limit, |limit, item| subtract(item, limit))
                }
                Value::Object(fields) => {
                    fields.values().try_fold(limit, |limit, field| subtract(field, limit))
                }
                _ => limit.checked_sub(1),
            }
        }
        let first = result.get("transactions").and_then(|transactions| transactions.get(0));
        first.is_some_and(Value::is_object) || subtract(result, LONG_CHECK).is_none()
    }

    /// Checks the result that a provider returned.
    ///
    /// This takes several milliseconds for a block with full transactions, see
    /// [`Self::takes_long`].
    #[must_use]
    pub fn check(
        &self,
        chain_id: u64,
        upstream: &Arc<str>,
        requested: Requested,
        result: &Value,
    ) -> Report {
        let compared = match requested {
            Requested::Block(block) => {
                let is_strict = CHAINS_WITH_WITHDRAWALS.contains(&chain_id);
                content::compare_block(result, is_strict, block, &self.memory)
            }
            Requested::Transaction(hash) => {
                content::compare_transaction(result, hash, &self.memory)
            }
            Requested::Receipts(block) => match result.as_array() {
                Some(receipts) => content::compare_receipts(receipts, block, &self.memory),
                None => Err(Reason::Unreadable),
            },
        };
        let mut report = match compared {
            Ok(comparisons) => self.decide(chain_id, upstream, requested, comparisons),
            Err(reason) => {
                let check = requested.first_check();
                self.report(chain_id, upstream, check, reason);
                Report {
                    outcome: Outcome::Unchecked(reason),
                    parts: smallvec![(check, PartOutcome::Unchecked)],
                }
            }
        };
        if chain_id == MAINNET {
            self.compare_with_chain(requested, result, &mut report);
        }
        report
    }

    /// Compares the hash of the block with the one that the light client has proven for its number.
    ///
    /// This also works if nothing else of the answer can be checked. But then it only shows that
    /// the answer is wrong, and never that it is right.
    fn compare_with_chain(&self, requested: Requested, result: &Value, report: &mut Report) {
        let Some((number, found)) = requested.block_in(result) else {
            return;
        };
        let Some(Proven { hash: expected, is_final }) = self.proven.get(number) else {
            return;
        };
        let is_checked = matches!(report.outcome, Outcome::Verified(_));
        let outcome = if found == expected && is_checked {
            PartOutcome::Verified
        } else if found == expected || requested.names_block_by_hash() {
            // Whoever knows the hash of a replaced block may still ask for it
            PartOutcome::Unchecked
        } else {
            PartOutcome::Mismatch
        };
        report.parts.push((Check::Chain, outcome));
        // Another difference says more, but only this one shows that a block is certainly wrong
        let has_other =
            matches!(&report.outcome, Outcome::Mismatch(other) if other.is_wrong || !is_final);
        if outcome == PartOutcome::Mismatch && !has_other {
            report.outcome = Outcome::Mismatch(Mismatch {
                check: Check::Chain,
                what: "block of the proven chain",
                block: Some(number),
                is_wrong: is_final,
                is_other_block: false,
                form: Form::default(),
                subject: expected,
                expected,
                found,
            });
        }
    }

    /// Finds out what the differences mean, and remembers what matches.
    fn decide(
        &self,
        chain_id: u64,
        upstream: &Arc<str>,
        requested: Requested,
        comparisons: Comparisons,
    ) -> Report {
        let Comparisons { subject, number, list, .. } = &comparisons;
        let mut mismatch = None;
        let mut parts = Parts::new();
        let mut set = |check: Check, outcome: PartOutcome| {
            match parts.iter_mut().find(|(other, _)| *other == check) {
                // The first problem counts
                Some((_, previous)) if *previous == PartOutcome::Verified => *previous = outcome,
                Some(_) => {}
                None => parts.push((check, outcome)),
            }
        };
        for Comparison { check, rule, difference, is_trivial } in list {
            let (check, rule) = (*check, *rule);
            let Some((expected, found)) = *difference else {
                if !is_trivial {
                    self.doubts.clear(chain_id, check, rule);
                }
                set(check, PartOutcome::Verified);
                continue;
            };
            if rule.weight() != Weight::Hash {
                tracing::debug!(
                    %upstream,
                    block = number,
                    what = rule.describe(),
                    "answer differs from what was calculated"
                );
                set(check, PartOutcome::Differs);
                continue;
            }
            let is_other_block = matches!(rule, Rule::RequestedHash | Rule::RequestedNumber);
            // Another block can be right, so its hash says nothing about this answer
            let subject = if rule == Rule::RequestedNumber {
                expected
            } else {
                *subject
            };
            let mut new = Mismatch {
                check,
                what: rule.describe(),
                block: *number,
                is_wrong: false,
                is_other_block,
                form: rule.form(),
                subject,
                expected,
                found,
            };
            new.is_wrong = self.is_wrong(&new, upstream);
            if !new.is_wrong && self.is_suspended(chain_id, check, rule) {
                set(check, PartOutcome::Suspended);
                continue;
            }
            set(check, PartOutcome::Mismatch);
            if !new.is_wrong {
                let difference = Difference { check, subject, expected, found };
                self.doubt(chain_id, rule, difference, upstream);
            }
            mismatch.get_or_insert(new);
        }

        let is_missing = |check| comparisons.missing.iter().any(|(other, _)| *other == check);
        for (check, outcome) in &mut parts {
            // The part is not complete
            if *outcome == PartOutcome::Verified && is_missing(*check) {
                *outcome = PartOutcome::Unchecked;
            }
        }
        for (check, _) in comparisons.missing.iter().filter(|(check, _)| *check != Check::Fields) {
            if !parts.iter().any(|(other, _)| other == check) {
                parts.push((*check, PartOutcome::Unchecked));
            }
        }
        self.remember_block(&comparisons, &parts);
        let outcome = match mismatch {
            Some(mismatch) => Outcome::Mismatch(mismatch),
            None => self.accept(chain_id, upstream, requested, comparisons, &mut parts),
        };
        Report { outcome, parts }
    }

    /// Remembers an answer without a mismatch, and returns which part of it was compared.
    fn accept(
        &self,
        chain_id: u64,
        upstream: &Arc<str>,
        requested: Requested,
        comparisons: Comparisons,
        parts: &mut Parts,
    ) -> Outcome {
        let is_suspended = |parts: &[(Check, PartOutcome)], check: Check| {
            parts.contains(&(check, PartOutcome::Suspended))
        };
        if is_suspended(parts, requested.first_check()) {
            return Outcome::Unchecked(Reason::Suspended);
        }
        let hash = comparisons.subject;
        let mut skipped = comparisons.skipped;
        let content = match requested {
            Requested::Block(_) => {
                if is_suspended(parts, Check::Transactions) {
                    skipped = Some(Reason::Suspended);
                } else if let Some(reason) = skipped {
                    self.report(chain_id, upstream, Check::Transactions, reason);
                    parts.retain(|(check, _)| *check != Check::Transactions);
                    parts.push((Check::Transactions, PartOutcome::Unchecked));
                }
                if skipped.is_none() {
                    Content::Block
                } else {
                    Content::Header
                }
            }
            Requested::Transaction(_) => Content::Transaction,
            Requested::Receipts(_) => {
                let with_transactions = Check::ReceiptTransactions;
                if !comparisons.has_transactions {
                    parts.push((with_transactions, PartOutcome::Unchecked));
                    Content::ReceiptsRoot
                } else if is_suspended(parts, with_transactions) {
                    Content::ReceiptsRoot
                } else {
                    Content::Receipts
                }
            }
        };
        for (check, outcome) in parts.iter() {
            if *outcome == PartOutcome::Verified {
                let rules = comparisons.list.iter().filter(|other| other.check == *check);
                let form =
                    rules.map(|other| other.rule.form()).find(|form| *form != Form::default());
                self.remember_match(*check, hash, upstream, form.unwrap_or_default());
                self.doubts.forget(chain_id, *check, hash);
            }
        }

        let mut not_compared = comparisons.not_hashed;
        not_compared.extend(comparisons.missing.iter().map(|(_, name)| *name));
        let is_withdrawals = |(check, outcome): &(Check, PartOutcome)| {
            *check == Check::Withdrawals && *outcome != PartOutcome::Verified
        };
        if parts.iter().any(is_withdrawals) {
            not_compared.push("withdrawals");
        }
        not_compared.sort_unstable();
        not_compared.dedup();
        Outcome::Verified(Verified { content, not_compared, hash })
    }

    /// Remembers the header of a block and its transactions, if they match their hashes. This is
    /// also the case if another part of the block does not match.
    fn remember_block(&self, comparisons: &Comparisons, parts: &[(Check, PartOutcome)]) {
        let Some((block, transactions)) = &comparisons.block else {
            return;
        };
        let hash = comparisons.subject;
        // The same hash always has the same header
        self.memory.blocks.lock().get_or_insert(hash, || *block);
        let has_problem = parts.iter().any(|(check, outcome)| {
            *check == Check::Transactions &&
                matches!(outcome, PartOutcome::Mismatch | PartOutcome::Suspended)
        });
        if let Some(transactions) = transactions.as_ref().filter(|_| !has_problem) {
            self.memory.transactions.lock().put(hash, Arc::clone(transactions));
        }
    }

    fn is_suspended(&self, chain_id: u64, check: Check, rule: Rule) -> bool {
        !self.is_strict() && self.doubts.is_suspended(chain_id, check, rule)
    }

    /// Remembers a difference that nobody has shown to be wrong.
    fn doubt(&self, chain_id: u64, rule: Rule, difference: Difference, upstream: &Arc<str>) {
        if self.doubts.add(chain_id, rule, difference, upstream) && !self.is_strict() {
            tracing::warn!(
                chain_id,
                what = rule.describe(),
                "this chain seems to calculate hashes in another way, answers are used without this \
                 check until one matches"
            );
        }
    }

    fn remember_match(&self, check: Check, hash: B256, upstream: &Arc<str>, form: Form) {
        let mut matches = self.matches.lock();
        let providers = matches.get_or_insert_mut((check, hash), SmallVec::new);
        let new = (Arc::clone(upstream), form);
        if providers.len() < MAX_MATCHES && !providers.contains(&new) {
            providers.push(new);
        }
    }

    /// Returns `true` if this block is known and has no receipts.
    pub(crate) fn has_no_receipts(&self, hash: B256) -> bool {
        self.memory.block(&hash).is_some_and(|block| block.has_no_receipts())
    }

    /// Returns whether the content is certainly wrong: another provider had content in the same
    /// form that matches the same hash.
    ///
    /// A block that is not the proven one is certainly wrong if its height is finalized. Before,
    /// it can also come from a provider that has not noticed a reorg yet.
    pub(crate) fn is_wrong(&self, mismatch: &Mismatch, upstream: &Arc<str>) -> bool {
        if mismatch.check == Check::Chain {
            let proven = mismatch.block.and_then(|number| self.proven.get(number));
            return proven.is_some_and(|proven| proven.is_final && proven.hash != mismatch.found);
        }
        let mut matches = self.matches.lock();
        let providers = matches.get(&(mismatch.check, mismatch.subject));
        providers.is_some_and(|all| {
            all.iter().any(|(other, form)| other != upstream && form.is_same(mismatch.form))
        })
    }

    /// Logs once why something was not checked.
    fn report(&self, chain_id: u64, upstream: &Arc<str>, check: Check, reason: Reason) {
        // These are normal
        if matches!(reason, Reason::Pending | Reason::OnlyHashes | Reason::UnknownBlock) ||
            !self.reported.lock().insert((chain_id, check, reason))
        {
            return;
        }
        tracing::info!(
            chain_id,
            %upstream,
            check = check.as_str(),
            ?reason,
            "an answer cannot be checked against its hash, this is only logged once"
        );
    }
}
