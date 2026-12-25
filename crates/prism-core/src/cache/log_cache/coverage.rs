//! Coverage tracking operations for `LogCache`.
//!
//! Manages which block ranges have been successfully fetched, enabling
//! distinction between "fetched but empty" and "not yet fetched".

use super::LogCache;
use crate::cache::types::LogFilter;
use roaring::RoaringBitmap;
use std::sync::Arc;
use tracing::trace;

/// The part of a [`LogFilter`] that decides which logs of a block were fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CoverageKey {
    address: Option<[u8; 20]>,
    topics: [Option<[u8; 32]>; 4],
}

impl CoverageKey {
    fn new(filter: &LogFilter) -> Self {
        Self { address: filter.address, topics: filter.topics }
    }

    fn is_unfiltered(&self) -> bool {
        self.address.is_none() && self.topics.iter().all(Option::is_none)
    }

    /// Returns the key of every filter whose logs include all logs of `filter`: the filter
    /// itself, and each one that drops some of its conditions.
    ///
    /// The key without any condition is left out, because `covered_blocks` tracks that one.
    pub(crate) fn covering(filter: &LogFilter) -> Vec<Self> {
        let mut keys = vec![Self::new(filter)];

        if filter.address.is_some() {
            keys.push(Self { address: None, ..keys[0] });
        }
        for position in 0..filter.topics.len() {
            if filter.topics[position].is_some() {
                for i in 0..keys.len() {
                    let mut key = keys[i];
                    key.topics[position] = None;
                    keys.push(key);
                }
            }
        }

        keys.retain(|key| !key.is_unfiltered());
        keys
    }
}

impl LogCache {
    /// Marks the block range of a filter as fetched, for the logs that match the filter.
    ///
    /// Later queries can use this range if their filter is the same or narrower. A range that was
    /// fetched for one address is still missing for every other address.
    pub fn mark_filter_covered(&self, filter: &LogFilter) {
        // Not a standard field, so it is unknown whether the upstream applied it.
        if !filter.topics_anywhere.is_empty() {
            return;
        }

        let key = CoverageKey::new(filter);
        if key.is_unfiltered() {
            self.mark_range_covered(filter.from_block, filter.to_block);
            return;
        }

        for chunk_id in self.get_chunk_id(filter.from_block)..=self.get_chunk_id(filter.to_block) {
            let (chunk_start, chunk_end) = self.get_chunk_range(chunk_id);
            let range_start = filter.from_block.max(chunk_start);
            let range_end = filter.to_block.min(chunk_end);

            self.filtered_coverage.entry((key, chunk_id)).and_upsert_with(|entry| {
                let mut bitmap = entry.map_or_else(Arc::default, moka::Entry::into_value);
                let blocks: &mut RoaringBitmap = Arc::make_mut(&mut bitmap);
                for block in range_start..=range_end {
                    #[allow(clippy::cast_possible_truncation)]
                    blocks.insert((block % self.config.chunk_size) as u32);
                }
                bitmap
            });
        }
    }

    /// Removes blocks from the coverage of every filter in one chunk.
    fn clear_filtered_coverage(&self, chunk_id: u64, from_block: u64, to_block: u64) {
        for (key, _) in &self.filtered_coverage {
            if key.1 != chunk_id {
                continue;
            }
            self.filtered_coverage.entry_by_ref(&*key).and_upsert_with(|entry| {
                let mut bitmap = entry.map_or_else(Arc::default, moka::Entry::into_value);
                let blocks: &mut RoaringBitmap = Arc::make_mut(&mut bitmap);
                for block in from_block..=to_block {
                    #[allow(clippy::cast_possible_truncation)]
                    blocks.remove((block % self.config.chunk_size) as u32);
                }
                bitmap
            });
        }
    }

    /// Drops all coverage of chunks older than `chunk_id`.
    pub(crate) fn clear_coverage_before_chunk(&self, chunk_id: u64) {
        self.covered_blocks.retain(|chunk, _| *chunk >= chunk_id);
        for (key, _) in &self.filtered_coverage {
            if key.1 < chunk_id {
                self.filtered_coverage.invalidate(&*key);
            }
        }
    }

    /// Marks a block range as successfully covered (fetched without a filter, with or without
    /// logs). Use [`Self::mark_filter_covered`] for ranges fetched with an address or topics.
    ///
    /// Call this after successfully fetching logs for a range, even if the result
    /// was empty. This allows the cache to distinguish "no logs exist" from
    /// "not yet fetched", enabling proper partial cache hits.
    ///
    /// # Arguments
    /// * `from_block` - Start block of the covered range (inclusive)
    /// * `to_block` - End block of the covered range (inclusive)
    ///
    /// # Example
    /// ```ignore
    /// // After fetching logs for blocks 100-200 (even if empty):
    /// cache.mark_range_covered(100, 200);
    ///
    /// // Future queries for this range will be cache hits
    /// let (logs, missing) = cache.query_logs(&filter, tip).await;
    /// assert!(missing.is_empty()); // No missing ranges
    /// ```
    pub fn mark_range_covered(&self, from_block: u64, to_block: u64) {
        trace!(from_block = from_block, to_block = to_block, "marking range as covered");

        // Group blocks by chunk for efficient batch updates
        let start_chunk = self.get_chunk_id(from_block);
        let end_chunk = self.get_chunk_id(to_block);

        for chunk_id in start_chunk..=end_chunk {
            let (chunk_start, chunk_end) = self.get_chunk_range(chunk_id);

            // Calculate the range within this chunk
            let range_start = from_block.max(chunk_start);
            let range_end = to_block.min(chunk_end);

            let mut entry = self
                .covered_blocks
                .entry(chunk_id)
                .or_insert_with(|| Arc::new(RoaringBitmap::new()));

            let bitmap = Arc::make_mut(&mut entry);
            for block in range_start..=range_end {
                // Calculate offset within chunk (0 to chunk_size-1)
                #[allow(clippy::cast_possible_truncation)]
                let block_offset = (block % self.config.chunk_size) as u32;
                bitmap.insert(block_offset);
            }
        }
    }

