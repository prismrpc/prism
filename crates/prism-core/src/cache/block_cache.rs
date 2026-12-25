use crate::cache::types::{BlockBody, BlockHeader, CacheStats};
use ahash::RandomState;
use dashmap::DashMap;
use lru::LruCache;
use std::{
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};
use thiserror::Error;
use tokio::sync::RwLock;
use tracing::{info, trace};

/// Errors that can occur during block cache operations.
#[derive(Debug, Error)]
pub enum BlockCacheError {
    /// Invalid configuration parameter.
    #[error("Invalid cache configuration: {0}")]
    InvalidConfig(String),
}

/// Configuration for block cache sizing and behavior.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct BlockCacheConfig {
    /// Number of recent blocks kept in the hot window ring buffer
    pub hot_window_size: usize,
    pub max_headers: usize,
    pub max_bodies: usize,
    /// Blocks within this depth of chain tip are considered unsafe and may be invalidated
    pub safety_depth: u64,
}

impl Default for BlockCacheConfig {
    fn default() -> Self {
        Self { hot_window_size: 200, max_headers: 10000, max_bodies: 10000, safety_depth: 12 }
    }
}

/// Two-tier block cache with hot window for recent blocks and LRU for historical data.
///
/// Recent blocks are stored in a lock-free hot window (circular buffer) for O(1) access.
/// Older blocks fall back to `DashMap` lookups. All public methods are thread-safe.
pub struct BlockCache {
    _config: BlockCacheConfig,

    headers_by_hash: DashMap<[u8; 32], Arc<BlockHeader>, RandomState>,
    headers_by_number: DashMap<u64, [u8; 32], RandomState>,
    /// Decides which header is evicted. The maps above change only while its lock is held.
    header_lru: Arc<RwLock<LruCache<[u8; 32], Arc<BlockHeader>>>>,

    bodies_by_hash: DashMap<[u8; 32], Arc<BlockBody>, RandomState>,
    /// Decides which body is evicted, like `header_lru`
    body_lru: Arc<RwLock<LruCache<[u8; 32], Arc<BlockBody>>>>,

    hot_window: Arc<RwLock<HotWindow>>,

    stats: Arc<RwLock<CacheStats>>,
    stats_dirty: AtomicBool,

    /// Atomic hit counter for lock-free metrics
    hits: AtomicU64,
    /// Atomic miss counter for lock-free metrics
    misses: AtomicU64,
}

/// Circular buffer for recent blocks with O(1) insert/lookup.
///
/// Uses modulo arithmetic to wrap around fixed-size vectors, avoiding
/// expensive shifting operations when the window advances.
/// Stores Arc types to enable zero-copy reads via cheap Arc cloning.
///
/// # Example
/// For a window of size 5 containing blocks 1001-1005, looking up block 1003:
/// - offset = 1003 - 1001 = 2
/// - index = (`start_index` + 2) % 5
struct HotWindow {
    size: usize,
    start_block: u64,
    start_index: usize,
    headers: Vec<Option<Arc<BlockHeader>>>,
    bodies: Vec<Option<Arc<BlockBody>>>,
}

impl HotWindow {
    fn new(size: usize) -> Self {
        Self {
            size,
            start_block: 0,
            start_index: 0,
            headers: vec![None; size],
            bodies: vec![None; size],
        }
    }

    /// Inserts a block, automatically advancing the window if needed.
    /// Blocks older than the current window are silently ignored. Without a body, the slot keeps
    /// the body it has if that belongs to the same block.
    ///
    /// Handles usize overflow on 32-bit systems: if the block offset exceeds `usize::MAX`,
    /// the window is cleared and repositioned to accommodate the new block.
    fn insert(
        &mut self,
        block_number: u64,
        header: Arc<BlockHeader>,
        body: Option<Arc<BlockBody>>,
    ) {
        if block_number < self.start_block {
            return;
        }

        let offset_u64 = block_number.saturating_sub(self.start_block);

        let Ok(offset) = usize::try_from(offset_u64) else {
            tracing::warn!(
                block_number = block_number,
                start_block = self.start_block,
                "block offset exceeds usize, repositioning window"
            );
            for slot in &mut self.headers {
                *slot = None;
            }
            for slot in &mut self.bodies {
                *slot = None;
            }
            self.start_index = 0;
            self.start_block = block_number.saturating_sub(self.size as u64 - 1);
            let index = self.size - 1;
            self.headers[index] = Some(header);
            self.bodies[index] = body;
            return;
        };

        if offset >= self.size {
            let advance = offset.saturating_sub(self.size).saturating_add(1);
            self.advance_window(advance, Some(block_number));
        }

        let offset = block_number.saturating_sub(self.start_block);
        let Some(offset) = usize::try_from(offset).ok().filter(|&o| o < self.size) else {
            return;
        };
        let index = (self.start_index + offset) % self.size;
        self.bodies[index] =
            body.or_else(|| self.bodies[index].take().filter(|body| body.hash == header.hash));
        self.headers[index] = Some(header);
    }

