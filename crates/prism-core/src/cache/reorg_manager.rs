//! Chain reorganization detection and cache invalidation.
//!
//! This module provides the **core reorg handling logic** for Prism's cache layer. It detects
//! when the upstream blockchain reorganizes (changes history), identifies affected blocks, and
//! invalidates stale cache entries to ensure clients always receive canonical chain data.
//!
//! # Problem Statement
//!
//! Blockchains can "reorganize" (reorg) when a competing fork becomes the canonical chain:
//!
//! ```text
//! Before Reorg (old chain):          After Reorg (new canonical chain):
//!
//!   990 ─── 991 ─── 992 ─── 993        990 ─── 991 ─── 992' ── 993' ── 994'
//!    │       │       │       │          │       │       │        │        │
//!    A       B       C       D          A       B       E        F        G
//!
//! Blocks 992-993 with data C-D        Blocks 992-993 now have data E-F
//! were the canonical chain            Old blocks C-D are INVALID
//! ```
//!
//! Without reorg detection, cached block 992 would return stale data `C` instead of canonical data
//! `E`. This module ensures the cache stays synchronized with the canonical chain.
//!
//! # Reorg Detection
//!
//! [`ReorgManager`] remembers the hashes of the last `max_reorg_depth` heads. A new [`Head`] is
//! compared with them, never only by its number: providers are not equally fast, so a lower
//! number alone says nothing.
//!
//! | New head | Meaning | Invalidated |
//! |----------|---------|-------------|
//! | Known height, same hash | Late or repeated notification | Nothing |
//! | Unknown height below the latest known one | Late notification | Nothing |
//! | Next height, parent is the known block | Normal progress | Nothing |
//! | Known height, other hash, parent is the known block | One block was replaced | This block and all above |
//! | Known height, other hash, parent unknown | Reorg of unknown depth | All blocks that can be replaced |
//! | Next height, parent is another block | Reorg of unknown depth | All blocks that can be replaced |
//! | Heights were skipped | Heads were missed, maybe a reorg | All blocks that can be replaced |
//!
//! The health check also asks for the latest block, so that reorgs are found without a WebSocket
//! connection or while it is down. If heights were skipped, it first asks the same provider for
//! the last known block. If that one is still the same, only the blocks above it are
//! invalidated (see [`ReorgManager::update_head_after`]).
//!
//! If every provider stays below the known tip in two checks, the health check rolls the tip back
//! with [`ReorgManager::roll_back`].
//!
//! # Finality Boundaries
//!
//! Not all blocks can be reorganized. The system respects **finality checkpoints**:
//!
//! ## Finality Levels
//!
//! 1. **Finalized Blocks**: Cryptographically committed by consensus (e.g., Ethereum's finality
//!    gadget). These blocks can **NEVER** be reorged. Divergence point will never go below
//!    finalized boundary.
//!
//! 2. **Safe Blocks**: Beyond `safety_depth` (default: 12 blocks from tip). Probabilistically safe
//!    from reorgs in normal operation. Only invalidated for deep reorgs.
//!
//! 3. **Unsafe Blocks**: Within `safety_depth` of tip. Subject to reorgs. Always invalidated during
//!    reorg detection.
//!
//! ```text
//! Block Height:   900         988          1000 (tip)
//!                 │           │            │
//!                 │           │            │
//! Finality:   FINALIZED     SAFE        UNSAFE
//!             (never        (rarely     (frequently
//!              reorgs)       reorgs)     reorgs)
//!                │           │            │
//!                └───────────┴────────────┘
//!                  Invalidation Range During Reorg
//!                  (starts at finalized+1, or at safe_head+1 if no block is known to be finalized)
//! ```
//!
//! # Coordination with `ChainState`
//!
//! `ReorgManager` is the **primary writer** to `ChainState`, the shared source of truth for
//! chain tip/finalized/hash state. Other components (`CacheManager`, `ScoringEngine`) hold
//! `Arc<ChainState>` references and read from it.
//!
//! Tip updates, reorg detection and cache invalidation happen under `update_lock`, so updates
//! from the WebSocket connections and the health check run one after the other.
//!
//! # Block Hash History
//!
//! `ReorgManager` maintains a `DashMap<u64, [u8; 32]>` of recent block hashes for validation:
//!
//! - **Size**: Limited to `max_reorg_depth` (default: 100 blocks)
//! - **Purpose**: Detect replaced blocks, and validate block hashes without querying upstream
//! - **Cleanup**: Old entries removed when history exceeds configured depth
//!
//! # Concurrency Safety
//!
//! The module is fully thread-safe:
//!
//! - `ChainState`: Atomic operations for tip/finalized/hash
//! - `DashMap`: Lock-free concurrent hash map for block history
//! - `update_lock`: Mutex for coordinating WebSocket vs health check updates
//!
//! Multiple concurrent calls to `update_tip()` serialize via `update_lock`, preventing
//! race conditions where two reorgs could corrupt state.
//!
//! # Example: Reorg Handling
//!
//! ```rust,no_run
//! use prism_core::{
//!     cache::{
//!         reorg_manager::{ReorgManager, ReorgManagerConfig},
//!         CacheManager, CacheManagerConfig,
//!     },
//!     chain::ChainState,
//! };
//! use std::sync::Arc;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Initialize components
//! let chain_state = Arc::new(ChainState::new());
//! let cache_manager =
//!     Arc::new(CacheManager::new(&CacheManagerConfig::default(), chain_state.clone())?);
//!
//! let reorg_config = ReorgManagerConfig { safety_depth: 12, max_reorg_depth: 100 };
//!
//! let reorg_manager = ReorgManager::new(reorg_config, chain_state.clone(), cache_manager.clone());
//!
//! // Process block updates from WebSocket
//! reorg_manager.update_tip(1000, [0xAA; 32]).await;
//! reorg_manager.update_tip(1001, [0xBB; 32]).await;
//!
//! // Reorg detected: same height, different hash
//! reorg_manager.update_tip(1001, [0xCC; 32]).await;
//! // ^ This invalidates affected blocks and updates chain state
//!
//! // Update finalized checkpoint
//! reorg_manager.update_finalized_block(990).await;
//!
//! // Query reorg stats
//! let stats = reorg_manager.get_reorg_stats();
//! println!("Current tip: {}", stats.current_tip);
//! println!("Safe head: {}", stats.safe_head);
//! println!("Unsafe window: {} blocks", stats.unsafe_window_size);
//! # Ok(())
//! # }
//! ```
//!
//! # Configuration
//!
//! - `safety_depth`: Blocks beyond this depth from tip are considered safe (default: 12)
//! - `max_reorg_depth`: How many blocks a reorg can replace at most (default: 100)
//!
//! # Metrics
//!
//! Use `get_reorg_stats()` to monitor reorg management:
//!
//! - `current_tip`: Latest block number
//! - `safe_head`: Tip minus `safety_depth`
//! - `unsafe_window_size`: Number of blocks in unsafe window
//! - `history_size`: Number of block hashes stored
//! - `max_reorg_depth`: Configured maximum reorg depth

