//! Keeps data that was read or fetched before an invalidation from being stored after it.
//!
//! A log query and an upstream request take a while. If blocks are invalidated or pruned in the
//! meantime, storing the outcome would mark a range as complete although its logs are gone.

use super::LogCache;
use crate::cache::types::{LogFilter, LogId};
use std::sync::atomic::{AtomicU64, Ordering};

/// Marks a point in time. See [`LogCache::snapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheSnapshot(u64);

/// Counts invalidations and tells whether one is running.
#[derive(Debug, Default)]
pub(crate) struct Invalidations {
    /// Changes when an invalidation starts and when it ends.
    generation: u64,
    running: usize,
}

/// Marks an invalidation as running until it is dropped.
pub(crate) struct InvalidationGuard<'a>(&'a LogCache);

impl Drop for InvalidationGuard<'_> {
    fn drop(&mut self) {
        let mut invalidations = self.0.invalidations.lock();
        invalidations.generation += 1;
        invalidations.running -= 1;
    }
}

/// Answers of the log cache to `eth_getLogs` requests, one count per request.
#[derive(Debug, Default)]
pub(crate) struct LookupCounters {
    pub(crate) hits: AtomicU64,
    pub(crate) partial_hits: AtomicU64,
    pub(crate) misses: AtomicU64,
}

