//! Invalidation, statistics, and maintenance operations for `LogCache`.
//!
//! Handles cache invalidation during reorgs, statistics tracking with
//! the dirty flag pattern, and maintenance operations like pruning.

use super::LogCache;
use crate::cache::types::{CacheStats, LogFilter, LogId, LogRecord};
use std::{
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tracing::{debug, info};

impl LogCache {
    // ===== Invalidation =====

    /// Remove all logs for a block, typically called during reorgs.
    ///
    /// Uses the `block_index` for O(1) lookup of logs to remove instead of
    /// scanning the entire log store. Only updates affected bitmap entries
    /// rather than rebuilding all indexes.
    pub fn invalidate_block(&self, block_number: u64) {
        info!(block = block_number, "invalidating logs");

        let _guard = self.begin_invalidation();
        self.remove_block(block_number);
    }

    /// Removes the logs and the coverage of a block.
    ///
    /// The caller has to hold the guard of [`Self::begin_invalidation`].
    pub(crate) fn remove_block(&self, block_number: u64) {
        // Also for blocks without cached logs: the replacement block may have some.
        self.clear_block_coverage(block_number);
        self.remove_block_logs(block_number);
    }

    /// Removes the logs of a block from the store and all indexes, but keeps its coverage.
    fn remove_block_logs(&self, block_number: u64) {
        // O(1) lookup using block_index instead of O(n) scan
        let Some((_, log_ids)) = self.block_index.remove(&block_number) else {
            // No logs cached for this block - just clear exact results
            self.clear_affected_exact_results(block_number);
            return;
        };

        if log_ids.is_empty() {
            self.clear_affected_exact_results(block_number);
            return;
        }

        debug!(block = block_number, log_count = log_ids.len(), "removing logs from cache");

        let chunk_id = self.get_chunk_id(block_number);

        // Collect packed IDs to remove from bitmaps
        let mut packed_ids_to_remove = Vec::with_capacity(log_ids.len());

        // Remove logs from log_store and collect their packed IDs
        for log_id in &log_ids {
            if let Some((_, log_record)) = self.log_store.remove(log_id) {
                // Pack the log_id for bitmap removal
                if let Ok(packed_id) = log_id.pack_with_chunk_size(self.config.chunk_size) {
                    packed_ids_to_remove.push((packed_id, log_record));
                }
            }
        }

        // Remove from chunk index first (single entry)
        if let Some(mut chunk_bitmap) = self.chunk_index.get_mut(&chunk_id) {
            let bitmap = Arc::make_mut(&mut chunk_bitmap);
            for (packed_id, _) in &packed_ids_to_remove {
                bitmap.remove(*packed_id);
            }
            if chunk_bitmap.is_empty() {
                drop(chunk_bitmap); // Release the mutable reference before removing
                self.chunk_index.remove(&chunk_id);
            }
        }

        // Remove from address and topic indexes - only for affected entries
        for (packed_id, log_record) in &packed_ids_to_remove {
            self.remove_from_filter_indexes(chunk_id, *packed_id, log_record);
        }

        self.clear_affected_exact_results(block_number);

        // Mark stats as dirty (standardized pattern)
        self.stats_dirty.store(true, Ordering::Relaxed);

        debug!(
            block = block_number,
            removed_logs = packed_ids_to_remove.len(),
            "log invalidation complete"
        );
    }

    /// Removes a log from the indexes of its address and topics.
    pub(super) fn remove_from_filter_indexes(
        &self,
        chunk_id: u64,
        packed_id: u32,
        log_record: &LogRecord,
    ) {
        // Remove from address index
        let address_key = (chunk_id, log_record.address);
        if let Some(mut addr_bitmap) = self.address_index.get_mut(&address_key) {
            Arc::make_mut(&mut addr_bitmap).remove(packed_id);
            if addr_bitmap.is_empty() {
                drop(addr_bitmap);
                self.address_index.remove(&address_key);
            }
        }

        // Remove from topic indexes
        for (i, topic) in log_record.topics.iter().enumerate() {
            if let Some(topic) = topic {
                let topic_key = (chunk_id, *topic);
                if let Some(mut topic_bitmap) = self.topic_indexes[i].get_mut(&topic_key) {
                    Arc::make_mut(&mut topic_bitmap).remove(packed_id);
                    if topic_bitmap.is_empty() {
                        drop(topic_bitmap);
                        self.topic_indexes[i].remove(&topic_key);
                    }
                }
            }
        }
    }

    /// Clear all cached data. Used when authentication context changes require a full reset.
    pub async fn clear_cache(&self) {
        info!("clearing log cache");

        {
            let _guard = self.begin_invalidation();
            self.remove_all();
        }

        {
            let mut stats = self.stats.write().await;
            *stats = CacheStats::default();
        }

        // Mark stats as dirty (standardized pattern)
        self.stats_dirty.store(true, Ordering::Relaxed);
    }

    fn remove_all(&self) {
        self.log_store.clear();
        self.address_index.clear();
        for topic_index in &self.topic_indexes {
            topic_index.clear();
        }
        self.chunk_index.clear();
        self.block_index.clear();
        self.covered_blocks.clear();
        self.filtered_coverage.invalidate_all();
        self.exact_results.invalidate_all();
        self.clear_overflow_tracking();
    }

    fn clear_affected_exact_results(&self, block_number: u64) {
        #[cfg(feature = "verbose-logging")]
        info!(block = block_number, "invalidating exact results cache");
        let _ = block_number; // Silence unused warning when verbose-logging is disabled
        self.exact_results.invalidate_all();
    }

    // ===== Statistics =====

    /// Estimates how many bytes the logs take from the size of some of them.
    ///
    /// There can be hundreds of thousands, so it would take too long to look at all.
    fn estimate_log_memory(&self, count: usize) -> usize {
        const SAMPLES: usize = 1000;
        // The entry in the map, which is never full, and the counters of the `Arc`
        const OVERHEAD: usize = 2 * std::mem::size_of::<(LogId, Arc<LogRecord>)>() + 16;

        let sizes = self.log_store.iter().take(SAMPLES);
        let (samples, bytes) = sizes.fold((0, 0), |(samples, bytes), entry| {
            (samples + 1, bytes + OVERHEAD + entry.value().memory_size())
        });
        (bytes * count).checked_div(samples).unwrap_or(0)
    }

    /// Updates statistics about the cache.
    ///
    /// Stats computation is done outside the write lock to avoid blocking concurrent
    /// queries during iteration over bitmap indexes. Only the final write acquires the lock.
    pub(crate) async fn update_stats(&self) {
        let log_store_size = self.log_store.len();
        let log_store_memory = self.estimate_log_memory(log_store_size);
        let exact_result_count = usize::try_from(self.exact_results.entry_count()).unwrap_or(0);

        // Compute bitmap memory usage while NOT holding any locks
        let mut bitmap_memory = 0;

        bitmap_memory += self
            .address_index
            .iter()
            .map(|entry| entry.value().serialized_size())
            .sum::<usize>();

        for topic_index in &self.topic_indexes {
            bitmap_memory +=
                topic_index.iter().map(|entry| entry.value().serialized_size()).sum::<usize>();
        }

        bitmap_memory += self
            .chunk_index
            .iter()
            .map(|entry| entry.value().serialized_size())
            .sum::<usize>();

        {
            let mut stats = self.stats.write().await;
            stats.log_store_size = log_store_size;
            stats.exact_result_count = exact_result_count;
            stats.bitmap_memory_usage = bitmap_memory;
            stats.log_store_memory = log_store_memory;
            stats.total_log_ids_cached = log_store_size;
        }

        self.stats_dirty.store(false, Ordering::Relaxed);
        *self.last_stats_update.write().await = Instant::now();
    }

    /// Check if stats need updating based on time elapsed.
    ///
    /// Updates are triggered if more than 5 minutes have passed since last update.
    pub async fn should_update_stats(&self) -> bool {
        let last_update = *self.last_stats_update.read().await;
        let time_elapsed = last_update.elapsed();

        time_elapsed > Duration::from_secs(300)
    }

    pub async fn force_update_stats(&self) {
        self.update_stats().await;
    }

    #[deprecated(since = "0.1.0", note = "Use get_stats() which handles dirty flag automatically")]
    pub fn get_changes_since_last_stats(&self) -> usize {
        usize::from(self.stats_dirty.load(Ordering::Relaxed))
    }

    pub fn start_background_stats_updater(
        self: Arc<Self>,
        mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
    ) {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let last_update = *self.last_stats_update.read().await;
                        if last_update.elapsed() > Duration::from_secs(600) {
                            self.force_update_stats().await;
                        }
                    }
                    _ = shutdown_rx.recv() => {
                        tracing::debug!("log cache stats updater shutting down");
                        break;
                    }
                }
            }
        });
    }

    /// Returns current cache statistics, recomputing if dirty flag is set.
    pub async fn get_stats(&self) -> CacheStats {
        if self.stats_dirty.swap(false, Ordering::Relaxed) {
            self.update_stats().await;
        }
        let mut stats = self.stats.read().await.clone();
        stats.log_cache_hits = self.lookups.hits.load(Ordering::Relaxed);
        stats.log_cache_partial_hits = self.lookups.partial_hits.load(Ordering::Relaxed);
        stats.log_cache_misses = self.lookups.misses.load(Ordering::Relaxed);
        stats
    }

    // ===== Maintenance =====

    /// Preload logs for a block range and cache the exact filter result.
    ///
    /// Marks the entire range as covered.
    pub async fn warm_range(&self, from_block: u64, to_block: u64, logs: Vec<(LogId, LogRecord)>) {
        #[cfg(feature = "verbose-logging")]
        info!(from_block = from_block, to_block = to_block, "warming log cache");

        self.insert_logs_bulk_no_stats(logs).await;

        // Mark the entire range as covered (even blocks without logs)
        self.mark_range_covered(from_block, to_block);

        let wildcard_filter = LogFilter::new(from_block, to_block);

        let log_ids: Vec<LogId> = self
            .log_store
            .iter()
            .filter(|entry| {
                let log_id = entry.key();
                log_id.block_number >= from_block && log_id.block_number <= to_block
            })
            .map(|entry| *entry.key())
            .collect();

        self.cache_exact_result(&wildcard_filter, log_ids).await;
    }

    /// Remove old chunks outside the retention window to bound memory usage.
    pub async fn prune_old_chunks(&self, current_tip: u64, retain_blocks: u64) {
        let keep_from = current_tip.saturating_sub(retain_blocks);
        let keep_chunk = self.get_chunk_id(keep_from);

        self.remove_chunks_before(keep_chunk);
        self.update_stats().await;
    }

    fn remove_chunks_before(&self, keep_chunk: u64) {
        let _guard = self.begin_invalidation();

        let old_blocks: Vec<u64> = self
            .block_index
            .iter()
            .filter(|e| self.get_chunk_id(*e.key()) < keep_chunk)
            .map(|e| *e.key())
            .collect();

        // By chunk, because blocks without logs are not in the block index. Coverage goes first so
        // that no query finds a block covered after its logs are gone.
        self.clear_coverage_before_chunk(keep_chunk);

        for block_number in old_blocks {
            self.remove_block_logs(block_number);
        }

        self.overflow_addresses.retain(|(chunk_id, _)| *chunk_id >= keep_chunk);
        self.overflow_topics.retain(|(chunk_id, _, _)| *chunk_id >= keep_chunk);
    }
}
