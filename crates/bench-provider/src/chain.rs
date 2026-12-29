//! A generated chain with blocks of a realistic size.
//!
//! All hashes, signatures and roots are valid, so Prism can check the answers as usual. The same
//! settings always lead to the same chain, so that different versions get the same data.

use alloy_consensus::{
    proofs::calculate_withdrawals_root, Header, Receipt, ReceiptEnvelope, SignableTransaction,
    TxEip1559, TxReceipt, EMPTY_OMMER_ROOT_HASH,
};
use alloy_eips::{eip2718::Encodable2718, eip4895::Withdrawal};
use alloy_primitives::{keccak256, Address, Bloom, Bytes, Log, Signature, TxKind, B256, U256};
use alloy_trie::root::ordered_trie_root_encoded;
use rayon::prelude::*;
use serde_json::{json, Value};
use std::{collections::HashMap, fmt::Write};

pub const CHAIN_ID: u64 = 1337;

/// Number of the first block.
pub const FIRST: u64 = 1_000_000;

const FIRST_TIMESTAMP: u64 = 1_800_000_000;
const CONTRACTS: u64 = 200;
const BASE_FEE: u64 = 1_000_000_000;
const TIP: u128 = 100_000_000;
const GAS: u64 = 90_000;

/// The x coordinate of a point on the curve. With it, almost every other half is a valid signature
/// of somebody, so no keys are needed.
const SIGNATURE_R: U256 = U256::from_be_slice(&[
    0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87, 0x0b, 0x07,
    0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16, 0xf8, 0x17, 0x98,
]);

/// A log, ready to be sent.
pub struct StoredLog {
    pub address: Address,
    pub topics: Vec<B256>,
    pub json: String,
}

/// A receipt without its logs. They belong between the two parts.
struct StoredReceipt {
    start: String,
    end: String,
    logs: Vec<StoredLog>,
}

pub struct Block {
    pub hash: B256,
    pub transaction_hashes: Vec<B256>,
    /// The fields of the header, without the closing brace
    header: String,
    transactions: Vec<String>,
    receipts: Vec<StoredReceipt>,
}

pub struct Chain {
    pub blocks: Vec<Block>,
    by_hash: HashMap<B256, usize>,
    transactions: HashMap<B256, (usize, usize)>,
}

/// A pseudo-random value that only depends on its input.
fn word(kind: &str, number: u64) -> B256 {
    let mut input = kind.as_bytes().to_vec();
    input.extend(number.to_be_bytes());
    keccak256(input)
}

fn pick(kind: &str, number: u64, below: u64) -> u64 {
    word(kind, number).as_slice()[..8]
        .iter()
        .fold(0, |sum, byte| (sum << 8) | u64::from(*byte)) %
        below
}

/// The contracts that the transactions call.
pub fn contract(number: u64) -> Address {
    Address::from_word(word("contract", number % CONTRACTS))
}

/// The first topic of all logs.
pub fn transfer_topic() -> B256 {
    keccak256("Transfer(address,address,uint256)")
}

/// A few contracts have most of the logs, like on a real chain.
fn busy_contract(seed: u64) -> Address {
    let range = 1 << (pick("range", seed, 8) + 1);
    contract(pick("busy", seed, range))
}

/// The parts of a block that do not depend on its hash.
struct Draft {
    transactions: Vec<Transaction>,
    transactions_root: B256,
    receipts_root: B256,
    bloom: Bloom,
}

struct Transaction {
    hash: B256,
    sender: Address,
    content: TxEip1559,
    signature: Signature,
    logs: Vec<Log>,
}