    /// Advances the window by clearing old entries.
    ///
    /// For small advances (< size): O(advance) complexity, clears entries one by one.
    /// For large advances (>= size): O(size) complexity, clears all entries and repositions.
    ///
    /// # Arguments
    /// * `advance` - Number of blocks to advance
    /// * `target_block` - Optional target block that must fit in window after advance. Required for
    ///   large advances to position window correctly.
    fn advance_window(&mut self, advance: usize, target_block: Option<u64>) {
        if advance == 0 {
            return;
        }

        if advance >= self.size {
            // Large jump: clear everything and reposition window for target block
            for slot in &mut self.headers {
                *slot = None;
            }
            for slot in &mut self.bodies {
                *slot = None;
            }
            self.start_index = 0;

            // Position window so target_block is at the last slot (offset = size - 1)
            if let Some(target) = target_block {
                self.start_block = target.saturating_sub(self.size as u64 - 1);
            } else {
                // Fallback: just advance by the requested amount
                self.start_block = self.start_block.saturating_add(advance as u64);
            }
        } else {
            // Small advance: clear only the entries we're evicting
            for i in 0..advance {
                let clear_index = (self.start_index + i) % self.size;
                self.headers[clear_index] = None;
                self.bodies[clear_index] = None;
            }
            self.start_index = (self.start_index + advance) % self.size;
            self.start_block = self.start_block.saturating_add(advance as u64);
        }
    }

    fn get_header(&self, block_number: u64) -> Option<Arc<BlockHeader>> {
        if block_number < self.start_block {
            return None;
        }

        let offset = block_number.saturating_sub(self.start_block);
        let offset = usize::try_from(offset).ok()?;
        if offset >= self.size {
            return None;
        }

        let index = (self.start_index + offset) % self.size;
        self.headers[index].as_ref().map(Arc::clone)
    }

    fn get_body(&self, block_number: u64) -> Option<Arc<BlockBody>> {
        if block_number < self.start_block {
            return None;
        }

        let offset = block_number.saturating_sub(self.start_block);
        let offset = usize::try_from(offset).ok()?;
        if offset >= self.size {
            return None;
        }

        let index = (self.start_index + offset) % self.size;
        self.bodies[index].as_ref().map(Arc::clone)
    }

    fn contains_block(&self, block_number: u64) -> bool {
        if block_number < self.start_block {
            return false;
        }

        let offset = block_number.saturating_sub(self.start_block);
        let Some(offset) = usize::try_from(offset).ok() else {
            return false;
        };
        if offset >= self.size {
            return false;
        }

        let index = (self.start_index + offset) % self.size;
        self.headers[index].is_some()
    }
}

