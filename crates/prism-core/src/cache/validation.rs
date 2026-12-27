//! Data integrity validation for cached upstream responses.
//!
//! Protects against malicious or buggy upstreams by validating data before caching.

use crate::{
    cache::types::{BlockBody, LogFilter},
    utils::hex_buffer::{parse_hex_array, parse_hex_or_decimal_u64},
};
use serde_json::Value;
use tracing::{debug, warn};

#[must_use]
pub fn validate_logs_response(logs_array: &[Value], filter: &LogFilter) -> bool {
    for (idx, log) in logs_array.iter().enumerate() {
        let Some(block_number) = log
            .get("blockNumber")
            .and_then(|v| v.as_str())
            .and_then(parse_hex_or_decimal_u64)
        else {
            warn!(log_index = idx, "log validation failed: missing or invalid blockNumber");
            return false;
        };

        if block_number < filter.from_block || block_number > filter.to_block {
            warn!(
                log_index = idx,
                block_number = block_number,
                from_block = filter.from_block,
                to_block = filter.to_block,
                "log validation failed: block number outside requested range"
            );
            return false;
        }

        if log.get("logIndex").is_none() {
            warn!(log_index = idx, "log validation failed: missing logIndex");
            return false;
        }

        if log.get("address").is_none() {
            warn!(log_index = idx, "log validation failed: missing address");
            return false;
        }
    }

    debug!(
        log_count = logs_array.len(),
        from_block = filter.from_block,
        to_block = filter.to_block,
        "logs validation passed"
    );
    true
}

#[must_use]
pub fn validate_receipt_response(receipt_json: &Value, expected_tx_hash: &[u8; 32]) -> bool {
    let Some(tx_hash_str) = receipt_json.get("transactionHash").and_then(|v| v.as_str()) else {
        warn!("receipt validation failed: missing transactionHash field");
        return false;
    };

    let Some(tx_hash) = parse_hex_array::<32>(tx_hash_str) else {
        warn!(hash = tx_hash_str, "receipt validation failed: invalid hash format");
        return false;
    };

    if tx_hash != *expected_tx_hash {
        warn!(
            expected = ?expected_tx_hash,
            actual = ?tx_hash,
            "receipt validation failed: transaction hash mismatch"
        );
        return false;
    }

    if receipt_json
        .get("blockNumber")
        .and_then(|v| v.as_str())
        .and_then(parse_hex_or_decimal_u64)
        .is_none()
    {
        warn!("receipt validation failed: missing or invalid blockNumber");
        return false;
    }

    debug!(tx_hash = ?expected_tx_hash, "receipt validation passed");
    true
}

/// Checks if a receipt, or a log in one, belongs to another block than the one with this hash.
///
/// Without a hash, they do not count as belonging to another block.
#[must_use]
pub fn has_other_block(receipts: &[Value], block_hash: &[u8; 32]) -> bool {
    let is_other_block = |item: &Value| {
        let hash = item.get("blockHash").and_then(Value::as_str);
        hash.is_some_and(|hash| parse_hex_array(hash) != Some(*block_hash))
    };
    receipts.iter().any(|receipt| {
        let logs = receipt.get("logs").and_then(Value::as_array);
        is_other_block(receipt) || logs.is_some_and(|logs| logs.iter().any(is_other_block))
    })
}