fn transaction(id: u64) -> Transaction {
    let to = busy_contract(id);
    // Most calls are short, some have much more data
    let words = if pick("size", id, 10) == 0 { 40 } else { 2 };
    let mut input = vec![0xa9, 0x05, 0x9c, 0xbb];
    for part in 0..words {
        input.extend(word("input", id * 64 + part));
    }
    let content = TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: id,
        gas_limit: 2 * GAS,
        max_fee_per_gas: 2 * u128::from(BASE_FEE),
        max_priority_fee_per_gas: TIP,
        to: TxKind::Call(to),
        input: input.into(),
        ..Default::default()
    };
    let s = U256::from_be_bytes(word("signature", id).0) >> 2;
    let signature = Signature::new(SIGNATURE_R, s, false);
    let sender = signature
        .recover_address_from_prehash(&content.signature_hash())
        .expect("the signature is valid");
    let count = [0, 1, 1, 2, 2, 6][usize::try_from(pick("logs", id, 6)).unwrap_or(0)];
    let logs = (0..count).map(|index| {
        let seed = id * 8 + index;
        let topics = vec![transfer_topic(), sender.into_word(), contract(seed).into_word()];
        let data = Bytes::copy_from_slice(U256::from(pick("amount", seed, 1 << 40)).as_le_slice());
        Log::new_unchecked(busy_contract(seed), topics, data)
    });
    let logs = logs.collect();
    let signed = content.clone().into_signed(signature);
    Transaction { hash: *signed.hash(), sender, content, signature, logs }
}

fn draft(number: u64, average: u64) -> Draft {
    let count = average / 2 + pick("transactions", number, average + 1);
    let transactions: Vec<_> =
        (0..count).map(|index| transaction(number * 10_000 + index)).collect();
    let encoded: Vec<_> = transactions
        .iter()
        .map(|item| item.content.clone().into_signed(item.signature).encoded_2718())
        .collect();
    let mut bloom = Bloom::default();
    let receipts: Vec<_> = (GAS..)
        .step_by(usize::try_from(GAS).unwrap_or(1))
        .zip(&transactions)
        .map(|(cumulative_gas_used, item)| {
            let receipt =
                Receipt { status: true.into(), cumulative_gas_used, logs: item.logs.clone() };
            bloom.accrue_bloom(&receipt.bloom());
            ReceiptEnvelope::Eip1559(receipt.with_bloom()).encoded_2718()
        })
        .collect();
    Draft {
        transactions,
        transactions_root: ordered_trie_root_encoded(&encoded),
        receipts_root: ordered_trie_root_encoded(&receipts),
        bloom,
    }
}

fn withdrawals(number: u64) -> Vec<Withdrawal> {
    let item = |index| Withdrawal {
        index: number * 16 + index,
        validator_index: pick("validator", number * 16 + index, 1_000_000),
        address: contract(index),
        amount: 18_000_000 + index,
    };
    (0..16).map(item).collect()
}

fn header(number: u64, parent_hash: B256, draft: &Draft) -> Header {
    Header {
        parent_hash,
        ommers_hash: EMPTY_OMMER_ROOT_HASH,
        beneficiary: contract(number),
        state_root: word("state", number),
        transactions_root: draft.transactions_root,
        receipts_root: draft.receipts_root,
        logs_bloom: draft.bloom,
        number,
        gas_limit: 60_000_000,
        gas_used: GAS * draft.transactions.len() as u64,
        timestamp: FIRST_TIMESTAMP + (number - FIRST) * 12,
        extra_data: Bytes::from_static(b"bench"),
        mix_hash: word("random", number),
        base_fee_per_gas: Some(BASE_FEE),
        withdrawals_root: Some(calculate_withdrawals_root(&withdrawals(number))),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        parent_beacon_block_root: Some(word("beacon", number)),
        ..Default::default()
    }
}

fn hex(number: impl std::fmt::LowerHex) -> String {
    format!("{number:#x}")
}

/// The fields of the header, without the closing brace.
fn header_json(header: &Header, hash: B256) -> String {
    let withdrawals: Vec<_> = withdrawals(header.number)
        .iter()
        .map(|item| {
            json!({
                "index": hex(item.index),
                "validatorIndex": hex(item.validator_index),
                "address": item.address,
                "amount": hex(item.amount),
            })
        })
        .collect();
    let mut text = json!({
        "hash": hash,
        "parentHash": header.parent_hash,
        "sha3Uncles": header.ommers_hash,
        "miner": header.beneficiary,
        "stateRoot": header.state_root,
        "transactionsRoot": header.transactions_root,
        "receiptsRoot": header.receipts_root,
        "logsBloom": header.logs_bloom,
        "difficulty": "0x0",
        "number": hex(header.number),
        "gasLimit": hex(header.gas_limit),
        "gasUsed": hex(header.gas_used),
        "timestamp": hex(header.timestamp),
        "extraData": header.extra_data,
        "mixHash": header.mix_hash,
        "nonce": header.nonce,
        "baseFeePerGas": hex(BASE_FEE),
        "withdrawalsRoot": header.withdrawals_root,
        "blobGasUsed": "0x0",
        "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": header.parent_beacon_block_root,
        "size": "0x20000",
        "uncles": [],
        "withdrawals": withdrawals,
    })
    .to_string();
    text.pop();
    text
}