use crate::{
    cache::{types::FinalityStatus, CacheManager},
    chain::ChainState,
    metrics::record_reorg,
    utils::hex_buffer::{parse_hex_array, parse_hex_u64},
};
use dashmap::DashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

/// Blocks that are invalidated one by one. For more, the whole cache is cleared.
const MAX_INVALIDATED_BLOCKS: u64 = 10_000;

/// Configuration for chain reorganization management.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ReorgManagerConfig {
    /// Number of blocks to wait before considering a block safe from reorgs.
    pub safety_depth: u64,
    /// Maximum number of blocks below a new head that a reorg can replace.
    pub max_reorg_depth: u64,
}

impl Default for ReorgManagerConfig {
    fn default() -> Self {
        Self { safety_depth: 12, max_reorg_depth: 100 }
    }
}

/// Block that a provider reported as part of its chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub number: u64,
    pub hash: [u8; 32],
    /// Without it, reorgs are only found if the hash of a known height changes.
    pub parent_hash: Option<[u8; 32]>,
}

impl Head {
    /// Reads a head from a block or a `newHeads` notification.
    #[must_use]
    pub fn from_json(block: &serde_json::Value) -> Option<Self> {
        let field = |name: &str| block.get(name)?.as_str();
        Some(Self {
            number: parse_hex_u64(field("number")?)?,
            hash: parse_hex_array(field("hash")?)?,
            parent_hash: field("parentHash").and_then(parse_hex_array),
        })
    }
}

/// What a new head says about the blocks known so far.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    /// The head is too old to say anything.
    Outdated,
    /// No known block was replaced.
    None,
    /// Heads were missed, so blocks from this height on can be replaced.
    Gap(u64),
    /// Blocks from this height on were replaced.
    Reorg(u64),
}

/// Manages chain reorganizations and cache invalidation.
///
/// Uses shared `ChainState` for unified chain tip tracking across all components.
/// Maintains a history of block hashes to detect when the chain reorganizes.
/// When a reorg is detected, invalidates affected blocks in the cache.
///
/// Thread-safe: uses shared `ChainState`, `DashMap` for block history, and
/// a coordination lock to serialize chain state updates from WebSocket and
/// health check paths.
pub struct ReorgManager {
    config: ReorgManagerConfig,

    /// Shared chain state - single source of truth for tip/finalized/hash.
    ///
    /// `ReorgManager` is the **primary writer** to `ChainState`. It updates:
    /// - Chain tip (block number + hash) via `advance_head()` and `force_update_tip()`
    /// - Finalized block via `update_finalized()`
    ///
    /// Other components (`CacheManager`, `ScoringEngine`) hold the same `Arc<ChainState>`
    /// reference and read from it, but writes are coordinated through `ReorgManager`
    /// to ensure consistency during reorg handling.
    ///
    /// See [`crate::chain`] module docs for the ownership pattern explanation.
    chain_state: Arc<ChainState>,

    /// The hashes in `chain_state`, which the caches check before they store something.
    block_hash_history: Arc<DashMap<u64, [u8; 32]>>,

    cache_manager: Arc<CacheManager>,

    /// Coordination lock to prevent races between WebSocket updates and
    /// health check rollback detection. Ensures that tip updates, reorg
    /// detection, and cache invalidation happen atomically.
    update_lock: Mutex<()>,
}

impl ReorgManager {
    #[must_use]
    pub fn new(
        config: ReorgManagerConfig,
        chain_state: Arc<ChainState>,
        cache_manager: Arc<CacheManager>,
    ) -> Self {
        Self {
            config,
            block_hash_history: Arc::clone(chain_state.block_hashes()),
            chain_state,
            cache_manager,
            update_lock: Mutex::new(()),
        }
    }

    /// Same as [`Self::update_head`] if the parent of the block is not known.
    pub async fn update_tip(&self, block_number: u64, block_hash: [u8; 32]) {
        self.update_head(Head { number: block_number, hash: block_hash, parent_hash: None })
            .await;
    }

    /// Processes a new head: updates the tip and invalidates the cached blocks that were, or can
    /// have been, replaced. See the [module docs](self) for the rules.
    ///
    /// Waits for other updates, including their cache invalidation.
    pub async fn update_head(&self, head: Head) {
        let _guard = self.update_lock.lock().await;
        self.apply_head(head, None).await;
    }

    /// Processes a new head from a provider that has just confirmed the block `known` as well.
    ///
    /// If `known` is still the same block, only the blocks above it can have been replaced since.
    pub async fn update_head_after(&self, known: Head, head: Head) {
        let _guard = self.update_lock.lock().await;
        self.apply_head(known, None).await;
        self.apply_head(head, Some(known.number)).await;
    }

    /// Height of the latest block whose hash is known.
    #[must_use]
    pub fn latest_known_block(&self) -> Option<u64> {
        self.block_hash_history.iter().map(|entry| *entry.key()).max()
    }

    /// The caller has to hold `update_lock`.
    async fn apply_head(&self, head: Head, confirmed: Option<u64>) {
        let Head { number, hash, .. } = head;
        let tip = self.chain_state.current_tip();
        if !self.chain_state.is_plausible_block(number) {
            warn!(block = number, tip, "ignoring a head that is far above all known blocks");
            return;
        }
        let latest_known = self.latest_known_block();

        let first = match self.compare_with_known_blocks(&head, latest_known, confirmed) {
            Change::Outdated => {
                debug!(block = number, tip, "ignoring outdated head");
                return;
            }
            Change::None => None,
            Change::Gap(first) => {
                info!(block = number, ?latest_known, "heads were missed");
                Some(first)
            }
            Change::Reorg(first) => {
                warn!(block = number, tip, new_hash = ?hash, "reorg detected");
                record_reorg(first, tip.max(number));
                // Before the invalidation, so that nobody sees the replaced tip afterwards
                self.chain_state.force_update_tip(number, hash).await;
                Some(first)
            }
        };
        if let Some(first) = first {
            self.invalidate_from(first, tip.max(number).max(latest_known.unwrap_or(0)))
                .await;
        }

        self.chain_state.advance_head(number, hash).await;
        self.block_hash_history.insert(number, hash);
        self.chain_state.parent_hashes().remove(&number);
        if let Some((parent, parent_hash)) = number.checked_sub(1).zip(head.parent_hash) {
            if !self.block_hash_history.contains_key(&parent) {
                self.chain_state.parent_hashes().insert(parent, parent_hash);
            }
        }
        // After the hash is known, so that nothing else of a replaced block is cached
        self.cache_manager.drop_other_blocks(number, &hash).await;
        if let Some((parent, parent_hash)) = number.checked_sub(1).zip(head.parent_hash) {
            self.cache_manager.drop_other_blocks(parent, &parent_hash).await;
        }
        self.cleanup_old_history(number);
    }