impl LogCache {
    /// Has to be held while logs or coverage are removed.
    pub(crate) fn begin_invalidation(&self) -> InvalidationGuard<'_> {
        let mut invalidations = self.invalidations.lock();
        invalidations.generation += 1;
        invalidations.running += 1;
        InvalidationGuard(self)
    }

    /// Returns a snapshot to take before logs are fetched. The functions that store the outcome
    /// ignore it if anything was invalidated since then.
    #[must_use]
    pub fn snapshot(&self) -> CacheSnapshot {
        CacheSnapshot(self.invalidations.lock().generation)
    }

    /// Checks that nothing was invalidated since the snapshot was taken.
    #[must_use]
    pub fn is_unchanged_since(&self, snapshot: CacheSnapshot) -> bool {
        let invalidations = self.invalidations.lock();
        invalidations.running == 0 && invalidations.generation == snapshot.0
    }

    /// Invalidates blocks and returns a new snapshot, or `None` if there was another invalidation
    /// since the given one.
    pub fn invalidate_blocks_since(
        &self,
        snapshot: CacheSnapshot,
        blocks: impl IntoIterator<Item = u64>,
    ) -> Option<CacheSnapshot> {
        let guard = self.begin_invalidation();
        let started = self.snapshot();
        for block_number in blocks {
            self.remove_block(block_number);
        }
        drop(guard);

        // The guard changes the generation once at the start and once at the end.
        let finished = CacheSnapshot(started.0 + 1);
        (started.0 == snapshot.0 + 1 && self.is_unchanged_since(finished)).then_some(finished)
    }

    /// Same as [`Self::mark_filter_covered`], unless anything was invalidated since the snapshot.
    pub fn mark_filter_covered_since(&self, filter: &LogFilter, snapshot: CacheSnapshot) {
        // Holding the lock keeps an invalidation from starting in between.
        let invalidations = self.invalidations.lock();
        if invalidations.running == 0 && invalidations.generation == snapshot.0 {
            self.mark_filter_covered(filter);
        }
    }

    /// Stores the complete result of a filter that was collected since the snapshot.
    ///
    /// It is only used while nothing else is invalidated.
    pub async fn cache_exact_result_since(
        &self,
        filter: &LogFilter,
        log_ids: Vec<LogId>,
        snapshot: CacheSnapshot,
    ) {
        if !self.is_unchanged_since(snapshot) {
            return;
        }
        self.exact_results.insert(filter.clone(), (snapshot, log_ids)).await;
        // Mark stats as dirty (exact_result_count changes)
        self.stats_dirty.store(true, Ordering::Relaxed);
    }

    /// Counts a request that was answered from the cache alone.
    pub fn record_hit(&self) {
        self.lookups.hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a request that was answered from the cache and an upstream.
    pub fn record_partial_hit(&self) {
        self.lookups.partial_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a request that was answered by an upstream alone.
    pub fn record_miss(&self) {
        self.lookups.misses.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{log_cache::LogCacheConfig, types::LogRecord};

    fn create_cache() -> LogCache {
        let config = LogCacheConfig { safety_depth: 0, ..Default::default() };
        LogCache::new(&config).expect("valid test config")
    }

    async fn insert_log(cache: &LogCache, block_number: u64) -> LogId {
        let log_id = LogId::new(block_number, 0);
        let record = LogRecord::new([1; 20], [None; 4], vec![], [2; 32], [3; 32], 0, false);
        cache.insert_logs_bulk_no_stats(vec![(log_id, record)]).await;
        log_id
    }

    #[tokio::test]
    async fn test_coverage_is_not_marked_after_an_invalidation() {
        let filter = LogFilter::new(100, 109);

        let cache = create_cache();
        let snapshot = cache.snapshot();
        insert_log(&cache, 105).await;
        cache.prune_old_chunks(100_000, 1000).await;
        cache.mark_filter_covered_since(&filter, snapshot);
        assert_eq!(cache.query_logs(&filter, 100_000).await, (vec![], vec![(100, 109)]));

        // The same while an invalidation is still running
        let guard = cache.begin_invalidation();
        cache.mark_filter_covered_since(&filter, cache.snapshot());
        assert!(!cache.is_range_covered(100, 109));
        drop(guard);

        cache.mark_filter_covered_since(&filter, cache.snapshot());
        assert!(cache.is_range_covered(100, 109));
    }

    #[tokio::test]
    async fn test_outdated_exact_result_is_not_used() {
        let cache = create_cache();
        let filter = LogFilter::new(100, 109);
        let log_id = insert_log(&cache, 105).await;

        let snapshot = cache.snapshot();
        cache.invalidate_block(105);
        cache.cache_exact_result_since(&filter, vec![log_id], snapshot).await;
        assert_eq!(cache.query_logs(&filter, 1000).await, (vec![], vec![(100, 109)]));

        // Stored after the check, but before the invalidation removed the other results
        cache.exact_results.insert(filter.clone(), (snapshot, vec![log_id])).await;
        assert_eq!(cache.query_logs(&filter, 1000).await, (vec![], vec![(100, 109)]));
    }

    #[tokio::test]
    async fn test_removed_logs_turn_a_hit_into_a_miss() {
        let cache = create_cache();
        let filter = LogFilter::new(100, 109);
        let log_id = insert_log(&cache, 105).await;
        insert_log(&cache, 106).await;
        cache.mark_filter_covered(&filter);

        let (records, missing) = cache.query_log_records(&filter, 1000).await;
        assert_eq!((records.len(), missing), (2, vec![]));

        // As if the log had been removed after the query found it
        cache.log_store.remove(&log_id);
        let (records, missing) = cache.query_log_records(&filter, 1000).await;
        assert_eq!((records.len(), missing), (0, vec![(100, 109)]));
    }

    #[test]
    fn test_own_invalidation_renews_the_snapshot() {
        let cache = create_cache();
        cache.mark_range_covered(100, 109);

        let snapshot = cache.snapshot();
        let renewed = cache.invalidate_blocks_since(snapshot, [101, 102]).expect("no other change");
        assert!(cache.is_unchanged_since(renewed));
        assert!(!cache.is_block_covered(101) && !cache.is_block_covered(102));
        assert!(cache.is_block_covered(103));

        assert_eq!(cache.invalidate_blocks_since(snapshot, [103]), None);
        assert!(!cache.is_block_covered(103), "the blocks are invalidated in any case");

        let _other = cache.begin_invalidation();
        assert_eq!(cache.invalidate_blocks_since(cache.snapshot(), [104]), None);
    }
}
