//! Compares blocks, transactions and receipts with their hashes.
//!
//! These functions only collect what fits and what does not. [`super::Verifier`] decides what a
//! difference means.

use super::{
    fields::{self, Fields, FromHex},
    header::ParsedHeader,
    logs::LogQuery,
    receipt::ParsedReceipt,
    rules::{Rule, Types},
    transaction::ParsedTransaction,
    Check, Reason, RequestedBlock,
};
use alloy_consensus::{
    proofs::calculate_withdrawals_root, Header, EMPTY_OMMER_ROOT_HASH, EMPTY_ROOT_HASH,
};
use alloy_eips::eip4895::Withdrawal;
use alloy_primitives::{Address, Bloom, B256, U256};
use alloy_trie::root::ordered_trie_root_encoded;
use rayon::prelude::*;
use serde_json::Value;
use std::sync::Arc;

/// From this number of transactions on, their senders are calculated in parallel.
const MIN_PARALLEL_SENDERS: usize = 16;

/// What Prism remembers about a block whose header fits its hash.
#[derive(Debug, Clone, Copy)]
pub(super) struct KnownBlock {
    pub(super) number: u64,
    pub(super) parent: B256,
    timestamp: u64,
    base_fee: Option<u64>,
    receipts_root: B256,
    logs_bloom: Bloom,
}

impl KnownBlock {
    fn new(header: &Header) -> Self {
        Self {
            number: header.number,
            parent: header.parent_hash,
            timestamp: header.timestamp,
            base_fee: header.base_fee_per_gas,
            receipts_root: header.receipts_root,
            logs_bloom: header.logs_bloom,
        }
    }

    /// Returns `false` if the block certainly has no log that belongs to the filter.
    pub(super) fn may_have_logs(&self, query: &LogQuery) -> bool {
        query.may_be_in(&self.logs_bloom)
    }

    pub(super) fn has_no_receipts(&self) -> bool {
        self.receipts_root == EMPTY_ROOT_HASH
    }
}

/// Calculates the hash of a block, or returns `None` if its header cannot be read.
pub(super) fn block_hash(block: &Value) -> Option<B256> {
    Some(ParsedHeader::read(block).ok()?.header.hash_slow())
}

/// What Prism remembers about a transaction in a block that fits its hash.
#[derive(Debug, Clone)]
pub(super) struct KnownTransaction {
    hash: B256,
    sender: Address,
    to: Option<Address>,
    nonce: u64,
    gas_price: u128,
    blob_gas: Option<u64>,
}

#[cfg(test)]
impl KnownTransaction {
    pub(super) fn for_test(sender: Address) -> Self {
        let hash = sender.into_word();
        Self { hash, sender, to: None, nonce: 0, gas_price: 0, blob_gas: None }
    }
}

pub(super) type KnownTransactions = Arc<[KnownTransaction]>;

/// Knows the blocks that fitted their hash.
pub(super) trait KnownBlocks {
    fn block(&self, hash: &B256) -> Option<KnownBlock>;
    fn transactions(&self, hash: &B256) -> Option<KnownTransactions>;
}

/// The result of one comparison.
pub(super) struct Comparison {
    pub(super) check: Check,
    pub(super) rule: Rule,
    /// The value that was expected and the one that was found, if they are different.
    pub(super) difference: Option<(B256, B256)>,
    /// Whether there was nothing to compare, for example an empty list. If this matches, it does
    /// not show that the calculation fits the chain.
    pub(super) is_trivial: bool,
}