    fn compare_with_known_blocks(
        &self,
        head: &Head,
        latest_known: Option<u64>,
        confirmed: Option<u64>,
    ) -> Change {
        let Head { number, hash, parent_hash } = *head;
        let finalized = self.chain_state.finalized_block();
        if finalized > 0 && number <= finalized {
            return Change::Outdated;
        }
        match self.block_hash_history.get(&number).map(|known| *known) {
            Some(known) if known == hash => return Change::None,
            None if latest_known.is_some_and(|latest| latest > number) => return Change::Outdated,
            _ => {}
        }

        let known_parent = number.checked_sub(1).and_then(|parent| self.known_hash(parent));
        let has_known_parent = parent_hash.is_some() && parent_hash == known_parent;
        let has_other_parent =
            parent_hash.zip(known_parent).is_some_and(|(parent, known)| parent != known);
        let is_replaced = self.known_hash(number).is_some_and(|known| known != hash);
        let missed_after = latest_known.filter(|latest| number - latest.min(&number) > 1);

        let first = [
            missed_after.map(|latest| self.first_replaceable_block(latest)),
            has_other_parent.then(|| self.first_replaceable_block(number.saturating_sub(1))),
            is_replaced.then(|| {
                if has_known_parent {
                    number
                } else {
                    self.first_replaceable_block(number)
                }
            }),
        ];
        let Some(first) = first.into_iter().flatten().min() else {
            return Change::None;
        };
        let first = confirmed.map_or(first, |confirmed| first.max(confirmed.saturating_add(1)));
        if has_other_parent || is_replaced {
            Change::Reorg(first)
        } else {
            Change::Gap(first)
        }
    }

    /// Returns the hash of the block at a height, as far as Prism knows it.
    ///
    /// Cached blocks count too, because clients can request a block before its head arrives.
    fn known_hash(&self, number: u64) -> Option<[u8; 32]> {
        if let Some(hash) = self.block_hash_history.get(&number) {
            return Some(*hash);
        }
        self.cache_manager.get_header_by_number(number).map(|header| header.hash)
    }

    /// Returns the first block that a reorg can have replaced if it also replaced `block`.
    ///
    /// This is the block after the finalized one, or a depth of `safety_depth` if no block is
    /// known to be finalized, but at most `max_reorg_depth` blocks below `block`.
    fn first_replaceable_block(&self, block: u64) -> u64 {
        let finalized = self.chain_state.finalized_block();
        let first = if finalized > 0 {
            finalized.saturating_add(1)
        } else {
            block.saturating_add(1).saturating_sub(self.config.safety_depth).min(block)
        };
        first.max(block.saturating_sub(self.config.max_reorg_depth))
    }

    /// Removes block history entries older than `max_reorg_depth`.
    fn cleanup_old_history(&self, current_block: u64) {
        let max_entries = usize::try_from(self.config.max_reorg_depth).unwrap_or(100);
        if self.block_hash_history.len() > max_entries {
            let cutoff = current_block.saturating_sub(self.config.max_reorg_depth);
            self.block_hash_history.retain(|number, _| *number >= cutoff);
            self.chain_state.parent_hashes().retain(|number, _| *number >= cutoff);
        }
    }

    /// Drops the blocks from `first` to `last` from the cache and forgets their hashes.
    async fn invalidate_from(&self, first: u64, last: u64) {
        self.block_hash_history.retain(|number, _| *number < first);
        self.chain_state.parent_hashes().retain(|number, _| *number < first);
        let count = last.saturating_sub(first).saturating_add(1);
        if count > MAX_INVALIDATED_BLOCKS {
            // For example after a provider has reported an impossible block number
            warn!(first, last, "too many blocks to invalidate, clearing the cache");
            self.cache_manager.clear_cache().await;
            return;
        }
        for block_number in first..=last {
            self.cache_manager.invalidate_block(block_number).await;
        }
        info!(first, last, count, "invalidated blocks that can have been replaced");
    }

    /// Returns the safe head block number (tip minus `safety_depth`).
    ///
    /// Blocks at or below this height are considered safe from reorgs.
    /// Uses lock-free read - never blocks.
    #[inline]
    #[must_use]
    pub fn get_safe_head(&self) -> u64 {
        self.chain_state.safe_head(self.config.safety_depth)
    }

    /// Checks if a block is in the unsafe window (newer than safe head).
    /// Uses lock-free read - never blocks.
    #[inline]
    #[must_use]
    pub fn is_unsafe_block(&self, block_number: u64) -> bool {
        block_number > self.get_safe_head()
    }

    /// Returns the current chain tip block number.
    /// Uses lock-free read - never blocks.
    #[inline]
    #[must_use]
    pub fn get_current_tip(&self) -> u64 {
        self.chain_state.current_tip()
    }

    /// Returns the current head block hash.
    /// Uses lock-free read - never blocks.
    #[inline]
    #[must_use]
    pub fn get_current_head_hash(&self) -> [u8; 32] {
        self.chain_state.current_head_hash()
    }

    /// Validates a block hash against stored history.
    ///
    /// Checks the block hash against our stored history. For unsafe blocks,
    /// also checks against the block history if available.
    #[must_use]
    pub fn validate_block_hash(&self, block_number: u64, block_hash: [u8; 32]) -> bool {
        // First check block history (works for both safe and unsafe blocks)
        if let Some(stored_hash) = self.block_hash_history.get(&block_number) {
            return block_hash == *stored_hash;
        }

        // For current tip, check against chain state
        if block_number == self.get_current_tip() {
            let current_hash = self.get_current_head_hash();
            return block_hash == current_hash;
        }

        // No validation data available
        tracing::trace!(block = block_number, "no validation data available for block");
        false
    }
    /// Returns current reorg management statistics.
    #[must_use]
    pub fn get_reorg_stats(&self) -> ReorgStats {
        let tip = self.chain_state.current_tip();
        let safe_head = self.chain_state.safe_head(self.config.safety_depth);

        ReorgStats {
            current_tip: tip,
            safe_head,
            unsafe_window_size: tip.saturating_sub(safe_head),
            history_size: self.block_hash_history.len(),
            max_reorg_depth: self.config.max_reorg_depth,
        }
    }

    /// Updates the finalized block number.
    ///
    /// Called when upstreams report a new finalized block. Only updates if the new
    /// finalized block is higher than the current one (monotonic increase).
    pub async fn update_finalized_block(&self, finalized_block: u64) {
        if self.chain_state.update_finalized(finalized_block).await {
            info!(finalized_block = finalized_block, "updated finalized block");
        }
    }

