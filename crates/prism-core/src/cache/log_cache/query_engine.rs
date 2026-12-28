//! Query processing logic for `LogCache`.
//!
//! Handles log queries, bitmap filtering, exact result caching,
//! and log retrieval operations.

use super::{coverage::CoverageKey, LogCache};
use crate::cache::{
    converter::json_log_to_log_record,
    types::{LogFilter, LogId, LogRecord},
};
use roaring::RoaringBitmap;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};
use tracing::{debug, trace};

/// How to find the logs of one chunk that match a filter.
#[derive(Default)]
struct ChunkFilter {
    bitmaps: Vec<Arc<RoaringBitmap>>,
    unindexed_address: Option<[u8; 20]>,
    unindexed_topics: [Option<[u8; 32]>; 4],
}

impl LogCache {
    /// Query logs matching the filter.
    ///
    /// Returns a tuple of (`matching_log_ids`, `missing_ranges`). An empty `missing_ranges`
    /// indicates a complete cache hit. Non-empty ranges mean the caller should fetch
    /// from upstream to fill gaps.
    ///
    /// Queries are clamped to `safety_depth` blocks from `current_tip` to avoid caching
    /// data in the reorg window. For example, with `safety_depth=12` and `tip=1000`, only
    /// blocks up to 988 will be considered for full cache hits.
    pub async fn query_logs(
        &self,
        filter: &LogFilter,
        current_tip: u64,
    ) -> (Vec<LogId>, Vec<(u64, u64)>) {
        #[cfg(feature = "verbose-logging")]
        trace!(from_block = filter.from_block, to_block = filter.to_block, "querying logs");

        if let Some(exact_ids) = self.get_exact_result(filter).await {
            #[cfg(feature = "verbose-logging")]
            debug!(count = exact_ids.len(), "exact cache hit");
            return (exact_ids, Vec::new());
        }

        let snapshot = self.snapshot();
        let estimated_logs =
            usize::try_from((filter.to_block - filter.from_block + 1) * 10).unwrap_or(0);
        let mut log_ids = Vec::with_capacity(estimated_logs.min(1000));
        let mut covered_blocks = HashSet::new();

        let effective_to_block = self.effective_to_block(filter, current_tip);

        #[cfg(feature = "verbose-logging")]
        debug!(
            from_block = filter.from_block,
            to_block = filter.to_block,
            effective_to = effective_to_block,
            "evaluating cached data"
        );

        let start_chunk = self.get_chunk_id(filter.from_block);
        let end_chunk = self.get_chunk_id(filter.to_block);

        let coverage_keys = CoverageKey::covering(filter);

        for chunk_id in start_chunk..=end_chunk {
            // Has to come first: blocks are marked as covered after their logs were indexed.
            self.add_chunk_coverage(
                chunk_id,
                filter.from_block,
                effective_to_block,
                &coverage_keys,
                &mut covered_blocks,
            );
            self.collect_cached_logs(chunk_id, filter, &mut log_ids);
        }

        // The coverage may have been read before the invalidation and the logs after it.
        if !self.is_unchanged_since(snapshot) {
            debug!("logs were invalidated during the query, treating it as a miss");
            return (Vec::new(), vec![(filter.from_block, filter.to_block)]);
        }

        let missing_ranges =
            Self::compute_missing_ranges_from_coverage(filter, effective_to_block, &covered_blocks);

        if missing_ranges.is_empty() {
            #[cfg(feature = "verbose-logging")]
            debug!(logs = log_ids.len(), "full cache hit");
            self.cache_exact_result_since(filter, log_ids.clone(), snapshot).await;
        } else {
            #[cfg(feature = "verbose-logging")]
            debug!(
                logs = log_ids.len(),
                missing_range_count = missing_ranges.len(),
                "partial cache hit"
            );
        }

        (log_ids, missing_ranges)
    }

