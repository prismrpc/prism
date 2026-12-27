//! Reads receipts and encodes them as they are hashed.

use super::{fields::Fields, transaction::type_number, Reason};
use alloy_consensus::{Eip658Value, Receipt, RlpEncodableReceipt};
use alloy_primitives::{Address, Bloom, Log, B256};
use serde_json::Value;

pub(super) struct ParsedReceipt<'a> {
    pub(super) type_number: u8,
    /// Whether it says if the transaction succeeded. The first receipts had a hash of the state
    /// instead.
    pub(super) has_status: bool,
    pub(super) is_success: bool,
    /// The receipt as it is stored in the block.
    pub(super) encoded: Vec<u8>,
    pub(super) cumulative_gas: u64,
    pub(super) fields: Fields<'a>,
    pub(super) logs: Vec<Fields<'a>>,
}

fn is_known(name: &str) -> bool {
    matches!(
        name,
        "blobGasPrice" |
            "blobGasUsed" |
            "blockHash" |
            "blockNumber" |
            "blockTimestamp" |
            "contractAddress" |
            "cumulativeGasUsed" |
            "effectiveGasPrice" |
            "from" |
            "gasUsed" |
            "logs" |
            "logsBloom" |
            "root" |
            "status" |
            "to" |
            "transactionHash" |
            "transactionIndex" |
            "type"
    )
}

fn is_known_in_log(name: &str) -> bool {
    matches!(
        name,
        "address" |
            "blockHash" |
            "blockNumber" |
            "blockTimestamp" |
            "data" |
            "logIndex" |
            "removed" |
            "topics" |
            "transactionHash" |
            "transactionIndex"
    )
}

impl<'a> ParsedReceipt<'a> {
    pub(super) fn read(receipt: &'a Value) -> Result<Self, Reason> {
        // Before the fields, because other types also have other fields
        let type_number = type_number(receipt)?;
        let fields = Fields::new(receipt, is_known)?;
        if fields.required::<Address>("from")?.is_zero() {
            // Nobody can sign for this address. Polygon returns receipts for changes that the chain
            // itself makes, but they are not part of the block
            return Err(Reason::UnknownType);
        }

        let status = match (fields.optional::<u64>("status")?, fields.optional("root")?) {
            (Some(status @ 0..=1), None) => Eip658Value::Eip658(status == 1),
            (None, Some(root)) => Eip658Value::PostState(root),
            _ => return Err(Reason::Unreadable),
        };
        let mut logs = Vec::new();
        let mut parsed_logs = Vec::new();
        for log in fields.list("logs")? {
            let log = Fields::new(log, is_known_in_log)?;
            let topics: Vec<B256> = log.values("topics")?;
            parsed_logs.push(
                Log::new(log.required("address")?, topics, log.required("data")?)
                    .ok_or(Reason::Unreadable)?,
            );
            logs.push(log);
        }

        let cumulative_gas = fields.required("cumulativeGasUsed")?;
        let receipt = Receipt { status, cumulative_gas_used: cumulative_gas, logs: parsed_logs };
        let bloom: Bloom = fields.required("logsBloom")?;
        let mut encoded = Vec::with_capacity(1 + receipt.rlp_encoded_length_with_bloom(&bloom));
        if type_number > 0 {
            encoded.push(type_number);
        }
        receipt.rlp_encode_with_bloom(&bloom, &mut encoded);

        Ok(Self {
            type_number,
            has_status: status.is_eip658(),
            is_success: status.coerce_status(),
            encoded,
            cumulative_gas,
            fields,
            logs,
        })
    }
}