    /// Drops everything that is cached for these heights and belongs to other blocks, because the
    /// light client has proven that these are part of the chain.
    ///
    /// `is_linked` says whether the blocks before them are proven as well. If they are not, and the
    /// first one is new, a reorg can have replaced them: [`Self::update_head`] cannot find this
    /// anymore once the proven block is known.
    pub(crate) async fn confirm_blocks(&self, blocks: &[(u64, [u8; 32])], is_linked: bool) {
        let _guard = self.update_lock.lock().await;
        if let Some((number, hash)) = blocks.first().filter(|_| !is_linked) {
            let first = self.first_replaceable_block(*number);
            if self.known_hash(*number) != Some(*hash) && first < *number {
                self.invalidate_from(first, *number - 1).await;
            }
        }
        let first = self.chain_state.current_tip().saturating_sub(self.config.max_reorg_depth);
        for (number, hash) in blocks {
            let is_other = self.known_hash(*number).is_some_and(|known| known != *hash) ||
                self.cache_manager
                    .get_header_by_number(*number)
                    .is_some_and(|header| header.hash != *hash);
            // Before the invalidation, so that nothing of the other block is stored again
            if *number >= first {
                self.block_hash_history.insert(*number, *hash);
                self.chain_state.parent_hashes().remove(number);
            }
            if is_other {
                warn!(block = number, "another block was proven for this height");
                self.cache_manager.invalidate_block(*number).await;
            } else {
                self.cache_manager.drop_other_blocks(*number, hash).await;
            }
        }
    }

    /// Returns the current finalized block number.
    #[must_use]
    pub fn get_finalized_block(&self) -> u64 {
        self.chain_state.finalized_block()
    }

    /// Cleans up the cache if enough blocks have passed since the last cleanup.
    pub(crate) fn trigger_cleanup(&self) {
        self.cache_manager.check_and_trigger_cleanup(self.get_current_tip());
    }

    /// Updates the chain tip if only its number is known. Its hash is unknown afterwards.
    ///
    /// A lower number rolls the chain back: the tip is lowered, and the blocks from this number on
    /// are invalidated, because they can have been replaced. As a single provider can just be
    /// slow, the caller has to be sure that no provider has a higher block.
    ///
    /// Finalized blocks cannot be rolled back, so lower numbers than that are ignored.
    pub async fn update_tip_number_only(&self, block_number: u64) {
        let _guard = self.update_lock.lock().await;
        self.set_tip_number(block_number).await;
    }

    /// Rolls the chain back like [`Self::update_tip_number_only`], unless the tip is not
    /// `expected_tip` anymore.
    pub async fn roll_back(&self, expected_tip: u64, block_number: u64) {
        let _guard = self.update_lock.lock().await;
        if self.chain_state.current_tip() == expected_tip {
            self.set_tip_number(block_number.min(expected_tip)).await;
        }
    }

    /// Starts over with a shorter chain, unless the tip is not `expected_tip` anymore. Drops the
    /// whole cache and forgets the finalized block.
    ///
    /// This is for providers that have another chain than before: a test network was reset, or a
    /// provider with another chain was removed. The caller has to be sure that no provider has the
    /// old chain anymore.
    pub async fn reset_chain(&self, expected_tip: u64, block_number: u64) {
        let _guard = self.update_lock.lock().await;
        let finalized = self.chain_state.finalized_block();
        if self.chain_state.current_tip() != expected_tip {
            return;
        }
        warn!(
            tip = expected_tip,
            finalized, block_number, "all providers are below the finalized block, starting over"
        );
        record_reorg(block_number, expected_tip);
        self.chain_state.reset(block_number).await;
        self.block_hash_history.clear();
        self.chain_state.parent_hashes().clear();
        self.cache_manager
            .last_cleanup_block
            .store(block_number, std::sync::atomic::Ordering::Release);
        self.cache_manager.clear_cache().await;
    }

    /// The caller has to hold `update_lock`.
    async fn set_tip_number(&self, block_number: u64) {
        let tip = self.chain_state.current_tip();
        if block_number > tip {
            let _ = self.chain_state.update_tip_simple(block_number).await;
        } else if block_number < tip {
            let finalized = self.chain_state.finalized_block();
            if finalized > 0 && block_number <= finalized {
                warn!(tip, finalized, block_number, "ignoring rollback of finalized blocks");
                return;
            }
            warn!(tip, block_number, "chain was rolled back");
            record_reorg(block_number, tip);
            self.chain_state.force_update_tip_simple(block_number).await;
            self.invalidate_from(block_number, tip.max(self.latest_known_block().unwrap_or(0)))
                .await;
        }
    }

    /// Classifies the finality status of a block.
    ///
    /// Determines whether a block is finalized, safe, unsafe, or unknown based on:
    /// - Finalized checkpoint from upstreams
    /// - Safety depth configuration
    /// - Current chain tip
    ///
    /// # Arguments
    /// * `block_number` - The block number to classify
    ///
    /// # Returns
    /// The finality status of the block
    #[must_use]
    pub fn classify_block_finality(&self, block_number: u64) -> FinalityStatus {
        let finalized_block = self.chain_state.finalized_block();
        let current_tip = self.chain_state.current_tip();

        if current_tip == 0 {
            // No chain data available yet
            return FinalityStatus::Unknown;
        }

        // Check if block is finalized
        if finalized_block > 0 && block_number <= finalized_block {
            return FinalityStatus::Finalized;
        }

        // Check if block is in safe zone (beyond safety_depth)
        let safe_head = self.chain_state.safe_head(self.config.safety_depth);
        if block_number <= safe_head {
            return FinalityStatus::Safe;
        }

        // Check if block is in unsafe zone (within safety_depth of tip)
        if block_number <= current_tip {
            return FinalityStatus::Unsafe;
        }

        // Block is in the future - unknown
        FinalityStatus::Unknown
    }
}

/// Statistics snapshot for reorg management.
#[derive(Debug, Clone)]
pub struct ReorgStats {
    /// Current chain tip block number.
    pub current_tip: u64,
    /// Safe head block number (blocks below this are safe from reorgs).
    pub safe_head: u64,
    /// Number of blocks in the unsafe window.
    pub unsafe_window_size: u64,
    /// Number of blocks tracked in the history.
    pub history_size: usize,
    /// Maximum reorg depth configured.
    pub max_reorg_depth: u64,
}

#[cfg(test)]
#[allow(clippy::doc_markdown, clippy::uninlined_format_args)]
mod tests {
    use super::*;
    use crate::cache::{
        types::{BlockBody, BlockHeader},
        CacheManagerConfig,
    };

    // Test Helpers