    /// Adds the cached logs of a chunk that match the filter, whether or not their blocks are
    /// covered.
    fn collect_cached_logs(&self, chunk_id: u64, filter: &LogFilter, out: &mut Vec<LogId>) {
        let Some(chunk_bitmap) = self.chunk_index.get(&chunk_id) else {
            return;
        };
        let Some(mut chunk_filter) = self.prepare_chunk_filter(chunk_id, filter) else {
            return;
        };

        let filtered = Self::intersect_filters_in_order(&chunk_bitmap, &mut chunk_filter.bitmaps);
        // The records are read without the lock on the chunk
        drop(chunk_bitmap);
        self.collect_matching_logs_for_chunk(chunk_id, &filtered, filter, &chunk_filter, out);
    }

    /// Finds blocks whose cached logs contradict the logs that were just fetched for a filter.
    ///
    /// This happens when a block was replaced and no reorg was reported, for example without a
    /// `WebSocket` connection. Its old logs would otherwise stay in the indexes next to the new
    /// ones.
    #[must_use]
    pub fn find_replaced_blocks(
        &self,
        filter: &LogFilter,
        fetched: &[(LogId, LogRecord)],
    ) -> BTreeSet<u64> {
        let fetched_ids: HashSet<LogId> = fetched.iter().map(|(log_id, _)| *log_id).collect();
        let block_hashes: HashMap<u64, [u8; 32]> = fetched
            .iter()
            .map(|(log_id, log_record)| (log_id.block_number, log_record.block_hash))
            .collect();

        let mut cached_ids = Vec::new();
        for chunk_id in self.get_chunk_id(filter.from_block)..=self.get_chunk_id(filter.to_block) {
            self.collect_cached_logs(chunk_id, filter, &mut cached_ids);
        }

        let mut replaced: BTreeSet<u64> = cached_ids
            .iter()
            .filter(|log_id| !fetched_ids.contains(log_id))
            .map(|log_id| log_id.block_number)
            .collect();

        for (block_number, block_hash) in block_hashes {
            if self.has_other_block(block_number, &block_hash) {
                replaced.insert(block_number);
            }
        }

        replaced
    }

    /// Returns `true` if a log is cached for this filter that these logs do not contain, although
    /// they do not show either that its block was replaced.
    #[must_use]
    pub fn has_other_logs(&self, filter: &LogFilter, logs: &[serde_json::Value]) -> bool {
        let mut cached = Vec::new();
        for chunk_id in self.get_chunk_id(filter.from_block)..=self.get_chunk_id(filter.to_block) {
            self.collect_cached_logs(chunk_id, filter, &mut cached);
        }
        if cached.is_empty() {
            return false;
        }
        let fetched: HashMap<LogId, [u8; 32]> = logs
            .iter()
            .filter_map(json_log_to_log_record)
            .map(|(log_id, log)| (log_id, log.block_hash))
            .collect();
        let replaced: HashSet<u64> = fetched
            .iter()
            .filter(|(log_id, hash)| self.has_other_block(log_id.block_number, hash))
            .map(|(log_id, _)| log_id.block_number)
            .collect();
        cached
            .iter()
            .any(|log_id| !fetched.contains_key(log_id) && !replaced.contains(&log_id.block_number))
    }

    /// Checks if a log of another block at the same height is cached.
    pub(crate) fn has_other_block(&self, block_number: u64, block_hash: &[u8; 32]) -> bool {
        self.block_index.get(&block_number).is_some_and(|log_ids| {
            log_ids.iter().any(|log_id| {
                self.log_store.get(log_id).is_some_and(|log| log.block_hash != *block_hash)
            })
        })
    }

    /// Returns the newest block that is deep enough below the tip to be served from the cache.
    #[must_use]
    pub fn safe_block(&self, current_tip: u64) -> u64 {
        current_tip.saturating_sub(self.config.safety_depth)
    }

    fn effective_to_block(&self, filter: &LogFilter, current_tip: u64) -> u64 {
        let safe_upper = self.safe_block(current_tip);
        if filter.from_block > safe_upper {
            filter.from_block.saturating_sub(1)
        } else {
            filter.to_block.min(safe_upper)
        }
    }