fn render(header: &Header, draft: Draft) -> Block {
    let hash = header.hash_slow();
    let price = hex(u128::from(BASE_FEE) + TIP);
    let mut block = Block {
        hash,
        transaction_hashes: draft.transactions.iter().map(|item| item.hash).collect(),
        header: header_json(header, hash),
        transactions: Vec::new(),
        receipts: Vec::new(),
    };
    let mut log_index = 0;
    for (index, item) in draft.transactions.into_iter().enumerate() {
        let position = |mut value: Value| {
            value["blockHash"] = json!(hash);
            value["blockNumber"] = json!(hex(header.number));
            value["transactionIndex"] = json!(hex(index));
            value
        };
        let transaction = position(json!({
            "hash": item.hash,
            "type": "0x2",
            "chainId": hex(CHAIN_ID),
            "nonce": hex(item.content.nonce),
            "from": item.sender,
            "to": item.content.to.to(),
            "gas": hex(item.content.gas_limit),
            "gasPrice": price,
            "maxFeePerGas": hex(item.content.max_fee_per_gas),
            "maxPriorityFeePerGas": hex(item.content.max_priority_fee_per_gas),
            "value": "0x0",
            "input": item.content.input,
            "accessList": [],
            "r": hex(item.signature.r()),
            "s": hex(item.signature.s()),
            "v": "0x0",
            "yParity": "0x0",
        }));
        block.transactions.push(transaction.to_string());
        let mut bloom = Bloom::default();
        bloom.accrue_logs(&item.logs);
        let logs = item.logs.into_iter().map(|log| {
            let json = position(json!({
                "address": log.address,
                "topics": log.topics(),
                "data": log.data.data,
                "transactionHash": item.hash,
                "blockTimestamp": hex(header.timestamp),
                "logIndex": hex(log_index),
                "removed": false,
            }));
            log_index += 1;
            StoredLog {
                address: log.address,
                topics: log.topics().to_vec(),
                json: json.to_string(),
            }
        });
        let logs = logs.collect();
        let receipt = position(json!({
            "transactionHash": item.hash,
            "type": "0x2",
            "status": "0x1",
            "from": item.sender,
            "to": item.content.to.to(),
            "contractAddress": null,
            "gasUsed": hex(GAS),
            "cumulativeGasUsed": hex(GAS * (index as u64 + 1)),
            "effectiveGasPrice": price,
            "logsBloom": bloom,
        }));
        let mut start = receipt.to_string();
        start.pop();
        start.push_str(r#","logs":["#);
        block.receipts.push(StoredReceipt { start, end: "]}".into(), logs });
    }
    block
}

fn join<'a>(target: &mut String, items: impl Iterator<Item = &'a str>) {
    for (index, item) in items.enumerate() {
        if index > 0 {
            target.push(',');
        }
        target.push_str(item);
    }
}