    /// Creates a test block header for a given block number.
    fn make_test_header(block_number: u64) -> BlockHeader {
        #[allow(clippy::cast_possible_truncation)]
        let hash_byte = block_number as u8;
        BlockHeader {
            hash: [hash_byte; 32],
            number: block_number,
            parent_hash: [hash_byte.wrapping_sub(1); 32],
            timestamp: 1_700_000_000 + block_number,
            gas_limit: 30_000_000,
            gas_used: 15_000_000,
            miner: [0xAA; 20],
            extra_data: Arc::new(vec![]),
            logs_bloom: Arc::new(vec![0; 256]),
            transactions_root: [0; 32],
            state_root: [0; 32],
            receipts_root: [0; 32],
            ..Default::default()
        }
    }

    /// Creates a test block body for a given block hash.
    fn make_test_body(block_hash: [u8; 32]) -> BlockBody {
        BlockBody { hash: block_hash, transactions: vec![] }
    }

    /// Creates a ReorgManager with associated cache for testing.
    #[allow(clippy::unused_async)]
    async fn setup_reorg_manager() -> (ReorgManager, Arc<CacheManager>) {
        let config = ReorgManagerConfig::default();
        let cache_config = CacheManagerConfig::default();
        let chain_state = Arc::new(crate::chain::ChainState::new());
        let cache_manager = Arc::new(
            CacheManager::new(&cache_config, chain_state.clone()).expect("valid test cache config"),
        );
        let reorg_manager = ReorgManager::new(config, chain_state, cache_manager.clone());
        (reorg_manager, cache_manager)
    }

    /// The block before the new head was replaced as well, but no provider announced it.
    #[tokio::test]
    async fn test_the_replaced_parent_of_a_new_head_is_not_cached_again() {
        let hash = |number: u64, chain: u8| {
            let mut hash = [chain; 32];
            hash[..8].copy_from_slice(&number.to_be_bytes());
            hash
        };
        let head = |number, chain| Head {
            number,
            hash: hash(number, chain),
            parent_hash: Some(hash(number - 1, chain)),
        };
        let (reorg_manager, cache) = setup_reorg_manager().await;
        for number in 90..=100 {
            reorg_manager.update_head(head(number, 0xA)).await;
        }
        reorg_manager.update_head(head(101, 0xB)).await;
        assert!(cache.is_replaced_block(100, &hash(100, 0xA)));
        assert!(!cache.is_replaced_block(100, &hash(100, 0xB)));

        // A provider that has not noticed the reorg yet does not change this
        reorg_manager.update_head(head(100, 0xA)).await;
        assert_eq!(reorg_manager.get_current_tip(), 101);
        assert!(cache.is_replaced_block(100, &hash(100, 0xA)));
        // And the next reorg is still found
        reorg_manager.update_head(head(102, 0xC)).await;
        assert!(cache.is_replaced_block(101, &hash(101, 0xB)));
        assert!(!cache.is_replaced_block(100, &hash(100, 0xA)));
    }

    #[tokio::test]
    async fn test_a_cached_block_with_another_hash_than_the_parent_is_removed() {
        let (reorg_manager, cache) = setup_reorg_manager().await;
        let header = BlockHeader { number: 100, hash: [0xA; 32], ..Default::default() };
        cache.insert_header(header).await;
        reorg_manager
            .update_head(Head { number: 101, hash: [2; 32], parent_hash: Some([0xB; 32]) })
            .await;
        assert!(cache.get_header_by_number(100).is_none());
    }

    // Observable Behavior Tests: Cache Invalidation
    // These tests verify that after a reorg, cached data is actually removed.

    /// After a reorg at block N, cached block headers at N and above should be invalidated.
    #[tokio::test]
    async fn test_reorg_invalidates_cached_block_headers() {
        let (reorg_manager, cache_manager) = setup_reorg_manager().await;

        // Populate cache with block headers 995-1000
        for block_num in 995..=1000_u64 {
            let header = make_test_header(block_num);
            cache_manager.insert_header(header).await;
        }

        // Verify blocks are cached
        assert!(
            cache_manager.get_header_by_number(998).is_some(),
            "Block 998 header should be cached before reorg"
        );
        assert!(
            cache_manager.get_header_by_number(1000).is_some(),
            "Block 1000 header should be cached before reorg"
        );

        // Set tip to 1000 and then trigger a reorg by receiving same height with different hash
        reorg_manager.update_tip(1000, [232u8; 32]).await;
        reorg_manager.update_tip(1000, [0xFF; 32]).await; // Different hash = reorg

        // After reorg, affected blocks should be invalidated from cache
        // The reorg handler invalidates from divergence point to current tip
        assert!(
            cache_manager.get_header_by_number(1000).is_none(),
            "Block 1000 should be invalidated after reorg"
        );
    }

    /// After a rollback from tip 1000 to 990, blocks 990-1000 should be invalidated.
    #[tokio::test]
    async fn test_rollback_invalidates_cached_blocks_in_range() {
        let (reorg_manager, cache_manager) = setup_reorg_manager().await;

        // Populate cache with block headers and bodies for blocks 985-1000
        for block_num in 985..=1000_u64 {
            let header = make_test_header(block_num);
            let body = make_test_body(header.hash);
            cache_manager.insert_header(header).await;
            cache_manager.insert_body(body).await;
        }

        // Set initial tip to 1000
        reorg_manager.update_tip(1000, [232u8; 32]).await;

        // Verify blocks in rollback range are cached
        assert!(cache_manager.get_header_by_number(990).is_some());
        assert!(cache_manager.get_header_by_number(995).is_some());
        assert!(cache_manager.get_header_by_number(1000).is_some());

        // Verify block outside rollback range is cached
        assert!(cache_manager.get_header_by_number(985).is_some());

        // Trigger rollback to block 990
        reorg_manager.update_tip_number_only(990).await;

        // After rollback: blocks 990-1000 should be invalidated
        assert!(
            cache_manager.get_header_by_number(991).is_none(),
            "Block 991 should be invalidated after rollback"
        );
        assert!(
            cache_manager.get_header_by_number(995).is_none(),
            "Block 995 should be invalidated after rollback"
        );
        assert!(
            cache_manager.get_header_by_number(1000).is_none(),
            "Block 1000 should be invalidated after rollback"
        );

        // Block 990 is also invalidated because its hash changed during the reorg
        assert!(
            cache_manager.get_header_by_number(990).is_none(),
            "Block 990 (new tip) should be invalidated as its hash changed"
        );

        // Block 985 should NOT be invalidated (outside rollback range)
        assert!(
            cache_manager.get_header_by_number(985).is_some(),
            "Block 985 should NOT be invalidated (before rollback range)"
        );
    }