    /// Looks up the indexes that a filter needs in this chunk.
    ///
    /// Returns `None` if no cached log can match. An overflowed index does not know all logs, so
    /// its value is compared with the log records instead.
    fn prepare_chunk_filter(&self, chunk_id: u64, filter: &LogFilter) -> Option<ChunkFilter> {
        let mut chunk_filter = ChunkFilter::default();

        if let Some(address) = filter.address {
            if self.overflow_addresses.contains(&(chunk_id, address)) {
                chunk_filter.unindexed_address = Some(address);
            } else {
                let bitmap = self.address_index.get(&(chunk_id, address))?;
                chunk_filter.bitmaps.push(Arc::clone(&bitmap));
            }
        }

        for (position, topic) in (0u8..).zip(&filter.topics) {
            let Some(topic) = *topic else { continue };
            let i = usize::from(position);
            if self.overflow_topics.contains(&(chunk_id, position, topic)) {
                chunk_filter.unindexed_topics[i] = Some(topic);
            } else {
                let bitmap = self.topic_indexes[i].get(&(chunk_id, topic))?;
                chunk_filter.bitmaps.push(Arc::clone(&bitmap));
            }
        }

        Some(chunk_filter)
    }

    /// Adds covered blocks from the explicit coverage bitmaps for a chunk.
    ///
    /// This method uses `covered_blocks` and the `filtered_coverage` of the given keys
    /// to determine which blocks have been fetched. This enables distinguishing
    /// "no logs exist" from "not yet fetched".
    fn add_chunk_coverage(
        &self,
        chunk_id: u64,
        from_block: u64,
        effective_to_block: u64,
        coverage_keys: &[CoverageKey],
        covered_blocks_out: &mut HashSet<u64>,
    ) {
        let unfiltered = self.covered_blocks.get(&chunk_id).map(|bitmap| Arc::clone(&bitmap));
        let filtered = coverage_keys
            .iter()
            .filter_map(|key| self.filtered_coverage.get(&(*key, chunk_id)));

        // Only check blocks within the query range and chunk bounds
        let (chunk_start, chunk_end) = self.get_chunk_range(chunk_id);
        let range_start = from_block.max(chunk_start);
        let range_end = effective_to_block.min(chunk_end);

        for coverage_bitmap in unfiltered.into_iter().chain(filtered) {
            for block in range_start..=range_end {
                #[allow(clippy::cast_possible_truncation)]
                let block_offset = (block % self.config.chunk_size) as u32;
                if coverage_bitmap.contains(block_offset) {
                    covered_blocks_out.insert(block);
                }
            }
        }
    }

    fn intersect_filters_in_order(
        base: &RoaringBitmap,
        filters: &mut [Arc<RoaringBitmap>],
    ) -> RoaringBitmap {
        if filters.is_empty() {
            return base.clone();
        }
        filters.sort_by_cached_key(|bitmap| bitmap.len());

        let mut result = base.clone();
        for bm in filters.iter() {
            result &= bm.as_ref();
            if result.is_empty() {
                break;
            }
        }
        result
    }

    fn collect_matching_logs_for_chunk(
        &self,
        chunk_id: u64,
        bitmap: &RoaringBitmap,
        filter: &LogFilter,
        chunk_filter: &ChunkFilter,
        out: &mut Vec<LogId>,
    ) {
        let (chunk_start, chunk_end) = self.get_chunk_range(chunk_id);
        let first = LogId { block_number: filter.from_block.max(chunk_start), log_index: 0 };
        let last =
            LogId { block_number: filter.to_block.min(chunk_end), log_index: LogId::MAX_LOG_INDEX };
        if first.block_number > last.block_number {
            return;
        }
        let (Ok(first), Ok(last)) = (
            first.pack_with_chunk_size(self.config.chunk_size),
            last.pack_with_chunk_size(self.config.chunk_size),
        ) else {
            return;
        };

        for packed_id in bitmap.range(first..=last) {
            let log_id =
                LogId::unpack_with_chunk_and_size(packed_id, chunk_id, self.config.chunk_size);
            if self.matches_unindexed(&log_id, chunk_filter) {
                out.push(log_id);
            }
        }
    }