impl BlockCache {
    /// Creates a new block cache with the given configuration.
    ///
    /// # Errors
    ///
    /// Returns `BlockCacheError::InvalidConfig` if `max_headers`, `max_bodies`, or
    /// `hot_window_size` is zero.
    pub fn new(config: &BlockCacheConfig) -> Result<Self, BlockCacheError> {
        if config.hot_window_size == 0 {
            return Err(BlockCacheError::InvalidConfig(
                "hot_window_size must be non-zero".to_string(),
            ));
        }

        let max_headers = NonZeroUsize::new(config.max_headers).ok_or_else(|| {
            BlockCacheError::InvalidConfig("max_headers must be non-zero".to_string())
        })?;

        let max_bodies = NonZeroUsize::new(config.max_bodies).ok_or_else(|| {
            BlockCacheError::InvalidConfig("max_bodies must be non-zero".to_string())
        })?;

        Ok(Self {
            _config: config.clone(),
            headers_by_hash: DashMap::with_hasher(RandomState::new()),
            headers_by_number: DashMap::with_hasher(RandomState::new()),
            header_lru: Arc::new(RwLock::new(LruCache::new(max_headers))),
            bodies_by_hash: DashMap::with_hasher(RandomState::new()),
            body_lru: Arc::new(RwLock::new(LruCache::new(max_bodies))),
            hot_window: Arc::new(RwLock::new(HotWindow::new(config.hot_window_size))),
            stats: Arc::new(RwLock::new(CacheStats::default())),
            stats_dirty: std::sync::atomic::AtomicBool::new(false),
            hits: std::sync::atomic::AtomicU64::new(0),
            misses: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Inserts the header of a block of the canonical chain.
    ///
    /// The block is answered from the cache once its body is there too, see
    /// [`insert_body`](Self::insert_body).
    pub async fn insert_header(&self, header: BlockHeader) {
        trace!(block = header.number, hash = ?header.hash, "inserting header");
        self.store_header(Arc::new(header), None, true).await;
    }

    /// Inserts a block body.
    ///
    /// It becomes part of the hot window if the window holds the header of the same block.
    pub async fn insert_body(&self, body: BlockBody) {
        trace!(hash = ?body.hash, tx_count = body.transactions.len(), "inserting body");

        let body = Arc::new(body);
        self.store_body(Arc::clone(&body)).await;

        if let Some(header) = self.get_header_by_hash(&body.hash) {
            let mut hot_window = self.hot_window.write().await;
            if hot_window.get_header(header.number).is_some_and(|h| h.hash == body.hash) {
                hot_window.insert(header.number, header, Some(body));
            }
        }
    }

    /// Inserts a complete block.
    ///
    /// Pass `canonical = true` only if the provider returned the block for its number. A block
    /// that was requested by hash can belong to an abandoned fork. It is then found by its hash,
    /// but not by its number, until a block above it proves that it is part of the chain: the
    /// parent of a canonical block is canonical too.
    pub async fn insert_block(&self, header: BlockHeader, body: BlockBody, canonical: bool) {
        trace!(block = header.number, hash = ?header.hash, canonical, "inserting block");
        let body = Arc::new(body);
        self.store_body(Arc::clone(&body)).await;
        self.store_header(Arc::new(header), Some(body), canonical).await;
    }

    async fn store_header(
        &self,
        header: Arc<BlockHeader>,
        body: Option<Arc<BlockBody>>,
        canonical: bool,
    ) {
        let mut canonical_blocks = Vec::new();
        {
            let mut lru = self.header_lru.write().await;
            self.headers_by_hash.insert(header.hash, Arc::clone(&header));
            if canonical || self.has_canonical_child(&header) {
                self.headers_by_number.insert(header.number, header.hash);
                let ancestors = self.link_ancestors(&header);
                canonical_blocks.push((Arc::clone(&header), body));
                canonical_blocks.extend(ancestors.into_iter().map(|ancestor| {
                    let body = self.bodies_by_hash.get(&ancestor.hash).map(|b| Arc::clone(&b));
                    (ancestor, body)
                }));
            }
            if let Some((hash, evicted)) = lru.push(header.hash, Arc::clone(&header)) {
                if hash != header.hash {
                    self.headers_by_hash.remove(&hash);
                    self.headers_by_number.remove_if(&evicted.number, |_, h| *h == hash);
                }
            }
        }

        if !canonical_blocks.is_empty() {
            let mut hot_window = self.hot_window.write().await;
            for (header, body) in canonical_blocks {
                hot_window.insert(header.number, header, body);
            }
        }
        self.stats_dirty.store(true, Ordering::Relaxed);
    }

    /// Checks whether the cached canonical block of the next height names this block as its parent.
    fn has_canonical_child(&self, header: &BlockHeader) -> bool {
        let child_hash = header
            .number
            .checked_add(1)
            .and_then(|number| self.headers_by_number.get(&number).map(|hash| *hash));
        child_hash
            .and_then(|hash| self.get_header_by_hash(&hash))
            .is_some_and(|child| child.parent_hash == header.hash)
    }

    /// Maps the numbers of the cached ancestors of a canonical block to their hashes.
    ///
    /// Stops at the first ancestor that is not cached or already mapped, and returns the others.
    fn link_ancestors(&self, header: &BlockHeader) -> Vec<Arc<BlockHeader>> {
        let mut linked = Vec::new();
        let (mut number, mut hash) = (header.number, header.parent_hash);
        while let Some(parent) = self.get_header_by_hash(&hash) {
            let is_mapped = self.headers_by_number.get(&parent.number).is_some_and(|h| *h == hash);
            if is_mapped || parent.number.checked_add(1) != Some(number) {
                break;
            }
            self.headers_by_number.insert(parent.number, hash);
            (number, hash) = (parent.number, parent.parent_hash);
            linked.push(parent);
        }
        linked
    }

    async fn store_body(&self, body: Arc<BlockBody>) {
        let mut lru = self.body_lru.write().await;
        self.bodies_by_hash.insert(body.hash, Arc::clone(&body));
        let hash = body.hash;
        if let Some((evicted, _)) = lru.push(hash, body) {
            if evicted != hash {
                self.bodies_by_hash.remove(&evicted);
            }
        }
        self.stats_dirty.store(true, Ordering::Relaxed);
    }

    /// Retrieves a block header by number, checking hot window first for recent blocks.
    /// Falls back to `DashMap` on lock contention or cache miss.
    #[must_use]
    pub fn get_header_by_number(&self, block_number: u64) -> Option<Arc<BlockHeader>> {
        if let Ok(hot_window) = self.hot_window.try_read() {
            if let Some(header) = hot_window.get_header(block_number) {
                return Some(header);
            }
        }

        if let Some(hash) = self.headers_by_number.get(&block_number) {
            if let Some(header_arc) = self.headers_by_hash.get(&*hash) {
                return Some(Arc::clone(&header_arc));
            }
        }

        None
    }

    #[must_use]
    pub fn get_header_by_hash(&self, block_hash: &[u8; 32]) -> Option<Arc<BlockHeader>> {
        self.headers_by_hash.get(block_hash).map(|h| Arc::clone(&h))
    }

    #[must_use]
    pub fn get_body_by_hash(&self, block_hash: &[u8; 32]) -> Option<Arc<BlockBody>> {
        let header_number = self.get_header_by_hash(block_hash).map(|h| h.number);

        if let Some(number) = header_number {
            if let Ok(hot_window) = self.hot_window.try_read() {
                // The window holds the canonical block of that height, which can be another one
                if let Some(body) = hot_window.get_body(number).filter(|b| b.hash == *block_hash) {
                    return Some(body);
                }
            }
        }

        self.bodies_by_hash.get(block_hash).map(|b| Arc::clone(&b))
    }

    #[must_use]
    pub fn get_block_by_number(
        &self,
        block_number: u64,
    ) -> Option<(Arc<BlockHeader>, Arc<BlockBody>)> {
        let header = self.get_header_by_number(block_number);
        let body = header.as_ref().and_then(|h| self.get_body_by_hash(&h.hash));

        if let (Some(h), Some(b)) = (header, body) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some((h, b))
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    #[must_use]
    pub fn get_block_by_hash(
        &self,
        block_hash: &[u8; 32],
    ) -> Option<(Arc<BlockHeader>, Arc<BlockBody>)> {
        let header = self.get_header_by_hash(block_hash);
        let body = header.as_ref().and_then(|_| self.get_body_by_hash(block_hash));

        if let (Some(h), Some(b)) = (header, body) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some((h, b))
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    /// Removes a block from all caches, typically called during chain reorganizations.
    pub async fn invalidate_block(&self, block_number: u64) {
        info!(block = block_number, "invalidating block");

        let mut header_lru = self.header_lru.write().await;
        if let Some((_, hash)) = self.headers_by_number.remove(&block_number) {
            self.headers_by_hash.remove(&hash);
            header_lru.pop(&hash);
            drop(header_lru);

            let mut body_lru = self.body_lru.write().await;
            self.bodies_by_hash.remove(&hash);
            body_lru.pop(&hash);
        } else {
            drop(header_lru);
        }

        {
            let mut hot_window = self.hot_window.write().await;
            if hot_window.contains_block(block_number) {
                let offset = block_number.saturating_sub(hot_window.start_block);
                let offset = usize::try_from(offset).unwrap_or(0);
                if offset < hot_window.size {
                    let index = (hot_window.start_index + offset) % hot_window.size;
                    hot_window.headers[index] = None;
                    hot_window.bodies[index] = None;
                }
            }
        }

        self.stats_dirty.store(true, Ordering::Relaxed);
    }

    /// Clears all cached data. Used when switching authentication contexts.
    pub async fn clear_cache(&self) {
        info!("clearing block cache");

        self.headers_by_number.clear();
        self.headers_by_hash.clear();
        self.bodies_by_hash.clear();

        {
            let mut header_lru = self.header_lru.write().await;
            header_lru.clear();
        }
        {
            let mut body_lru = self.body_lru.write().await;
            body_lru.clear();
        }

        {
            let mut hot_window = self.hot_window.write().await;
            hot_window.headers.fill(None);
            hot_window.bodies.fill(None);
            hot_window.start_block = 0;
            hot_window.start_index = 0;
        }

        self.stats_dirty.store(true, Ordering::Relaxed);
    }

    /// Pre-populates the cache with a range of blocks, useful during startup.
    pub async fn warm_recent(
        &self,
        from_block: u64,
        to_block: u64,
        blocks: Vec<(BlockHeader, BlockBody)>,
    ) {
        info!(from_block = from_block, to_block = to_block, "warming block cache");
        for (header, body) in blocks {
            self.insert_block(header, body, true).await;
        }
    }

    pub async fn get_stats(&self) -> CacheStats {
        // Fast path: check dirty flag with cheap load operation first
        // Only use swap (expensive read-modify-write) if actually dirty
        if self.stats_dirty.load(Ordering::Relaxed) &&
            self.stats_dirty.swap(false, Ordering::Relaxed)
        {
            self.compute_stats_internal().await;
        }
        self.stats.read().await.clone()
    }

    async fn compute_stats_internal(&self) {
        let header_cache_size = self.headers_by_hash.len();
        let body_cache_size = self.bodies_by_hash.len();

        let hot_window_size = {
            let hot_window = self.hot_window.read().await;
            hot_window.headers.iter().filter(|h| h.is_some()).count()
        };

        let mut stats = self.stats.write().await;
        stats.header_cache_size = header_cache_size;
        stats.body_cache_size = body_cache_size;
        stats.hot_window_size = hot_window_size;
        stats.block_cache_hits = self.hits.load(Ordering::Relaxed);
        stats.block_cache_misses = self.misses.load(Ordering::Relaxed);
    }

    /// Returns the current hit count for this cache.
    #[must_use]
    pub fn hit_count(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// Returns the current miss count for this cache.
    #[must_use]
    pub fn miss_count(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
mod tests {
    use super::*;

    fn create_test_header(number: u64, hash_byte: u8) -> BlockHeader {
        BlockHeader {
            hash: [hash_byte; 32],
            number,
            parent_hash: [hash_byte.wrapping_sub(1); 32],
            timestamp: 1_234_567_890 + number,
            gas_limit: 30_000_000,
            gas_used: 15_000_000,
            miner: [0u8; 20],
            extra_data: Arc::new(vec![]),
            logs_bloom: Arc::new(vec![0u8; 256]),
            transactions_root: [0u8; 32],
            state_root: [0u8; 32],
            receipts_root: [0u8; 32],
            ..Default::default()
        }
    }

    fn create_test_body(hash_byte: u8, tx_count: usize) -> BlockBody {
        BlockBody {
            hash: [hash_byte; 32],
            transactions: (0..tx_count).map(|i| [i as u8; 32]).collect(),
        }
    }

    #[test]
    fn test_config_zero_hot_window_size_rejected() {
        let config = BlockCacheConfig { hot_window_size: 0, ..Default::default() };
        let result = BlockCache::new(&config);
        assert!(matches!(result, Err(BlockCacheError::InvalidConfig(_))));
    }

    #[test]
    fn test_config_zero_max_headers_rejected() {
        let config = BlockCacheConfig { max_headers: 0, ..Default::default() };
        let result = BlockCache::new(&config);
        assert!(matches!(result, Err(BlockCacheError::InvalidConfig(_))));
    }

    #[test]
    fn test_config_zero_max_bodies_rejected() {
        let config = BlockCacheConfig { max_bodies: 0, ..Default::default() };
        let result = BlockCache::new(&config);
        assert!(matches!(result, Err(BlockCacheError::InvalidConfig(_))));
    }

    #[test]
    fn test_config_valid_creates_cache() {
        let config = BlockCacheConfig::default();
        let cache = BlockCache::new(&config);
        assert!(cache.is_ok());
    }

    #[test]
    fn test_hot_window_basic_insert_and_get() {
        let mut hw = HotWindow::new(5);
        let header = Arc::new(create_test_header(100, 1));
        let body = Arc::new(create_test_body(1, 2));

        hw.insert(100, header.clone(), Some(body.clone()));

        assert!(hw.contains_block(100));
        assert_eq!(hw.get_header(100).unwrap().number, 100);
        assert_eq!(hw.get_body(100).unwrap().transactions.len(), 2);
    }

    #[test]
    fn test_hot_window_wraparound() {
        // Visual: After filling size 5, inserting block 5 overwrites slot 0
        let mut hw = HotWindow::new(5);

        // Insert blocks 0-4
        for i in 0..5 {
            let header = Arc::new(create_test_header(i, i as u8));
            let body = Arc::new(create_test_body(i as u8, 1));
            hw.insert(i, header, Some(body));
        }

        // All should be present
        for i in 0..5 {
            assert!(hw.contains_block(i), "Block {i} should exist");
        }

        // Insert block 5 - this should evict block 0
        let header = Arc::new(create_test_header(5, 5));
        let body = Arc::new(create_test_body(5, 1));
        hw.insert(5, header, Some(body));

        // Block 0 should be gone, blocks 1-5 should exist
        assert!(!hw.contains_block(0), "Block 0 should be evicted");
        for i in 1..=5 {
            assert!(hw.contains_block(i), "Block {i} should still exist");
        }
    }

    #[test]
    fn test_hot_window_large_jump_clears_all() {
        let mut hw = HotWindow::new(5);

        // Insert blocks 0-4
        for i in 0..5 {
            let header = Arc::new(create_test_header(i, i as u8));
            let body = Arc::new(create_test_body(i as u8, 1));
            hw.insert(i, header, Some(body));
        }

        // Large jump: insert block 1000
        let header = Arc::new(create_test_header(1000, 100));
        let body = Arc::new(create_test_body(100, 1));
        hw.insert(1000, header, Some(body));

        // Old blocks should all be gone
        for i in 0..5 {
            assert!(!hw.contains_block(i), "Block {i} should be cleared after large jump");
        }

        // New block should exist and be accessible
        assert!(hw.contains_block(1000));
        // Window should allow blocks in the expected range after large jump
        // Testing behavioral contract: recent blocks within window size should be accessible
        // Block 1000 is in window, blocks just before it (within window) should also be valid
        // positions
        for expected_accessible in 996..=1000 {
            // Only block 1000 was actually inserted, others are None but within valid range
            if expected_accessible == 1000 {
                assert!(
                    hw.get_header(expected_accessible).is_some(),
                    "Block {expected_accessible} should be accessible"
                );
            }
        }
        // Blocks before the window range should not be accessible
        assert!(
            !hw.contains_block(995),
            "Block 995 should be outside window range after large jump"
        );
    }

    #[test]
    fn test_hot_window_old_block_ignored() {
        let mut hw = HotWindow::new(5);

        // Start with blocks 100-104
        for i in 100..105 {
            let header = Arc::new(create_test_header(i, i as u8));
            let body = Arc::new(create_test_body(i as u8, 1));
            hw.insert(i, header, Some(body));
        }

        // Try to insert old block 50 - should be silently ignored
        let header = Arc::new(create_test_header(50, 50));
        let body = Arc::new(create_test_body(50, 1));
        hw.insert(50, header, Some(body));

        // Block 50 should not exist
        assert!(!hw.contains_block(50));
        // Original blocks should still be there
        for i in 100..105 {
            assert!(hw.contains_block(i), "Block {i} should still exist");
        }
    }

    #[test]
    fn test_hot_window_out_of_range_lookup_returns_none() {
        let hw = HotWindow::new(5);

        // Empty window - any lookup should return None
        assert!(hw.get_header(100).is_none());
        assert!(hw.get_body(100).is_none());
        assert!(!hw.contains_block(100));
    }

    #[test]
    fn test_hot_window_advance_window_zero_is_noop() {
        let mut hw = HotWindow::new(5);
        let header = Arc::new(create_test_header(100, 1));
        let body = Arc::new(create_test_body(1, 1));
        hw.insert(100, header.clone(), Some(body));

        // Advancing by 0 should be a no-op - block should still be accessible
        hw.advance_window(0, None);

        // Behavioral assertion: block remains accessible after no-op advance
        assert!(hw.contains_block(100), "Block should still be accessible after zero advance");
        assert!(
            hw.get_header(100).is_some(),
            "Header should still be retrievable after zero advance"
        );
        // Verify it's the same header (content check, not internal state check)
        assert_eq!(
            hw.get_header(100).unwrap().number,
            header.number,
            "Retrieved header should match original"
        );
    }

    #[test]
    fn test_hot_window_modulo_index_calculation() {
        // Test the index calculation from the docstring example
        let mut hw = HotWindow::new(5);

        // After inserting block 1005, window should be:
        // start_block = 1001, start_index = some value
        // Block 1003: offset = 1003 - 1001 = 2
        // index = (start_index + 2) % 5

        for i in 1001..=1005 {
            let header = Arc::new(create_test_header(i, i as u8));
            let body = Arc::new(create_test_body(i as u8, 1));
            hw.insert(i, header, Some(body));
        }

        // Verify all blocks in window are accessible
        for i in 1001..=1005 {
            assert!(hw.contains_block(i), "Block {i} should be in window");
            let header = hw.get_header(i).expect("header should exist");
            assert_eq!(header.number, i);
        }
    }

    #[tokio::test]
    async fn test_block_cache_basic_operations() {
        let config = BlockCacheConfig::default();
        let cache = BlockCache::new(&config).expect("valid config");

        let header = BlockHeader {
            hash: [1u8; 32],
            number: 1000,
            parent_hash: [2u8; 32],
            timestamp: 1_234_567_890,
            gas_limit: 30_000_000,
            gas_used: 15_000_000,
            miner: [3u8; 20],
            extra_data: Arc::new(vec![1, 2, 3]),
            logs_bloom: Arc::new(vec![0u8; 256]),
            transactions_root: [4u8; 32],
            state_root: [5u8; 32],
            receipts_root: [6u8; 32],
            ..Default::default()
        };

        let body = BlockBody { hash: [1u8; 32], transactions: vec![[7u8; 32], [8u8; 32]] };

        cache.insert_header(header.clone()).await;
        cache.insert_body(body.clone()).await;

        let retrieved = cache.get_block_by_number(1000);
        assert!(retrieved.is_some());
        let (retrieved_header, retrieved_body) = retrieved.expect("retrieved is some");
        assert_eq!(retrieved_header.number, 1000);
        assert_eq!(retrieved_body.transactions.len(), 2);

        let retrieved = cache.get_block_by_hash(&[1u8; 32]);
        assert!(retrieved.is_some());
        let (retrieved_header, retrieved_body) = retrieved.unwrap();
        assert_eq!(retrieved_header.number, 1000);
        assert_eq!(retrieved_body.transactions.len(), 2);
    }

    #[tokio::test]
    async fn test_block_cache_hot_window() {
        let config = BlockCacheConfig { hot_window_size: 10, ..BlockCacheConfig::default() };
        let cache = BlockCache::new(&config).expect("valid config");

        for i in 0..5 {
            let header = BlockHeader {
                hash: [u8::try_from(i).unwrap_or(0); 32],
                number: 1000 + i,
                parent_hash: [0u8; 32],
                timestamp: 1_234_567_890 + i,
                gas_limit: 30_000_000,
                gas_used: 15_000_000,
                miner: [0u8; 20],
                extra_data: Arc::new(vec![]),
                logs_bloom: Arc::new(vec![0u8; 256]),
                transactions_root: [0u8; 32],
                state_root: [0u8; 32],
                receipts_root: [0u8; 32],
                ..Default::default()
            };

            let body = BlockBody { hash: [u8::try_from(i).unwrap_or(0); 32], transactions: vec![] };

            cache.insert_header(header).await;
            cache.insert_body(body).await;
        }

        for i in 0..5 {
            let header = cache.get_header_by_number(1000 + i);
            assert!(header.is_some());
        }
    }

    #[tokio::test]
    async fn test_block_cache_reorg_invalidation() {
        let config = BlockCacheConfig::default();
        let cache = BlockCache::new(&config).expect("valid config");

        let header = BlockHeader {
            hash: [1u8; 32],
            number: 1000,
            parent_hash: [0u8; 32],
            timestamp: 1_234_567_890,
            gas_limit: 30_000_000,
            gas_used: 15_000_000,
            miner: [0u8; 20],
            extra_data: Arc::new(vec![]),
            logs_bloom: Arc::new(vec![0u8; 256]),
            transactions_root: [0u8; 32],
            state_root: [0u8; 32],
            receipts_root: [0u8; 32],
            ..Default::default()
        };

        let body = BlockBody { hash: [1u8; 32], transactions: vec![] };

        cache.insert_header(header).await;
        cache.insert_body(body).await;

        let retrieved = cache.get_block_by_number(1000);
        assert!(retrieved.is_some());

        cache.invalidate_block(1000).await;

        let retrieved = cache.get_block_by_number(1000);
        assert!(retrieved.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_header_inserts() {
        let config = BlockCacheConfig { hot_window_size: 100, ..Default::default() };
        let cache = Arc::new(BlockCache::new(&config).expect("valid config"));

        let mut handles = vec![];

        for thread_id in 0..4 {
            let cache_clone = Arc::clone(&cache);
            let handle = tokio::spawn(async move {
                for i in 0..25 {
                    let block_num = (thread_id * 100 + i) as u64;
                    let header = create_test_header(block_num, (thread_id * 25 + i) as u8);
                    cache_clone.insert_header(header).await;
                }
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.await.expect("task should complete");
        }

        // Verify all blocks were inserted (100 total from 4 threads × 25 blocks)
        let stats = cache.get_stats().await;
        assert_eq!(stats.header_cache_size, 100);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_read_write() {
        let config = BlockCacheConfig { hot_window_size: 50, ..Default::default() };
        let cache = Arc::new(BlockCache::new(&config).expect("valid config"));

        // Pre-populate some data
        for i in 0..20 {
            cache.insert_header(create_test_header(i, i as u8)).await;
        }

        let mut writer_handles = vec![];
        let mut reader_handles = vec![];

        // Writers
        for thread_id in 0..2 {
            let cache_clone = Arc::clone(&cache);
            let handle = tokio::spawn(async move {
                for i in 0..10 {
                    let block_num = 100 + thread_id * 10 + i;
                    let header = create_test_header(block_num, block_num as u8);
                    cache_clone.insert_header(header).await;
                }
            });
            writer_handles.push(handle);
        }

        // Readers
        for _ in 0..2 {
            let cache_clone = Arc::clone(&cache);
            let handle = tokio::spawn(async move {
                let mut found = 0;
                for i in 0..20 {
                    if cache_clone.get_header_by_number(i).is_some() {
                        found += 1;
                    }
                }
                found
            });
            reader_handles.push(handle);
        }

        for handle in writer_handles {
            handle.await.expect("writer task should complete");
        }
        for handle in reader_handles {
            let _count = handle.await.expect("reader task should complete");
        }
    }

    #[tokio::test]
    async fn test_clear_cache_removes_all() {
        let config = BlockCacheConfig::default();
        let cache = BlockCache::new(&config).expect("valid config");

        // Insert some data
        for i in 0..5 {
            cache.insert_header(create_test_header(i, i as u8)).await;
            cache.insert_body(create_test_body(i as u8, 1)).await;
        }

        let stats_before = cache.get_stats().await;
        assert!(stats_before.header_cache_size > 0);

        cache.clear_cache().await;

        let stats_after = cache.get_stats().await;
        assert_eq!(stats_after.header_cache_size, 0);
        assert_eq!(stats_after.body_cache_size, 0);

        // Verify lookups return None
        for i in 0..5 {
            assert!(cache.get_header_by_number(i).is_none());
        }
    }

    #[tokio::test]
    async fn test_warm_recent_populates_cache() {
        let config = BlockCacheConfig::default();
        let cache = BlockCache::new(&config).expect("valid config");

        let blocks: Vec<(BlockHeader, BlockBody)> = (0..5)
            .map(|i| (create_test_header(1000 + i, i as u8), create_test_body(i as u8, i as usize)))
            .collect();

        cache.warm_recent(1000, 1004, blocks).await;

        for i in 0..5 {
            let block = cache.get_block_by_number(1000 + i);
            assert!(block.is_some(), "Block {i} should exist after warming");
        }
    }

    #[tokio::test]
    async fn test_stats_dirty_flag() {
        let config = BlockCacheConfig { hot_window_size: 10, ..Default::default() };
        let cache = BlockCache::new(&config).expect("valid config");

        // Initial stats
        let stats1 = cache.get_stats().await;
        assert_eq!(stats1.header_cache_size, 0);

        // Insert triggers dirty flag
        cache.insert_header(create_test_header(100, 1)).await;

        // Get stats should recompute
        let stats2 = cache.get_stats().await;
        assert_eq!(stats2.header_cache_size, 1);
    }

    #[tokio::test]
    async fn test_hot_window_stats() {
        // Verify that blocks are inserted into both hot window and DashMap caches
        // header_cache_size and body_cache_size reflect DashMap contents
        let config = BlockCacheConfig { hot_window_size: 5, ..Default::default() };
        let cache = BlockCache::new(&config).expect("valid config");

        for i in 0..3 {
            cache.insert_header(create_test_header(i, i as u8)).await;
            cache.insert_body(create_test_body(i as u8, 1)).await;
        }

        let stats = cache.get_stats().await;
        assert_eq!(stats.header_cache_size, 3);
        assert_eq!(stats.body_cache_size, 3);
    }

    #[tokio::test]
    async fn test_get_nonexistent_block() {
        let config = BlockCacheConfig::default();
        let cache = BlockCache::new(&config).expect("valid config");

        assert!(cache.get_header_by_number(12345).is_none());
        assert!(cache.get_header_by_hash(&[0xFF; 32]).is_none());
        assert!(cache.get_body_by_hash(&[0xFF; 32]).is_none());
        assert!(cache.get_block_by_number(12345).is_none());
        assert!(cache.get_block_by_hash(&[0xFF; 32]).is_none());
    }

    #[tokio::test]
    async fn test_invalidate_nonexistent_block() {
        let config = BlockCacheConfig::default();
        let cache = BlockCache::new(&config).expect("valid config");

        // Should not panic when invalidating non-existent block
        cache.invalidate_block(99999).await;
    }

    #[tokio::test]
    async fn test_body_requires_header() {
        let config = BlockCacheConfig { hot_window_size: 10, ..Default::default() };
        let cache = BlockCache::new(&config).expect("valid config");

        // Insert body without corresponding header
        let orphan_body = create_test_body(99, 5);
        cache.insert_body(orphan_body).await;

        // Body should exist in DashMap but not in hot window
        let body = cache.get_body_by_hash(&[99u8; 32]);
        assert!(body.is_some());
    }

    #[tokio::test]
    async fn test_hit_miss_tracking_accuracy() {
        let config = BlockCacheConfig::default();
        let cache = BlockCache::new(&config).expect("valid config");

        // Initial state
        assert_eq!(cache.hit_count(), 0);
        assert_eq!(cache.miss_count(), 0);

        // Insert a complete block
        let header = create_test_header(1000, 1);
        let body = create_test_body(1, 2);
        cache.insert_header(header).await;
        cache.insert_body(body).await;

        // Hit: both header and body exist
        let result = cache.get_block_by_number(1000);
        assert!(result.is_some());
        assert_eq!(cache.hit_count(), 1);
        assert_eq!(cache.miss_count(), 0);

        // Miss: a header alone is not a complete block
        cache.insert_header(create_test_header(2000, 2)).await;
        assert!(cache.get_block_by_number(2000).is_none());
        assert!(cache.get_block_by_hash(&[2u8; 32]).is_none());
        assert_eq!(cache.hit_count(), 1);
        assert_eq!(cache.miss_count(), 2);

        // Miss: header doesn't exist at all
        assert!(cache.get_block_by_number(3000).is_none());
        assert_eq!(cache.hit_count(), 1);
        assert_eq!(cache.miss_count(), 3);

        // Another hit on the original block
        assert!(cache.get_block_by_hash(&[1u8; 32]).is_some());
        assert_eq!(cache.hit_count(), 2);
        assert_eq!(cache.miss_count(), 3);
    }

    #[tokio::test]
    async fn test_side_block_does_not_replace_the_canonical_block() {
        let cache = BlockCache::new(&BlockCacheConfig::default()).expect("valid config");
        cache
            .insert_block(create_test_header(1000, 1), create_test_body(1, 2), true)
            .await;
        cache
            .insert_block(create_test_header(1000, 2), create_test_body(2, 5), false)
            .await;

        let (header, body) = cache.get_block_by_number(1000).expect("canonical block");
        assert_eq!((header.hash, body.transactions.len()), ([1; 32], 2));
        let (header, body) = cache.get_block_by_hash(&[2; 32]).expect("side block");
        assert_eq!((header.hash, body.hash, body.transactions.len()), ([2; 32], [2; 32], 5));

        cache
            .insert_block(create_test_header(1001, 3), create_test_body(3, 1), false)
            .await;
        assert!(cache.get_block_by_number(1001).is_none());
    }

    #[tokio::test]
    async fn test_block_above_proves_that_its_parents_are_canonical() {
        let block = |number: u8| {
            (create_test_header(u64::from(number), number), create_test_body(number, 1))
        };
        let hash_of = |cache: &BlockCache, number| {
            cache.get_block_by_number(number).map(|(header, _)| header.hash)
        };

        // The parents were requested by hash before the block above them arrived
        let cache = BlockCache::new(&BlockCacheConfig::default()).expect("valid config");
        for number in [100, 99, 97] {
            let (header, body) = block(number);
            cache.insert_block(header, body, false).await;
        }
        assert_eq!(hash_of(&cache, 100), None);
        let (header, body) = block(101);
        cache.insert_block(header, body, true).await;
        assert_eq!(hash_of(&cache, 100), Some([100; 32]));
        assert_eq!(hash_of(&cache, 99), Some([99; 32]));
        assert_eq!(hash_of(&cache, 97), None, "98 is missing in between");

        // Requested by hash afterwards, like an indexer that walks the chain backwards. This
        // also connects block 97
        let (header, body) = block(98);
        cache.insert_block(header, body, false).await;
        assert_eq!(hash_of(&cache, 98), Some([98; 32]));
        assert_eq!(hash_of(&cache, 97), Some([97; 32]));

        // Another block of that height is not the parent of the canonical block
        cache
            .insert_block(create_test_header(98, 200), create_test_body(200, 1), false)
            .await;
        assert_eq!(hash_of(&cache, 98), Some([98; 32]));
    }

    #[tokio::test]
    async fn test_block_above_replaces_a_parent_of_an_abandoned_fork() {
        let cache = BlockCache::new(&BlockCacheConfig::default()).expect("valid config");
        cache
            .insert_block(create_test_header(100, 200), create_test_body(200, 1), true)
            .await;
        cache
            .insert_block(create_test_header(100, 100), create_test_body(100, 2), false)
            .await;

        cache
            .insert_block(create_test_header(101, 101), create_test_body(101, 1), true)
            .await;

        let (header, body) = cache.get_block_by_number(100).expect("canonical block");
        assert_eq!((header.hash, body.transactions.len()), ([100; 32], 2));
    }

    #[tokio::test]
    async fn test_header_without_body_is_not_a_block() {
        let cache = BlockCache::new(&BlockCacheConfig::default()).expect("valid config");
        cache.insert_header(create_test_header(1000, 1)).await;
        assert!(cache.get_block_by_number(1000).is_none());

        cache.insert_body(create_test_body(1, 3)).await;
        let (_, body) = cache.get_block_by_number(1000).expect("complete block");
        assert_eq!(body.transactions.len(), 3);

        // Neither a repeated header nor a replaced block mixes up the bodies
        cache.insert_header(create_test_header(1000, 1)).await;
        assert!(cache.get_block_by_number(1000).is_some());
        cache.insert_header(create_test_header(1000, 2)).await;
        assert!(cache.get_block_by_number(1000).is_none());
    }

    #[tokio::test]
    async fn test_capacity_limits_every_map() {
        let config = BlockCacheConfig {
            max_headers: 5,
            max_bodies: 5,
            hot_window_size: 2,
            safety_depth: 12,
        };
        let cache = BlockCache::new(&config).expect("valid config");
        for i in 0..20u8 {
            let number = u64::from(i);
            cache
                .insert_block(create_test_header(number, i), create_test_body(i, 1), true)
                .await;
        }

        assert_eq!(cache.headers_by_hash.len(), 5);
        assert_eq!(cache.headers_by_number.len(), 5);
        assert_eq!(cache.bodies_by_hash.len(), 5);
        assert!(cache.get_block_by_number(14).is_none());
        assert!((15..20).all(|number| cache.get_block_by_number(number).is_some()));
    }
}