    /// Blocks marked as finalized should never be invalidated during reorg.
    #[tokio::test]
    async fn test_finalized_blocks_not_invalidated_during_reorg() {
        let config = ReorgManagerConfig::default();
        let cache_config = CacheManagerConfig::default();
        let chain_state = Arc::new(crate::chain::ChainState::new());
        let cache_manager = Arc::new(
            CacheManager::new(&cache_config, chain_state.clone()).expect("valid test cache config"),
        );
        let reorg_manager = ReorgManager::new(config, chain_state, cache_manager.clone());

        // Set tip to 1000
        reorg_manager.update_tip(1000, [232u8; 32]).await;

        // Mark block 950 as finalized
        reorg_manager.update_finalized_block(950).await;

        // Populate cache with blocks spanning finalized and non-finalized ranges
        for block_num in 940..=1000_u64 {
            let header = make_test_header(block_num);
            cache_manager.insert_header(header).await;
        }

        // Verify finalized block is cached
        assert!(cache_manager.get_header_by_number(945).is_some());

        // Trigger a reorg at block 1000
        reorg_manager.update_tip(1000, [0xFF; 32]).await;

        // Finalized blocks should still be in cache
        // (The reorg divergence point calculation respects finalized boundary)
        assert!(
            cache_manager.get_header_by_number(945).is_some(),
            "Finalized block 945 should NOT be invalidated"
        );
    }

    // Observable Behavior Tests: Tip Tracking

    /// Chain tip advances correctly when receiving new blocks.
    #[tokio::test]
    async fn test_tip_advances_with_new_blocks() {
        let (reorg_manager, _) = setup_reorg_manager().await;

        // Initial state: no tip
        assert_eq!(reorg_manager.get_current_tip(), 0);

        // Receive block 100
        reorg_manager.update_tip(100, [100u8; 32]).await;
        assert_eq!(reorg_manager.get_current_tip(), 100);

        // Receive block 101
        reorg_manager.update_tip(101, [101u8; 32]).await;
        assert_eq!(reorg_manager.get_current_tip(), 101);

        // Receive block 105 (skip some blocks - still advances)
        reorg_manager.update_tip(105, [105u8; 32]).await;
        assert_eq!(reorg_manager.get_current_tip(), 105);
    }

    /// Chain tip and hash update correctly if a lower block was replaced.
    #[tokio::test]
    async fn test_rollback_updates_tip_and_hash() {
        let (reorg_manager, _) = setup_reorg_manager().await;

        for block_num in 990..=1000_u64 {
            reorg_manager.update_tip(block_num, make_test_header(block_num).hash).await;
        }
        assert_eq!(reorg_manager.get_current_tip(), 1000);

        // Rollback to 990 with new hash
        let new_hash = [0xBB; 32];
        reorg_manager.update_tip(990, new_hash).await;

        // Tip should be 990
        assert_eq!(reorg_manager.get_current_tip(), 990);

        // Hash should be the new hash
        assert_eq!(reorg_manager.get_current_head_hash(), new_hash);
    }

    // Observable Behavior Tests: Finality Classification
    // These tests verify block classification from the user's perspective.

    /// Blocks are classified correctly based on their position relative to tip and finalized.
    #[tokio::test]
    async fn test_block_finality_classification() {
        let (reorg_manager, _) = setup_reorg_manager().await;

        // Before any tip is set, all blocks are Unknown
        assert_eq!(reorg_manager.classify_block_finality(100), FinalityStatus::Unknown);

        // Set tip to 1000
        reorg_manager.update_tip(1000, [232u8; 32]).await;

        // Future blocks are Unknown
        assert_eq!(
            reorg_manager.classify_block_finality(1001),
            FinalityStatus::Unknown,
            "Future blocks should be Unknown"
        );

        // Recent blocks (within default safety_depth=12) are Unsafe
        assert_eq!(
            reorg_manager.classify_block_finality(1000),
            FinalityStatus::Unsafe,
            "Current tip should be Unsafe"
        );
        assert_eq!(
            reorg_manager.classify_block_finality(995),
            FinalityStatus::Unsafe,
            "Block within safety_depth should be Unsafe"
        );

        // Older blocks are Safe
        assert_eq!(
            reorg_manager.classify_block_finality(900),
            FinalityStatus::Safe,
            "Old block should be Safe"
        );

        // Set finalized block
        reorg_manager.update_finalized_block(850).await;

        // Blocks at or before finalized are Finalized
        assert_eq!(
            reorg_manager.classify_block_finality(850),
            FinalityStatus::Finalized,
            "Block at finalized height should be Finalized"
        );
        assert_eq!(
            reorg_manager.classify_block_finality(800),
            FinalityStatus::Finalized,
            "Block before finalized should be Finalized"
        );
    }

    // Observable Behavior Tests: Finalized Block Management

    /// Finalized block only increases (monotonic).
    #[tokio::test]
    async fn test_finalized_block_only_increases() {
        let (reorg_manager, _) = setup_reorg_manager().await;

        // Set tip high enough
        reorg_manager.update_tip(500, [1u8; 32]).await;

        // Initial finalized is 0
        assert_eq!(reorg_manager.get_finalized_block(), 0);

        // Set to 100
        reorg_manager.update_finalized_block(100).await;
        assert_eq!(reorg_manager.get_finalized_block(), 100);

        // Try to decrease (should be ignored)
        reorg_manager.update_finalized_block(50).await;
        assert_eq!(reorg_manager.get_finalized_block(), 100, "Finalized should not decrease");

        // Increase to 200
        reorg_manager.update_finalized_block(200).await;
        assert_eq!(reorg_manager.get_finalized_block(), 200);
    }

    /// Finalized block cannot exceed current tip.
    #[tokio::test]
    async fn test_finalized_cannot_exceed_tip() {
        let (reorg_manager, _) = setup_reorg_manager().await;

        // Set tip to 100
        reorg_manager.update_tip(100, [1u8; 32]).await;

        // Try to set finalized above tip
        reorg_manager.update_finalized_block(200).await;

        // Should be rejected (finalized stays at 0)
        assert_eq!(reorg_manager.get_finalized_block(), 0, "Finalized should not exceed tip");

        // Set to valid value
        reorg_manager.update_finalized_block(50).await;
        assert_eq!(reorg_manager.get_finalized_block(), 50);
    }

    // Observable Behavior Tests: Hash Validation

    /// Block hashes can be validated against stored history.
    #[tokio::test]
    async fn test_block_hash_validation() {
        let (reorg_manager, _) = setup_reorg_manager().await;

        // Add blocks with known hashes
        reorg_manager.update_tip(100, [100u8; 32]).await;
        reorg_manager.update_tip(101, [101u8; 32]).await;
        reorg_manager.update_tip(102, [102u8; 32]).await;

        // Valid hashes should validate
        assert!(
            reorg_manager.validate_block_hash(100, [100u8; 32]),
            "Correct hash should validate"
        );
        assert!(
            reorg_manager.validate_block_hash(101, [101u8; 32]),
            "Correct hash should validate"
        );

        // Invalid hashes should not validate
        assert!(
            !reorg_manager.validate_block_hash(100, [0xFF; 32]),
            "Wrong hash should not validate"
        );

        // Unknown blocks should not validate
        assert!(
            !reorg_manager.validate_block_hash(999, [0xFF; 32]),
            "Unknown block should not validate"
        );
    }

