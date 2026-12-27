//! Reads the header of a block and calculates its hash.

use super::{
    fields::{Fields, FromHex},
    Reason,
};
use alloy_consensus::Header;
use alloy_primitives::B256;
use serde_json::Value;

/// How many of the optional fields a header has. Hard forks added them one after the other, so this
/// also says which ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(super) struct HeaderFields(pub(super) u8);

/// A block, except for its transactions.
pub(super) struct ParsedHeader<'a> {
    pub(super) header: Header,
    /// The hash that the provider says the block has.
    pub(super) hash: B256,
    pub(super) optional: HeaderFields,
    pub(super) block: Fields<'a>,
}

fn is_known(name: &str) -> bool {
    matches!(
        name,
        "hash" |
            "parentHash" |
            "sha3Uncles" |
            "miner" |
            "stateRoot" |
            "transactionsRoot" |
            "receiptsRoot" |
            "logsBloom" |
            "difficulty" |
            "number" |
            "gasLimit" |
            "gasUsed" |
            "timestamp" |
            "extraData" |
            "mixHash" |
            "nonce" |
            "baseFeePerGas" |
            "withdrawalsRoot" |
            "blobGasUsed" |
            "excessBlobGas" |
            "parentBeaconBlockRoot" |
            "requestsHash" |
            "blockAccessListHash" |
            "slotNumber" |
            "transactions" |
            "uncles" |
            "withdrawals"
    ) || is_not_hashed(name)
}

/// Fields of a block that are not part of its header, so the hash says nothing about them. After
/// those of Ethereum, they are from BNB Smart Chain, Base, Sonic and Arbitrum.
const NOT_HASHED: [&str; 9] = [
    "size",
    "totalDifficulty",
    "milliTimestamp",
    "timestampMs",
    "timestampNano",
    "epoch",
    "l1BlockNumber",
    "sendCount",
    "sendRoot",
];

fn is_not_hashed(name: &str) -> bool {
    NOT_HASHED.contains(&name)
}

impl<'a> ParsedHeader<'a> {
    /// Returns the fields of the answer that the hash says nothing about.
    pub(super) fn not_hashed(&self) -> impl Iterator<Item = &'static str> + '_ {
        NOT_HASHED.into_iter().filter(|name| self.block.get(name).is_some())
    }

    pub(super) fn read(block: &'a Value) -> Result<Self, Reason> {
        // Before the other fields, because a pending block lacks several of them
        if block.is_object() && block.get("hash").is_none_or(Value::is_null) {
            return Err(Reason::Pending);
        }
        let block = Fields::new(block, is_known)?;
        let mut optional = Optional { block, count: 0, is_complete: false, has_gap: false };
        let header = Header {
            parent_hash: block.required("parentHash")?,
            ommers_hash: block.required("sha3Uncles")?,
            beneficiary: block.required("miner")?,
            state_root: block.required("stateRoot")?,
            transactions_root: block.required("transactionsRoot")?,
            receipts_root: block.required("receiptsRoot")?,
            logs_bloom: block.required("logsBloom")?,
            difficulty: block.required("difficulty")?,
            number: block.required("number")?,
            gas_limit: block.required("gasLimit")?,
            gas_used: block.required("gasUsed")?,
            timestamp: block.required("timestamp")?,
            extra_data: block.required("extraData")?,
            mix_hash: block.required("mixHash")?,
            nonce: block.required("nonce")?,
            base_fee_per_gas: optional.read("baseFeePerGas")?,
            withdrawals_root: optional.read("withdrawalsRoot")?,
            blob_gas_used: optional.read("blobGasUsed")?,
            excess_blob_gas: optional.read("excessBlobGas")?,
            parent_beacon_block_root: optional.read("parentBeaconBlockRoot")?,
            requests_hash: optional.read("requestsHash")?,
            block_access_list_hash: optional.read("blockAccessListHash")?,
            slot_number: optional.read("slotNumber")?,
        };
        if optional.has_gap {
            // The encoding does not say which field is missing, so another one could take its place
            return Err(Reason::Unreadable);
        }
        let optional = HeaderFields(optional.count);
        Ok(Self { header, hash: block.required("hash")?, optional, block })
    }
}

/// Reads the optional fields in the order in which they are encoded.
struct Optional<'a> {
    block: Fields<'a>,
    count: u8,
    /// Whether a field was missing, so that there may be no others
    is_complete: bool,
    /// Whether a field exists although one before it is missing
    has_gap: bool,
}

impl Optional<'_> {
    fn read<T: FromHex>(&mut self, name: &str) -> Result<Option<T>, Reason> {
        let value = self.block.optional(name)?;
        if value.is_some() {
            self.has_gap |= self.is_complete;
            self.count += 1;
        } else {
            self.is_complete = true;
        }
        Ok(value)
    }
}