/// The result of all comparisons for an answer.
pub(super) struct Comparisons {
    /// Hash of the block or transaction that the answer is about.
    pub(super) subject: B256,
    pub(super) number: Option<u64>,
    pub(super) list: Vec<Comparison>,
    /// Fields that the answer lacks although they could have been compared.
    pub(super) missing: Vec<(Check, &'static str)>,
    /// Fields of the answer that were not compared, because no hash covers them.
    pub(super) not_hashed: Vec<&'static str>,
    /// Whether receipts were compared with their transactions.
    pub(super) has_transactions: bool,
    /// Why the transactions of a block were not compared.
    pub(super) skipped: Option<Reason>,
    /// The block, if this is one, and its transactions, if the answer has them.
    pub(super) block: Option<(KnownBlock, Option<KnownTransactions>)>,
}

/// A value that fits into 32 bytes.
trait Word {
    fn word(self) -> B256;
}

impl Word for B256 {
    fn word(self) -> B256 {
        self
    }
}

impl Word for Address {
    fn word(self) -> B256 {
        self.into_word()
    }
}

impl Word for u64 {
    fn word(self) -> B256 {
        U256::from(self).into()
    }
}

impl Word for u128 {
    fn word(self) -> B256 {
        U256::from(self).into()
    }
}

impl Word for bool {
    fn word(self) -> B256 {
        u64::from(self).word()
    }
}

impl<T: Word> Word for Option<T> {
    fn word(self) -> B256 {
        // No address and no number looks like this
        self.map_or(B256::repeat_byte(0xff), Word::word)
    }
}

impl Comparisons {
    fn new(subject: B256, number: Option<u64>) -> Self {
        Self {
            subject,
            number,
            list: Vec::new(),
            missing: Vec::new(),
            not_hashed: Vec::new(),
            has_transactions: false,
            skipped: None,
            block: None,
        }
    }

    /// Compares two values. Keeps only the first difference for each rule.
    fn compare(&mut self, check: Check, rule: Rule, expected: impl Word, found: impl Word) {
        self.add(check, rule, expected, found, false);
    }

    /// The same for the absence of something on both sides, or on one of them.
    fn compare_nothing(&mut self, check: Check, rule: Rule, expected: impl Word, found: impl Word) {
        self.add(check, rule, expected, found, true);
    }

    fn add(
        &mut self,
        check: Check,
        rule: Rule,
        expected: impl Word,
        found: impl Word,
        is_trivial: bool,
    ) {
        let (expected, found) = (expected.word(), found.word());
        let difference = (expected != found).then_some((expected, found));
        let same = self.list.iter_mut().find(|other| other.check == check && other.rule == rule);
        match same {
            Some(comparison) => {
                comparison.difference = comparison.difference.or(difference);
                comparison.is_trivial &= is_trivial;
            }
            None => self.list.push(Comparison { check, rule, difference, is_trivial }),
        }
    }

    /// Compares a field of the answer, or remembers that it is missing.
    fn compare_field<T: Word + FromHex>(
        &mut self,
        check: Check,
        rule: Rule,
        fields: Fields<'_>,
        name: &'static str,
        expected: T,
    ) -> Result<(), Reason> {
        match fields.optional::<T>(name)? {
            Some(found) => self.compare(check, rule, expected, found),
            None => self.add_missing(check, name),
        }
        Ok(())
    }

    fn add_missing(&mut self, check: Check, name: &'static str) {
        if !self.missing.contains(&(check, name)) {
            self.missing.push((check, name));
        }
    }

    /// Compares the hash and the number of the block that was requested.
    fn compare_requested(
        &mut self,
        check: Check,
        requested: RequestedBlock,
        hash: B256,
        number: u64,
    ) {
        match requested {
            RequestedBlock::Hash(requested) => {
                self.compare(check, Rule::RequestedHash, requested, hash);
            }
            RequestedBlock::Number(requested) => {
                self.compare(check, Rule::RequestedNumber, requested, number);
            }
            RequestedBlock::Tag => {}
        }
    }