    // Observable Behavior Tests: Health Check Tip-Only Updates

    /// The hash of the previous tip must not be taken for the hash of the new one.
    #[tokio::test]
    async fn test_hash_is_unknown_after_number_only_update() {
        let (reorg_manager, _) = setup_reorg_manager().await;

        // Set initial tip with real hash
        reorg_manager.update_tip(100, [0xAB; 32]).await;
        assert_eq!(reorg_manager.get_current_tip(), 100);
        assert_eq!(reorg_manager.get_current_head_hash(), [0xAB; 32]);

        // Use tip-number-only update (simulates health checker)
        reorg_manager.update_tip_number_only(101).await;

        // Tip should advance
        assert_eq!(reorg_manager.get_current_tip(), 101);

        assert_eq!(reorg_manager.get_current_head_hash(), [0u8; 32]);
        assert!(!reorg_manager.validate_block_hash(101, [0xAB; 32]));
    }

    /// update_tip_number_only triggers rollback invalidation when tip goes backward.
    #[tokio::test]
    async fn test_tip_number_only_triggers_rollback() {
        let (reorg_manager, cache_manager) = setup_reorg_manager().await;

        // Populate cache and set tip to 1000
        for block_num in 990..=1000_u64 {
            let header = make_test_header(block_num);
            cache_manager.insert_header(header).await;
            #[allow(clippy::cast_possible_truncation)]
            reorg_manager.update_tip(block_num, [block_num as u8; 32]).await;
        }

        assert_eq!(reorg_manager.get_current_tip(), 1000);
        assert!(cache_manager.get_header_by_number(995).is_some());

        // Simulate health checker detecting rollback (tip-only, no hash)
        reorg_manager.update_tip_number_only(990).await;

        // Tip should be updated
        assert_eq!(reorg_manager.get_current_tip(), 990);

        // Blocks 991-1000 should be invalidated
        assert!(
            cache_manager.get_header_by_number(995).is_none(),
            "Block 995 should be invalidated after rollback"
        );
        assert!(
            cache_manager.get_header_by_number(1000).is_none(),
            "Block 1000 should be invalidated after rollback"
        );
    }

    // Edge Case Tests

    /// Single block rollback works correctly.
    #[tokio::test]
    async fn test_single_block_rollback() {
        let (reorg_manager, cache_manager) = setup_reorg_manager().await;

        // Set up tip at 100
        let header = make_test_header(100);
        cache_manager.insert_header(header).await;
        reorg_manager.update_tip(100, [100u8; 32]).await;

        // Rollback by 1 block
        reorg_manager.update_tip_number_only(99).await;

        assert_eq!(reorg_manager.get_current_tip(), 99);
        assert!(
            cache_manager.get_header_by_number(100).is_none(),
            "Block 100 should be invalidated"
        );
    }

    /// Deep rollback respects max_reorg_depth configuration.
    #[tokio::test]
    async fn test_deep_rollback() {
        let config = ReorgManagerConfig { max_reorg_depth: 50, ..ReorgManagerConfig::default() };
        let cache_config = CacheManagerConfig::default();
        let chain_state = Arc::new(crate::chain::ChainState::new());
        let cache_manager = Arc::new(
            CacheManager::new(&cache_config, chain_state.clone()).expect("valid test cache config"),
        );
        let reorg_manager = ReorgManager::new(config, chain_state, cache_manager.clone());

        // Set tip to 1000
        reorg_manager.update_tip(1000, [232u8; 32]).await;

        // Insert blocks from 900 to 1000
        for block_num in 900..=1000_u64 {
            let header = make_test_header(block_num);
            cache_manager.insert_header(header).await;
        }

        // Rollback to 950 (50 blocks)
        reorg_manager.update_tip_number_only(950).await;

        // Tip should be 950
        assert_eq!(reorg_manager.get_current_tip(), 950);

        // Blocks 951-1000 should be invalidated
        assert!(cache_manager.get_header_by_number(975).is_none());
        assert!(cache_manager.get_header_by_number(1000).is_none());

        // Block 949 should still be cached
        assert!(cache_manager.get_header_by_number(949).is_some());
    }

    /// The last of several rapid reorgs at the same height wins.
    #[tokio::test]
    async fn test_rapid_reorgs_at_the_same_height() {
        let (reorg_manager, _) = setup_reorg_manager().await;
        for i in 1..=5_u8 {
            reorg_manager.update_tip(1000, [i; 32]).await;
        }
        assert_eq!(reorg_manager.get_current_head_hash(), [5u8; 32]);
    }
    //
    // These tests verify that concurrent updates from WebSocket (update_tip) and
    // health check (update_tip_number_only) paths don't corrupt state or cause
    // race conditions. The ReorgManager uses an update_lock to coordinate.

    /// Property: Concurrent WebSocket and health check updates never corrupt chain state.
    ///
    /// Multiple concurrent calls to update_tip() and update_tip_number_only()
    /// should never leave the chain state in an inconsistent state where
    /// finalized > tip.
    #[tokio::test]
    async fn test_concurrent_websocket_and_healthcheck_preserve_invariants() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use tokio::task;

        const NUM_ITERATIONS: usize = 10;
        const NUM_WS_TASKS: usize = 8;
        const NUM_HC_TASKS: usize = 8;