impl Block {
    pub fn json(&self, with_transactions: bool) -> String {
        let mut text = self.header.clone();
        text.push_str(r#","transactions":["#);
        if with_transactions {
            join(&mut text, self.transactions.iter().map(String::as_str));
        } else {
            for (index, hash) in self.transaction_hashes.iter().enumerate() {
                let comma = if index > 0 { "," } else { "" };
                let _ = write!(text, r#"{comma}"{hash}""#);
            }
        }
        text.push_str("]}");
        text
    }

    /// The block as in a `newHeads` notification.
    pub fn announcement(&self) -> String {
        format!("{}}}", self.header)
    }

    pub fn transaction(&self, index: usize) -> &str {
        &self.transactions[index]
    }

    pub fn receipt(&self, index: usize) -> String {
        let receipt = &self.receipts[index];
        let mut text = receipt.start.clone();
        join(&mut text, receipt.logs.iter().map(|log| log.json.as_str()));
        text.push_str(&receipt.end);
        text
    }

    pub fn all_receipts(&self) -> String {
        let receipts: Vec<_> = (0..self.receipts.len()).map(|index| self.receipt(index)).collect();
        format!("[{}]", receipts.join(","))
    }

    pub fn logs(&self) -> impl Iterator<Item = &StoredLog> {
        self.receipts.iter().flat_map(|receipt| &receipt.logs)
    }
}

impl Chain {
    /// Generates a chain whose blocks have this number of transactions on average.
    pub fn new(blocks: u64, transactions: u64) -> Self {
        let drafts: Vec<_> = (FIRST..FIRST + blocks)
            .into_par_iter()
            .map(|number| draft(number, transactions))
            .collect();
        let mut parent = word("parent", 0);
        let with_header: Vec<_> = (FIRST..)
            .zip(drafts)
            .map(|(number, draft)| {
                let header = header(number, parent, &draft);
                parent = header.hash_slow();
                (header, draft)
            })
            .collect();
        let blocks: Vec<_> = with_header
            .into_par_iter()
            .map(|(header, draft)| render(&header, draft))
            .collect();
        let by_hash = blocks.iter().enumerate().map(|(index, block)| (block.hash, index)).collect();
        let transactions = blocks
            .iter()
            .enumerate()
            .flat_map(|(block, content)| {
                let hashes = content.transaction_hashes.iter().enumerate();
                hashes.map(move |(index, hash)| (*hash, (block, index)))
            })
            .collect();
        Self { blocks, by_hash, transactions }
    }

    pub fn by_number(&self, number: u64) -> Option<&Block> {
        self.blocks.get(usize::try_from(number.checked_sub(FIRST)?).ok()?)
    }

    pub fn number_of(&self, hash: &B256) -> Option<u64> {
        self.by_hash.get(hash).map(|index| FIRST + *index as u64)
    }

    /// The number of the block, and the position in it.
    pub fn find_transaction(&self, hash: &B256) -> Option<(u64, usize)> {
        self.transactions
            .get(hash)
            .map(|(block, index)| (FIRST + *block as u64, *index))
    }

    /// What the load generator needs to ask for existing data.
    pub fn index(&self) -> Value {
        let blocks: Vec<_> = self
            .blocks
            .iter()
            .map(|block| {
                let step = (block.transaction_hashes.len() / 8).max(1);
                let transactions: Vec<_> =
                    block.transaction_hashes.iter().step_by(step).take(8).collect();
                json!({ "hash": block.hash, "transactions": transactions })
            })
            .collect();
        let contracts: Vec<_> = (0..CONTRACTS).map(contract).collect();
        json!({
            "first": FIRST,
            "blocks": blocks,
            "contracts": contracts,
            "topic": transfer_topic(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::verification::{
        Content, Outcome, Requested, RequestedBlock, VerificationConfig, Verifier,
    };
    use std::sync::Arc;

    #[test]
    fn test_prism_accepts_all_hashes() {
        let chain = Chain::new(5, 20);
        let verifier = Verifier::new(&VerificationConfig::default());
        let name: Arc<str> = "bench".into();
        for (number, block) in (FIRST..).zip(&chain.blocks) {
            let check = |requested, text: &str| {
                let answer: Value = serde_json::from_str(text).unwrap();
                match verifier.check(CHAIN_ID, &name, requested, &answer).outcome {
                    Outcome::Verified(result) => result.content,
                    other => panic!("block {number}: {other:?}"),
                }
            };
            let requested = RequestedBlock::Number(number);
            assert_eq!(check(Requested::Block(requested), &block.json(false)), Content::Header);
            assert_eq!(check(Requested::Block(requested), &block.json(true)), Content::Block);
            assert_eq!(
                check(Requested::Receipts(requested), &block.all_receipts()),
                Content::Receipts
            );
            let hash = block.transaction_hashes[3];
            assert_eq!(
                check(Requested::Transaction(hash), block.transaction(3)),
                Content::Transaction
            );
        }
    }

    #[test]
    fn test_blocks_are_linked_and_always_the_same() {
        let (first, second) = (Chain::new(4, 10), Chain::new(4, 10));
        for (a, b) in first.blocks.iter().zip(&second.blocks) {
            assert_eq!(a.hash, b.hash);
        }
        for pair in first.blocks.windows(2) {
            let block: Value = serde_json::from_str(&pair[1].json(false)).unwrap();
            assert_eq!(block["parentHash"], json!(pair[0].hash));
        }
    }
}
