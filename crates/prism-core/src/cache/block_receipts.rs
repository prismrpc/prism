//! Stores the receipts of whole blocks, together with the logs in them.
//!
//! Used for new blocks from a WebSocket connection and for answers to `eth_getBlockReceipts`.

use super::{
    converter::{json_log_to_log_record, json_receipt_to_receipt_record},
    log_cache::CacheSnapshot,
    types::{LogFilter, LogId, LogRecord},
    CacheManager,
};
use serde_json::Value;
use std::sync::Arc;
use tracing::{debug, warn};

/// Checks whether every log of a block was read from its receipts.
///
/// Without receipts the answer is `false`, because the upstream may not have them yet.
fn is_complete_log_set(receipts: &[Value], log_count: usize) -> bool {
    let expected: Option<usize> = receipts
        .iter()
        .map(|receipt| receipt.get("logs")?.as_array().map(Vec::len))
        .sum();
    !receipts.is_empty() && expected == Some(log_count)
}

impl CacheManager {
    /// Caches the receipts of a block and, if `with_logs` is set, their logs.
    ///
    /// The caller has to check that they belong to this block, and that the block is the current
    /// one of its height, before and after the call. `snapshot` has to be from before the
    /// receipts were requested.
    ///
    /// With the logs, later requests for the logs of the block are answered from the cache, unless
    /// a log could not be read or the cached block has more transactions than there are receipts.
    /// So `with_logs` is only right for a block that is deep enough below the tip, or whose
    /// replacement Prism would notice because it knows the hash of the block at this height.
    pub(crate) async fn insert_block_receipts(
        &self,
        block_number: u64,
        block_hash: &[u8; 32],
        receipts: &[Value],
        snapshot: CacheSnapshot,
        with_logs: bool,
    ) {
        let mut logs: Vec<(LogId, Arc<LogRecord>)> = Vec::new();
        let mut records = Vec::with_capacity(receipts.len());
        for receipt_json in receipts {
            if let Some(receipt) = json_receipt_to_receipt_record(receipt_json) {
                logs.extend(receipt.logs.iter().cloned());
                records.push(receipt);
            } else if let Some(receipt_logs) = receipt_json.get("logs").and_then(Value::as_array) {
                // The logs can be fine even if the receipt is not
                let receipt_logs = receipt_logs.iter().filter_map(json_log_to_log_record);
                logs.extend(receipt_logs.map(|(id, record)| (id, Arc::new(record))));
            }
        }

        let transaction_count =
            self.get_body_by_hash(block_hash).map_or(0, |body| body.transactions.len());
        let has_all_receipts = receipts.len() >= transaction_count;
        if !has_all_receipts {
            warn!(
                block_number,
                transaction_count,
                receipt_count = receipts.len(),
                "the provider did not return every receipt of the block"
            );
        }
        let has_all_logs =
            with_logs && has_all_receipts && is_complete_log_set(receipts, logs.len());
        debug!(
            block_number,
            receipt_count = receipts.len(),
            cached_count = records.len(),
            log_count = logs.len(),
            with_logs,
            has_all_logs,
            "caching the receipts of a block"
        );

        let store_logs = async {
            if with_logs && !logs.is_empty() {
                self.insert_logs_bulk_no_stats(logs).await;
                if self.should_update_stats().await {
                    self.update_stats_on_demand().await;
                }
            }
        };
        let store_receipts = async {
            if !records.is_empty() {
                self.insert_receipts_bulk_no_stats(records).await;
                self.transaction_cache.update_stats_on_demand().await;
            }
        };
        tokio::join!(store_logs, store_receipts);

        if has_all_logs {
            self.log_cache
                .mark_filter_covered_since(&LogFilter::new(block_number, block_number), snapshot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cache::{types::BlockBody, CacheManagerConfig},
        chain::ChainState,
    };
    use serde_json::json;

    #[test]
    fn test_is_complete_log_set() {
        let receipts = [json!({"logs": [{}, {}]}), json!({"logs": []}), json!({"logs": [{}]})];
        assert!(is_complete_log_set(&receipts, 3));
        assert!(!is_complete_log_set(&receipts, 2), "a log was not parsed");

        let without_logs = [receipts[0].clone(), json!({"status": "0x1"})];
        assert!(!is_complete_log_set(&without_logs, 2));
        assert!(!is_complete_log_set(&[], 0));
    }

    #[tokio::test]
    async fn test_missing_receipts_do_not_hide_their_logs() {
        for (transactions, missing) in [(1, vec![]), (2, vec![(100, 100)])] {
            let cache =
                CacheManager::new(&CacheManagerConfig::default(), Arc::new(ChainState::new()))
                    .expect("valid config");
            let mut header = crate::cache::types::BlockHeader::default();
            (header.number, header.hash) = (100, [7; 32]);
            let body = BlockBody { hash: [7; 32], transactions: vec![[1; 32]; transactions] };
            cache.insert_block(header, body, vec![], true).await;

            let snapshot = cache.log_cache.snapshot();
            cache
                .insert_block_receipts(100, &[7; 32], &[json!({"logs": []})], snapshot, true)
                .await;

            let (_, ranges) = cache.log_cache.query_logs(&LogFilter::new(100, 100), 1000).await;
            assert_eq!(ranges, missing, "{transactions} transactions");
        }
    }
}