    fn is_equal(&self) -> bool {
        self.list.iter().all(|comparison| comparison.difference.is_none())
    }
}

/// Compares a block with its hash, and with the requested one.
///
/// `is_strict_about_withdrawals` says that the chain never stores anything else in their root.
pub(super) fn compare_block(
    block: &Value,
    is_strict_about_withdrawals: bool,
    requested: RequestedBlock,
    known: &impl KnownBlocks,
) -> Result<Comparisons, Reason> {
    let check = Check::Header;
    let parsed = ParsedHeader::read(block)?;
    let header = &parsed.header;
    let subject = match requested {
        RequestedBlock::Hash(requested) => requested,
        _ => parsed.hash,
    };
    let mut comparisons = Comparisons::new(subject, Some(header.number));
    comparisons.not_hashed = parsed.not_hashed().collect();
    comparisons.compare_requested(check, requested, parsed.hash, header.number);
    let rule = Rule::HeaderHash(parsed.optional);
    comparisons.compare(check, rule, parsed.hash, header.hash_slow());
    if !comparisons.is_equal() {
        // Everything else depends on the header
        return Ok(comparisons);
    }

    compare_uncles(&parsed, &mut comparisons);
    if compare_withdrawals(&parsed, is_strict_about_withdrawals, &mut comparisons).is_err() {
        comparisons.add_missing(Check::Withdrawals, "withdrawals");
    }
    let transactions = compare_transactions(&parsed, known, &mut comparisons);
    let transactions = transactions.unwrap_or_else(|reason| {
        comparisons.skipped = Some(reason);
        None
    });
    comparisons.block = Some((KnownBlock::new(header), transactions));
    Ok(comparisons)
}

/// Only compares if there are uncles. The block has their hashes, not what the hash in the header
/// is made of.
fn compare_uncles(parsed: &ParsedHeader<'_>, comparisons: &mut Comparisons) {
    let check = Check::Fields;
    let Ok(uncles) = parsed.block.list("uncles") else {
        comparisons.add_missing(check, "uncles");
        return;
    };
    let is_expected = parsed.header.ommers_hash != EMPTY_OMMER_ROOT_HASH;
    comparisons.compare(check, Rule::Uncles, is_expected, !uncles.is_empty());
    if !uncles.is_empty() {
        comparisons.not_hashed.push("uncles");
    }
}

/// The networks of the OP Stack have no withdrawals and use their root for something else. So an
/// empty list only has to match if `is_strict` is set.
fn compare_withdrawals(
    parsed: &ParsedHeader<'_>,
    is_strict: bool,
    comparisons: &mut Comparisons,
) -> Result<(), Reason> {
    let (check, block) = (Check::Withdrawals, parsed.block);
    let Some(expected) = parsed.header.withdrawals_root else {
        let has_none = block.get("withdrawals").is_none();
        return has_none.then_some(()).ok_or(Reason::UnknownField);
    };
    if block.get("withdrawals").is_none() {
        comparisons.add_missing(check, "withdrawals");
        return Ok(());
    }
    let withdrawals = block.list("withdrawals")?.iter().map(read_withdrawal);
    let withdrawals: Vec<_> = withdrawals.collect::<Result<_, _>>()?;
    let found = calculate_withdrawals_root(&withdrawals);
    if withdrawals.is_empty() {
        let rule = if is_strict {
            Rule::WithdrawalsRoot(parsed.optional)
        } else {
            Rule::NoWithdrawals
        };
        comparisons.compare_nothing(check, rule, expected, found);
    } else {
        comparisons.compare(check, Rule::WithdrawalsRoot(parsed.optional), expected, found);
    }
    Ok(())
}

fn read_withdrawal(withdrawal: &Value) -> Result<Withdrawal, Reason> {
    let is_known = |name: &str| matches!(name, "address" | "amount" | "index" | "validatorIndex");
    let fields = Fields::new(withdrawal, is_known)?;
    Ok(Withdrawal {
        index: fields.required("index")?,
        validator_index: fields.required("validatorIndex")?,
        address: fields.required("address")?,
        amount: fields.required("amount")?,
    })
}

/// Returns the transactions if the answer has them, or an error if they cannot be compared.
fn compare_transactions(
    parsed: &ParsedHeader<'_>,
    known: &impl KnownBlocks,
    comparisons: &mut Comparisons,
) -> Result<Option<KnownTransactions>, Reason> {
    let check = Check::Transactions;
    let root = parsed.header.transactions_root;
    let list = parsed.block.list("transactions")?;
    if list.is_empty() {
        comparisons.compare_nothing(
            check,
            Rule::TransactionsRoot(Types::default()),
            root,
            EMPTY_ROOT_HASH,
        );
        return Ok(Some(Arc::from([])));
    }
    let known = known.transactions(&parsed.hash);
    if list.iter().all(Value::is_string) {
        let known = known.ok_or(Reason::OnlyHashes)?;
        let hashes: Vec<B256> = parsed.block.values("transactions")?;
        let rule = Rule::TransactionHashes;
        comparisons.compare(check, rule, known.len() as u64, hashes.len() as u64);
        for (known, hash) in known.iter().zip(hashes) {
            comparisons.compare(check, rule, known.hash, hash);
        }
        return Ok(None);
    }

    let transactions = list.iter().map(ParsedTransaction::read);
    let transactions: Vec<_> = transactions.collect::<Result<_, _>>()?;
    let encoded: Vec<&[u8]> = transactions.iter().map(|tx| tx.encoded.as_slice()).collect();
    let types = transactions.iter().map(|transaction| transaction.kind.number).collect();
    let calculated = ordered_trie_root_encoded(&encoded);
    comparisons.compare(check, Rule::TransactionsRoot(types), root, calculated);

    let senders = senders(&transactions, known.as_deref().unwrap_or_default())?;
    let header = &parsed.header;
    for ((transaction, sender), index) in transactions.iter().zip(&senders).zip(0_u64..) {
        let fields = transaction.fields;
        let rule = Rule::TransactionHash(transaction.kind);
        comparisons.compare(check, rule, transaction.hash, transaction.calculated_hash);
        comparisons.compare(check, Rule::Sender(transaction.kind), *sender, transaction.from);
        let rule = Rule::Position;
        comparisons.compare_field(check, rule, fields, "blockHash", parsed.hash)?;
        comparisons.compare_field(check, rule, fields, "blockNumber", header.number)?;
        comparisons.compare_field(check, rule, fields, "transactionIndex", index)?;
        compare_unhashed_fields(transaction, &KnownBlock::new(header), comparisons)?;
    }
    let known = transactions.iter().zip(senders).map(|(transaction, sender)| KnownTransaction {
        hash: transaction.calculated_hash,
        sender,
        to: transaction.to,
        nonce: transaction.nonce,
        gas_price: transaction.price_in_block(header.base_fee_per_gas),
        blob_gas: transaction.blob_gas,
    });
    Ok(Some(known.collect()))
}

/// Returns who signed the transactions. This is the slowest part, so the senders of a block that
/// was calculated before are used again. Some chains accept transactions that nobody signed, so it
/// is no difference if a signature is not valid.
fn senders(
    transactions: &[ParsedTransaction<'_>],
    known: &[KnownTransaction],
) -> Result<Vec<Address>, Reason> {
    let sender = |(index, transaction): (usize, &ParsedTransaction<'_>)| {
        let known = known.get(index).filter(|known| known.hash == transaction.calculated_hash);
        let sender = known.map(|known| known.sender).or_else(|| transaction.recover_sender());
        sender.ok_or(Reason::UnknownType)
    };
    if transactions.len() < MIN_PARALLEL_SENDERS || !known.is_empty() {
        transactions.iter().enumerate().map(sender).collect()
    } else {
        transactions.par_iter().enumerate().map(sender).collect()
    }
}

/// Compares fields of a transaction that its hash does not contain.
fn compare_unhashed_fields(
    transaction: &ParsedTransaction<'_>,
    block: &KnownBlock,
    comparisons: &mut Comparisons,
) -> Result<(), Reason> {
    let (check, fields) = (Check::Fields, transaction.fields);
    comparisons.compare(check, Rule::SignatureFields, true, transaction.is_signature_consistent);
    let price = transaction.price_in_block(block.base_fee);
    comparisons.compare_field(check, Rule::GasPrice, fields, "gasPrice", price)?;
    if fields.get("blockTimestamp").is_some() {
        let rule = Rule::BlockTimestamp;
        comparisons.compare_field(check, rule, fields, "blockTimestamp", block.timestamp)?;
    }
    Ok(())
}

/// Compares a single transaction with the requested hash. Its position is only compared if the
/// block is known.
pub(super) fn compare_transaction(
    transaction: &Value,
    requested: B256,
    known: &impl KnownBlocks,
) -> Result<Comparisons, Reason> {
    let check = Check::Transaction;
    let transaction = ParsedTransaction::read(transaction)?;
    let fields = transaction.fields;
    let mut comparisons = Comparisons::new(requested, fields.optional("blockNumber")?);
    comparisons.compare(check, Rule::RequestedHash, requested, transaction.hash);
    let rule = Rule::TransactionHash(transaction.kind);
    comparisons.compare(check, rule, transaction.hash, transaction.calculated_hash);
    if !comparisons.is_equal() {
        return Ok(comparisons);
    }
    let sender = transaction.recover_sender().ok_or(Reason::UnknownType)?;
    comparisons.compare(check, Rule::Sender(transaction.kind), sender, transaction.from);
    if !comparisons.is_equal() {
        return Ok(comparisons);
    }

    let block_hash: Option<B256> = fields.optional("blockHash")?;
    let known = block_hash.and_then(|hash| Some((known.block(&hash)?, known.transactions(&hash)?)));
    if let Some((block, transactions)) = known {
        let rule = Rule::Position;
        let index = transactions.iter().position(|known| known.hash == transaction.hash);
        comparisons.compare(check, rule, true, index.is_some());
        comparisons.compare_field(check, rule, fields, "blockNumber", block.number)?;
        if let Some(index) = index {
            comparisons.compare_field(check, rule, fields, "transactionIndex", index as u64)?;
        }
        compare_unhashed_fields(&transaction, &block, &mut comparisons)?;
    } else {
        comparisons.not_hashed.extend(["blockHash", "transactionIndex", "gasPrice"]);
    }
    Ok(comparisons)
}

/// Compares the receipts of a block with its header, and with its transactions if they are known.
pub(super) fn compare_receipts(
    receipts: &[Value],
    requested: RequestedBlock,
    known: &impl KnownBlocks,
) -> Result<Comparisons, Reason> {
    let check = Check::Receipts;
    let (hash, number) = match (receipts.first(), requested) {
        (Some(receipt), _) => {
            let field = |name| receipt.get(name).filter(|value| !value.is_null());
            let hash: B256 = fields::read(field("blockHash").ok_or(Reason::Pending)?)?;
            (hash, fields::read(field("blockNumber").ok_or(Reason::Unreadable)?)?)
        }
        // Without receipts, only the request says which block this is
        (None, RequestedBlock::Hash(hash)) => {
            (hash, known.block(&hash).ok_or(Reason::UnknownBlock)?.number)
        }
        (None, _) => return Err(Reason::UnknownBlock),
    };
    let subject = match requested {
        RequestedBlock::Hash(requested) => requested,
        _ => hash,
    };
    let mut comparisons = Comparisons::new(subject, Some(number));
    comparisons.compare_requested(check, requested, hash, number);
    if !comparisons.is_equal() {
        return Ok(comparisons);
    }
    let block = known.block(&hash).ok_or(Reason::UnknownBlock)?;

    let receipts: Vec<_> = receipts.iter().map(ParsedReceipt::read).collect::<Result<_, _>>()?;
    let rule = Rule::ReceiptsRoot {
        types: receipts.iter().map(|receipt| receipt.type_number).collect(),
        has_status: receipts.iter().all(|receipt| receipt.has_status),
        is_before_london: block.base_fee.is_none(),
    };
    let encoded: Vec<&[u8]> = receipts.iter().map(|receipt| receipt.encoded.as_slice()).collect();
    let root = ordered_trie_root_encoded(&encoded);
    comparisons.add(check, rule, block.receipts_root, root, receipts.is_empty());
    if !comparisons.is_equal() {
        return Ok(comparisons);
    }

    let transactions = known.transactions(&hash).filter(|known| known.len() == receipts.len());
    comparisons.has_transactions = transactions.is_some();
    let mut previous_gas = 0;
    let mut log_index = 0_u64;
    for (index, receipt) in receipts.iter().enumerate() {
        for fields in std::iter::once(&receipt.fields).chain(&receipt.logs) {
            let rule = Rule::Position;
            comparisons.compare_field(check, rule, *fields, "blockHash", hash)?;
            comparisons.compare_field(check, rule, *fields, "blockNumber", block.number)?;
            comparisons.compare_field(check, rule, *fields, "transactionIndex", index as u64)?;
        }
        if let Some(transaction) = transactions.as_deref().and_then(|known| known.get(index)) {
            compare_receipt_with_transaction(receipt, transaction, &mut comparisons)?;
        }

        let check = Check::Fields;
        for log in &receipt.logs {
            comparisons.compare_field(check, Rule::LogIndex, *log, "logIndex", log_index)?;
            let is_removed =
                log.get("removed").is_some_and(|removed| *removed != Value::Bool(false));
            comparisons.compare(check, Rule::LogIndex, false, is_removed);
            if log.get("blockTimestamp").is_some() {
                let rule = Rule::BlockTimestamp;
                comparisons.compare_field(check, rule, *log, "blockTimestamp", block.timestamp)?;
            }
            log_index += 1;
        }
        let gas = receipt.cumulative_gas.saturating_sub(previous_gas);
        previous_gas = receipt.cumulative_gas;
        comparisons.compare_field(check, Rule::GasUsed, receipt.fields, "gasUsed", gas)?;
        if receipt.fields.get("blobGasPrice").is_some() &&
            !comparisons.not_hashed.contains(&"blobGasPrice")
        {
            comparisons.not_hashed.push("blobGasPrice");
        }
    }
    Ok(comparisons)
}

/// Returns `true` if both receipts have the same form, but different content, as far as the block
/// covers it. One that cannot be read, or that has a status instead of a root, only has another
/// form.
pub(super) fn is_other_receipt(first: &Value, second: &Value) -> bool {
    let read = |receipt| ParsedReceipt::read(receipt).ok();
    let hash = |receipt: &Value| fields::read::<B256>(&receipt["blockHash"]).ok();
    read(first).zip(read(second)).is_some_and(|(parsed, other)| {
        parsed.has_status == other.has_status &&
            (parsed.encoded != other.encoded || hash(first) != hash(second))
    })
}

fn compare_receipt_with_transaction(
    receipt: &ParsedReceipt<'_>,
    transaction: &KnownTransaction,
    comparisons: &mut Comparisons,
) -> Result<(), Reason> {
    let (check, fields) = (Check::ReceiptTransactions, receipt.fields);
    let rule = Rule::ReceiptOfTransaction;
    for fields in std::iter::once(&receipt.fields).chain(&receipt.logs) {
        comparisons.compare_field(check, rule, *fields, "transactionHash", transaction.hash)?;
    }
    comparisons.compare_field(check, rule, fields, "from", transaction.sender)?;
    let to: Option<Address> = fields.optional("to")?;
    if transaction.to.is_some() && to.is_none() {
        comparisons.add_missing(check, "to");
    } else {
        comparisons.compare(check, rule, transaction.to, to);
    }

    let contract: Option<Address> = fields.optional("contractAddress")?;
    let contract = contract.filter(|address| !address.is_zero());
    match (transaction.to, contract) {
        (Some(_), contract) => {
            comparisons.compare_nothing(check, Rule::ContractAddress, None::<Address>, contract);
        }
        (None, contract) => {
            let created = transaction.sender.create(transaction.nonce);
            match contract {
                Some(contract) if receipt.is_success => {
                    comparisons.compare(check, Rule::ContractAddress, created, contract);
                }
                // Client software does not agree on the address if the transaction failed
                None if !receipt.is_success => comparisons.not_hashed.push("contractAddress"),
                Some(contract) if contract == created => {
                    comparisons.not_hashed.push("contractAddress");
                }
                _ => comparisons.add_missing(check, "contractAddress"),
            }
        }
    }

    let (check, price) = (Check::Fields, transaction.gas_price);
    comparisons.compare_field(check, Rule::GasPrice, fields, "effectiveGasPrice", price)?;
    if let Some(blob_gas) = transaction.blob_gas {
        comparisons.compare_field(check, Rule::BlobGasUsed, fields, "blobGasUsed", blob_gas)?;
    }
    Ok(())
}