    /// Compares a log with the values whose index has overflowed.
    ///
    /// A log without a record counts as a match, so that the caller notices that it is missing.
    fn matches_unindexed(&self, log_id: &LogId, chunk_filter: &ChunkFilter) -> bool {
        let ChunkFilter { unindexed_address, unindexed_topics, .. } = chunk_filter;
        if unindexed_address.is_none() && unindexed_topics.iter().all(Option::is_none) {
            return true;
        }

        self.log_store.get(log_id).is_none_or(|log| {
            unindexed_address.is_none_or(|address| log.address == address) &&
                unindexed_topics
                    .iter()
                    .zip(&log.topics)
                    .all(|(wanted, topic)| wanted.is_none() || wanted == topic)
        })
    }

    /// Computes missing ranges from coverage.
    ///
    /// This function is `pub(crate)` to allow proptest to call it directly.
    pub(crate) fn compute_missing_ranges_from_coverage(
        filter: &LogFilter,
        effective_to_block: u64,
        covered_blocks: &HashSet<u64>,
    ) -> Vec<(u64, u64)> {
        let mut missing_ranges: Vec<(u64, u64)> = Vec::with_capacity(10);
        let mut extends_last = false;

        // An inclusive range also ends at `u64::MAX`, where a counter would wrap around.
        for block in filter.from_block..=filter.to_block {
            if block <= effective_to_block && covered_blocks.contains(&block) {
                extends_last = false;
                continue;
            }

            match missing_ranges.last_mut() {
                Some((_, end)) if extends_last => *end = block,
                _ => missing_ranges.push((block, block)),
            }
            extends_last = true;
        }

        missing_ranges
    }

    async fn get_exact_result(&self, filter: &LogFilter) -> Option<Vec<LogId>> {
        let (snapshot, log_ids) = self.exact_results.get(filter).await?;
        self.is_unchanged_since(snapshot).then_some(log_ids)
    }

    pub async fn cache_exact_result(&self, filter: &LogFilter, log_ids: Vec<LogId>) {
        self.cache_exact_result_since(filter, log_ids, self.snapshot()).await;
    }

    /// Same as [`Self::query_logs`], but returns the logs themselves.
    ///
    /// If a log was removed after the query found it, the whole range counts as missing, because
    /// the answer would be incomplete.
    pub async fn query_log_records(
        &self,
        filter: &LogFilter,
        current_tip: u64,
    ) -> (Vec<(LogId, Arc<LogRecord>)>, Vec<(u64, u64)>) {
        let (log_ids, missing_ranges) = self.query_logs(filter, current_tip).await;
        let records = self.get_log_records_with_ids(&log_ids);

        if records.len() < log_ids.len() {
            debug!("logs were removed during the query, treating it as a miss");
            self.exact_results.invalidate(filter).await;
            return (Vec::new(), vec![(filter.from_block, filter.to_block)]);
        }

        (records, missing_ranges)
    }

    // ===== Log Retrieval =====

    #[must_use]
    pub fn get_log_records(&self, log_ids: &[LogId]) -> Vec<Arc<LogRecord>> {
        let mut records = Vec::with_capacity(log_ids.len());

        for log_id in log_ids {
            if let Some(record_arc) = self.log_store.get(log_id) {
                records.push(Arc::clone(&record_arc));
            }
        }

        records
    }

    #[must_use]
    pub fn get_log_records_with_ids(&self, log_ids: &[LogId]) -> Vec<(LogId, Arc<LogRecord>)> {
        let mut records = Vec::with_capacity(log_ids.len());

        for log_id in log_ids {
            if let Some(record_arc) = self.log_store.get(log_id) {
                records.push((*log_id, Arc::clone(&record_arc)));
            }
        }

        records
    }
}