        for iteration in 0..NUM_ITERATIONS {
            let (reorg_manager, cache_manager) = setup_reorg_manager().await;
            let reorg_manager = Arc::new(reorg_manager);

            // Pre-populate cache with blocks
            for block_num in 980..=1000 {
                let header = make_test_header(block_num);
                cache_manager.insert_header(header).await;
            }
            reorg_manager.update_tip(1000, [100u8; 32]).await;

            let invariant_violations = Arc::new(AtomicUsize::new(0));
            let mut handles = vec![];

            // Spawn WebSocket update tasks (advance tip)
            for i in 0..NUM_WS_TASKS {
                let rm = reorg_manager.clone();
                let violations = invariant_violations.clone();
                handles.push(task::spawn(async move {
                    // Vary timing to increase interleaving
                    if i % 3 == 0 {
                        tokio::task::yield_now().await;
                    }
                    let block = 1001 + (i as u64);
                    #[allow(clippy::cast_possible_truncation)]
                    rm.update_tip(block, [block as u8; 32]).await;

                    // Check invariant after update
                    let tip = rm.get_current_tip();
                    let finalized = rm.get_finalized_block();
                    if finalized > tip {
                        violations.fetch_add(1, AtomicOrdering::SeqCst);
                    }
                }));
            }

            // Spawn health check tasks (may detect rollback)
            for i in 0..NUM_HC_TASKS {
                let rm = reorg_manager.clone();
                let violations = invariant_violations.clone();
                handles.push(task::spawn(async move {
                    // Vary timing
                    if i % 2 == 0 {
                        tokio::task::yield_now().await;
                    }
                    // Alternate between forward and rollback scenarios
                    let block = if i % 2 == 0 { 1005 + (i as u64) } else { 995 };
                    rm.update_tip_number_only(block).await;

                    // Check invariant after update
                    let tip = rm.get_current_tip();
                    let finalized = rm.get_finalized_block();
                    if finalized > tip {
                        violations.fetch_add(1, AtomicOrdering::SeqCst);
                    }
                }));
            }

            for handle in handles {
                let _ = handle.await;
            }

            // Verify no invariant violations occurred
            let violations = invariant_violations.load(AtomicOrdering::SeqCst);
            assert_eq!(
                violations, 0,
                "Iteration {}: {} invariant violations (finalized > tip)",
                iteration, violations
            );

            // Final consistency check
            let tip = reorg_manager.get_current_tip();
            let finalized = reorg_manager.get_finalized_block();
            assert!(finalized <= tip, "Final state invalid: finalized {} > tip {}", finalized, tip);
        }
    }

    /// Specific scenario: Health check detects rollback while WebSocket sends new blocks.
    ///
    /// Simulates: WebSocket sends blocks 1001-1005, while health check detects
    /// the chain rolled back to 990. The coordination lock should serialize these
    /// operations correctly.
    #[tokio::test]
    async fn test_healthcheck_rollback_during_websocket_block_storm() {
        let (reorg_manager, cache_manager) = setup_reorg_manager().await;
        let reorg_manager = Arc::new(reorg_manager);

        // Set up initial state at block 1000
        for block_num in 985..=1000 {
            let header = make_test_header(block_num);
            cache_manager.insert_header(header).await;
            #[allow(clippy::cast_possible_truncation)]
            reorg_manager.update_tip(block_num, [block_num as u8; 32]).await;
        }

        assert_eq!(reorg_manager.get_current_tip(), 1000);
        assert!(cache_manager.get_header_by_number(995).is_some());

        // Launch health check rollback after a small delay
        let healthcheck_task = {
            let rm = reorg_manager.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                rm.update_tip_number_only(990).await;
            })
        };

        // Simultaneously, WebSocket sends blocks 1001-1010
        let mut ws_tasks = vec![];
        for block in 1001..=1010_u64 {
            let rm = reorg_manager.clone();
            ws_tasks.push(tokio::spawn(async move {
                #[allow(clippy::cast_possible_truncation)]
                rm.update_tip(block, [block as u8; 32]).await;
            }));
        }

        // Wait for all tasks
        healthcheck_task.await.unwrap();
        for task in ws_tasks {
            task.await.unwrap();
        }

        // After all updates, tip should be at least 990 (health check rollback target)
        // and at most 1010 (highest WebSocket block)
        let final_tip = reorg_manager.get_current_tip();
        assert!(
            (990..=1010).contains(&final_tip),
            "Final tip {} should be between 990 and 1010",
            final_tip
        );

        // The exact outcome depends on execution order, but state should be consistent
        let finalized = reorg_manager.get_finalized_block();
        assert!(finalized <= final_tip, "finalized {} > tip {}", finalized, final_tip);
    }

    /// Concurrent updates to the same block with different hashes (reorg detection).
    ///
    /// Multiple tasks sending blocks at the same height with different hashes
    /// should trigger proper reorg handling without corrupting state.
    #[tokio::test]
    async fn test_concurrent_same_height_different_hash_updates() {
        use tokio::task;

        const NUM_TASKS: usize = 10;

        let (reorg_manager, cache_manager) = setup_reorg_manager().await;
        let reorg_manager = Arc::new(reorg_manager);

        // Set initial tip
        reorg_manager.update_tip(1000, [0u8; 32]).await;

        // Populate cache
        for block_num in 995..=1000 {
            let header = make_test_header(block_num);
            cache_manager.insert_header(header).await;
        }

        // All tasks update to same block number with different hashes
        // (simulates receiving conflicting block notifications)
        let mut handles = vec![];
        for i in 0..NUM_TASKS {
            let rm = reorg_manager.clone();
            handles.push(task::spawn(async move {
                // Each task sends block 1000 with a unique hash
                #[allow(clippy::cast_possible_truncation)]
                rm.update_tip(1000, [i as u8; 32]).await;
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        // State should be consistent - one of the hashes should "win"
        let final_tip = reorg_manager.get_current_tip();
        assert_eq!(final_tip, 1000, "Tip should still be 1000");

        // Hash should be one of the submitted hashes (0-9)
        let final_hash = reorg_manager.get_current_head_hash();
        let hash_value = usize::from(final_hash[0]);
        assert!(hash_value < NUM_TASKS, "Hash should be from one of the tasks, got {}", hash_value);
    }

    /// Stress test: Mixed operations under high concurrency.
    ///
    /// Combines forward updates, rollbacks, finalized updates, and hash changes
    /// all happening concurrently.
    #[tokio::test]
    async fn test_stress_mixed_concurrent_operations() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use tokio::task;

        const NUM_ITERATIONS: usize = 5;
        const OPS_PER_ITERATION: usize = 20;

        for iteration in 0..NUM_ITERATIONS {
            let (reorg_manager, _cache_manager) = setup_reorg_manager().await;
            let reorg_manager = Arc::new(reorg_manager);

            // Set initial state
            reorg_manager.update_tip(1000, [100u8; 32]).await;

            let errors = Arc::new(AtomicUsize::new(0));
            let mut handles = vec![];

            for i in 0..OPS_PER_ITERATION {
                let rm = reorg_manager.clone();
                let errs = errors.clone();

                let handle = task::spawn(async move {
                    match i % 4 {
                        0 => {
                            // Forward update via WebSocket
                            let block = 1001 + (i as u64);
                            #[allow(clippy::cast_possible_truncation)]
                            rm.update_tip(block, [block as u8; 32]).await;
                        }
                        1 => {
                            // Health check forward
                            let block = 1000 + (i as u64);
                            rm.update_tip_number_only(block).await;
                        }
                        2 => {
                            // Health check rollback
                            let block = 990 + ((i % 10) as u64);
                            rm.update_tip_number_only(block).await;
                        }
                        3 => {
                            // Finalized update (valid range)
                            let finalized = 900 + ((i % 50) as u64);
                            rm.update_finalized_block(finalized).await;
                        }
                        _ => unreachable!(),
                    }

                    // Verify invariants after each operation
                    let tip = rm.get_current_tip();
                    let finalized = rm.get_finalized_block();
                    if finalized > tip && tip > 0 {
                        errs.fetch_add(1, AtomicOrdering::SeqCst);
                    }
                });
                handles.push(handle);
            }

            for handle in handles {
                let _ = handle.await;
            }

            let error_count = errors.load(AtomicOrdering::SeqCst);
            assert_eq!(
                error_count, 0,
                "Iteration {}: {} invariant violations",
                iteration, error_count
            );
        }
    }
}