    /// Checks if a specific block has been covered (successfully fetched).
    ///
    /// Returns `true` if the block was previously marked as covered via
    /// `mark_range_covered`, indicating we've fetched data for this block
    /// (whether it contained logs or not).
    ///
    /// # Arguments
    /// * `block_number` - The block number to check
    ///
    /// # Returns
    /// * `true` if the block has been covered
    /// * `false` if the block has not been fetched yet
    #[must_use]
    pub fn is_block_covered(&self, block_number: u64) -> bool {
        let chunk_id = self.get_chunk_id(block_number);
        #[allow(clippy::cast_possible_truncation)]
        let block_offset = (block_number % self.config.chunk_size) as u32;

        self.covered_blocks
            .get(&chunk_id)
            .is_some_and(|bitmap| bitmap.contains(block_offset))
    }

    /// Checks if an entire block range is covered.
    ///
    /// Returns `true` only if ALL blocks in the range have been covered.
    ///
    /// # Arguments
    /// * `from_block` - Start block (inclusive)
    /// * `to_block` - End block (inclusive)
    #[must_use]
    pub fn is_range_covered(&self, from_block: u64, to_block: u64) -> bool {
        let start_chunk = self.get_chunk_id(from_block);
        let end_chunk = self.get_chunk_id(to_block);

        for chunk_id in start_chunk..=end_chunk {
            let Some(bitmap) = self.covered_blocks.get(&chunk_id) else {
                return false;
            };

            let (chunk_start, chunk_end) = self.get_chunk_range(chunk_id);
            let range_start = from_block.max(chunk_start);
            let range_end = to_block.min(chunk_end);

            for block in range_start..=range_end {
                #[allow(clippy::cast_possible_truncation)]
                let block_offset = (block % self.config.chunk_size) as u32;
                if !bitmap.contains(block_offset) {
                    return false;
                }
            }
        }

        true
    }

    /// Clears coverage for a specific block.
    ///
    /// Called during reorg invalidation to remove coverage for blocks that
    /// may have been reorganized. After clearing, the block will appear as
    /// "not fetched" and will be re-fetched on the next query.
    ///
    /// # Arguments
    /// * `block_number` - The block number to clear coverage for
    pub fn clear_block_coverage(&self, block_number: u64) {
        let chunk_id = self.get_chunk_id(block_number);
        #[allow(clippy::cast_possible_truncation)]
        let block_offset = (block_number % self.config.chunk_size) as u32;

        self.clear_filtered_coverage(chunk_id, block_number, block_number);

        if let Some(mut bitmap) = self.covered_blocks.get_mut(&chunk_id) {
            Arc::make_mut(&mut bitmap).remove(block_offset);

            // Clean up empty bitmaps to prevent memory leaks
            if bitmap.is_empty() {
                drop(bitmap);
                self.covered_blocks.remove(&chunk_id);
            }
        }
    }

    /// Clears coverage for a block range.
    ///
    /// Useful for bulk invalidation during reorgs that affect multiple blocks.
    ///
    /// # Arguments
    /// * `from_block` - Start block (inclusive)
    /// * `to_block` - End block (inclusive)
    pub fn clear_range_coverage(&self, from_block: u64, to_block: u64) {
        trace!(from_block = from_block, to_block = to_block, "clearing range coverage");

        let start_chunk = self.get_chunk_id(from_block);
        let end_chunk = self.get_chunk_id(to_block);

        for chunk_id in start_chunk..=end_chunk {
            let (chunk_start, chunk_end) = self.get_chunk_range(chunk_id);
            let range_start = from_block.max(chunk_start);
            let range_end = to_block.min(chunk_end);

            self.clear_filtered_coverage(chunk_id, range_start, range_end);

            if let Some(mut bitmap) = self.covered_blocks.get_mut(&chunk_id) {
                let bm = Arc::make_mut(&mut bitmap);
                for block in range_start..=range_end {
                    #[allow(clippy::cast_possible_truncation)]
                    let block_offset = (block % self.config.chunk_size) as u32;
                    bm.remove(block_offset);
                }

                // Clean up empty bitmaps
                if bitmap.is_empty() {
                    drop(bitmap);
                    self.covered_blocks.remove(&chunk_id);
                }
            }
        }
    }

    /// Returns the number of covered blocks (for stats/debugging).
    #[must_use]
    pub fn covered_block_count(&self) -> u64 {
        self.covered_blocks.iter().map(|entry| entry.value().len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_covering_returns_the_filter_and_every_broader_one() {
        let (address, topic0, topic2) = ([1u8; 20], [2u8; 32], [3u8; 32]);
        let filter = LogFilter::new(1, 2)
            .with_address(address)
            .with_topic(0, topic0)
            .with_topic(2, topic2);

        let keys = CoverageKey::covering(&filter);

        // Each of the three conditions kept or dropped, without the key that has none.
        let mut expected = Vec::new();
        for address in [Some(address), None] {
            for first in [Some(topic0), None] {
                for third in [Some(topic2), None] {
                    expected.push(CoverageKey { address, topics: [first, None, third, None] });
                }
            }
        }
        expected.retain(|key| !key.is_unfiltered());
        assert_eq!(keys.len(), 7);
        assert!(expected.iter().all(|key| keys.contains(key)));

        assert!(CoverageKey::covering(&LogFilter::new(1, 2)).is_empty());
    }
}