/// Checks that these are the receipts of all transactions of a block, in the same order.
///
/// Their logs have to belong to the same block and transaction.
#[must_use]
pub fn are_receipts_of_block(receipts: &[Value], block_number: u64, body: &BlockBody) -> bool {
    let is_hash = |item: &Value, field: &str, expected: &[u8; 32]| {
        item.get(field).and_then(Value::as_str).and_then(parse_hex_array).as_ref() == Some(expected)
    };
    let number = |item: &Value, field: &str| {
        item.get(field).and_then(Value::as_str).and_then(parse_hex_or_decimal_u64)
    };
    let belongs_to = |item: &Value, transaction: &[u8; 32], index: u64| {
        is_hash(item, "blockHash", &body.hash) &&
            is_hash(item, "transactionHash", transaction) &&
            number(item, "blockNumber") == Some(block_number) &&
            number(item, "transactionIndex") == Some(index)
    };

    receipts.len() == body.transactions.len() &&
        receipts
            .iter()
            .zip(&body.transactions)
            .zip(0..)
            .all(|((receipt, hash), index)| {
                let logs = receipt.get("logs").and_then(Value::as_array);
                belongs_to(receipt, hash, index) &&
                    logs.is_some_and(|logs| logs.iter().all(|log| belongs_to(log, hash, index)))
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_validate_logs_response_valid() {
        let filter = LogFilter {
            from_block: 100,
            to_block: 200,
            address: None,
            topics: [None, None, None, None],
            topics_anywhere: vec![],
        };

        let logs = vec![json!({
            "blockNumber": "0x64",  // 100
            "logIndex": "0x0",
            "address": "0x1234567890123456789012345678901234567890",
            "data": "0x",
            "topics": []
        })];

        assert!(validate_logs_response(&logs, &filter));
    }

    #[test]
    fn test_validate_logs_response_out_of_range() {
        let filter = LogFilter {
            from_block: 100,
            to_block: 200,
            address: None,
            topics: [None, None, None, None],
            topics_anywhere: vec![],
        };

        let logs = vec![json!({
            "blockNumber": "0x12c",  // 300 - outside range
            "logIndex": "0x0",
            "address": "0x1234567890123456789012345678901234567890",
            "data": "0x",
            "topics": []
        })];

        assert!(!validate_logs_response(&logs, &filter));
    }

    #[test]
    fn test_validate_logs_response_missing_block_number() {
        let filter = LogFilter {
            from_block: 100,
            to_block: 200,
            address: None,
            topics: [None, None, None, None],
            topics_anywhere: vec![],
        };

        let logs = vec![json!({
            "logIndex": "0x0",
            "address": "0x1234567890123456789012345678901234567890"
        })];

        assert!(!validate_logs_response(&logs, &filter));
    }

    #[test]
    fn test_validate_receipt_response_valid() {
        let expected_hash: [u8; 32] = [0x12; 32];
        let receipt = json!({
            "transactionHash": "0x1212121212121212121212121212121212121212121212121212121212121212",
            "blockNumber": "0x1",
            "status": "0x1"
        });

        assert!(validate_receipt_response(&receipt, &expected_hash));
    }

    #[test]
    fn test_validate_receipt_response_hash_mismatch() {
        let expected_hash: [u8; 32] = [0x12; 32];
        let receipt = json!({
            "transactionHash": "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
            "blockNumber": "0x1",
            "status": "0x1"
        });

        assert!(!validate_receipt_response(&receipt, &expected_hash));
    }

    #[test]
    fn test_validate_receipt_response_missing_hash() {
        let expected_hash: [u8; 32] = [0x12; 32];
        let receipt = json!({
            "blockNumber": "0x1",
            "status": "0x1"
        });

        assert!(!validate_receipt_response(&receipt, &expected_hash));
    }

    #[test]
    fn test_receipts_have_to_be_those_of_the_block() {
        let hash = |byte: &str| format!("0x{}", byte.repeat(32));
        let item = |transaction: &str, index: &str| {
            json!({
                "blockHash": hash("bb"), "blockNumber": "0x64",
                "transactionHash": hash(transaction), "transactionIndex": index, "logs": []
            })
        };
        let body = BlockBody { hash: [0xbb; 32], transactions: vec![[1; 32], [2; 32]] };
        let mut receipts = vec![item("01", "0x0"), item("02", "0x1")];
        receipts[1]["logs"] = json!([item("02", "0x1")]);

        assert!(are_receipts_of_block(&receipts, 100, &body));
        assert!(!are_receipts_of_block(&receipts, 101, &body));
        assert!(!are_receipts_of_block(&receipts[..1], 100, &body));
        assert!(!has_other_block(&receipts, &[0xbb; 32]));
        let other_block = BlockBody { hash: [0xcc; 32], ..body.clone() };
        assert!(!are_receipts_of_block(&receipts, 100, &other_block));
        assert!(has_other_block(&receipts, &[0xcc; 32]));

        receipts[1]["logs"] = json!([item("01", "0x0")]);
        assert!(!are_receipts_of_block(&receipts, 100, &body), "log of another transaction");
        receipts.reverse();
        assert!(!are_receipts_of_block(&receipts, 100, &body), "wrong order");

        let empty = BlockBody { transactions: vec![], ..body };
        assert!(are_receipts_of_block(&[], 100, &empty));
    }
}
