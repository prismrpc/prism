//! Tests for reorganizations: which cached blocks are dropped when the chain changes, and which
//! ones stay.

use prism_core::{
    cache::{
        reorg_manager::{Head, ReorgManager, ReorgManagerConfig},
        types::BlockHeader,
        CacheManager, CacheManagerConfig,
    },
    chain::ChainState,
    metrics::MetricsCollector,
};
use std::{sync::Arc, time::Duration};

/// Hash of a block on one of several competing chains.
fn hash(chain: u8, number: u64) -> [u8; 32] {
    let mut hash = [chain; 32];
    hash[..8].copy_from_slice(&number.to_be_bytes());
    hash
}

/// Block of a chain whose parent belongs to `parent_chain`.
fn head(chain: u8, number: u64, parent_chain: u8) -> Head {
    Head { number, hash: hash(chain, number), parent_hash: Some(hash(parent_chain, number - 1)) }
}

struct Setup {
    reorgs: ReorgManager,
    cache: Arc<CacheManager>,
    chain: Arc<ChainState>,
}

impl Setup {
    /// Prism has followed chain `A` from block 90 to 100 and cached these blocks.
    async fn new() -> Self {
        let chain = Arc::new(ChainState::new());
        let cache = Arc::new(
            CacheManager::new(&CacheManagerConfig::default(), Arc::clone(&chain)).unwrap(),
        );
        let reorgs = ReorgManager::new(
            ReorgManagerConfig::default(),
            Arc::clone(&chain),
            Arc::clone(&cache),
        );
        let setup = Self { reorgs, cache, chain };
        for number in 90..=100 {
            setup.reorgs.update_tip(number, hash(b'A', number)).await;
            setup.cache_block(b'A', number).await;
        }
        setup
    }

    async fn cache_block(&self, chain: u8, number: u64) {
        let header = BlockHeader {
            number,
            hash: hash(chain, number),
            parent_hash: hash(chain, number - 1),
            ..BlockHeader::default()
        };
        self.cache.insert_header(header).await;
    }

    /// Numbers of the blocks from 90 to 100 that are still cached.
    fn cached(&self) -> Vec<u64> {
        (90..=100).filter(|n| self.cache.get_header_by_number(*n).is_some()).collect()
    }
}

#[tokio::test]
async fn reorgs_are_counted() {
    let metrics = MetricsCollector::new().unwrap();
    let count = || {
        let output = metrics.get_prometheus_metrics();
        let line = output.lines().find(|line| line.starts_with("rpc_reorgs_detected_total "));
        line.map_or(0, |line| line.split(' ').nth(1).unwrap().parse::<u64>().unwrap())
    };
    let setup = Setup::new().await;
    let before = count();

    setup.reorgs.update_tip(101, hash(b'A', 101)).await;
    assert_eq!(count(), before, "a new block is no reorg");
    setup.reorgs.update_tip(101, hash(b'B', 101)).await;
    assert!(count() > before);
}

#[tokio::test]
async fn late_head_of_a_slower_provider_changes_nothing() {
    let setup = Setup::new().await;

    setup.reorgs.update_tip(99, hash(b'A', 99)).await;

    assert_eq!(setup.chain.current_tip_with_hash(), (100, hash(b'A', 100)));
    assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());
}

#[tokio::test]
async fn head_of_a_provider_that_is_far_behind_changes_nothing() {
    let setup = Setup::new().await;

    setup.reorgs.update_tip(40, hash(b'A', 40)).await;

    assert_eq!(setup.chain.current_tip(), 100);
    assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());
}

#[tokio::test]
async fn learning_the_hash_of_a_known_height_is_no_reorg() {
    let setup = Setup::new().await;

    // A response to a client shows block 101 before the WebSocket does
    assert!(setup.chain.update_tip_simple(101).await);
    setup.reorgs.update_tip(101, hash(b'A', 101)).await;

    assert_eq!(setup.chain.current_tip_with_hash(), (101, hash(b'A', 101)));
    assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());
}

#[tokio::test]
async fn missed_heads_drop_the_blocks_that_can_be_replaced() {
    let setup = Setup::new().await;

    // Blocks 98 to 102 were replaced or added while the WebSocket was down
    setup.reorgs.update_tip(103, hash(b'B', 103)).await;

    assert!(setup.cached().is_empty(), "still cached: {:?}", setup.cached());
}

#[tokio::test]
async fn impossible_block_number_does_not_block_reorg_handling() {
    let setup = Setup::new().await;

    setup.reorgs.update_tip_number_only(u64::MAX).await;
    let back = tokio::time::timeout(Duration::from_secs(5), async {
        setup.reorgs.update_tip_number_only(101).await;
        setup.reorgs.update_tip(102, hash(b'A', 102)).await;
    });

    assert!(back.await.is_ok(), "reorg handling is stuck");
}

#[tokio::test]
async fn next_block_changes_nothing() {
    let setup = Setup::new().await;

    setup.reorgs.update_head(head(b'A', 101, b'A')).await;

    assert_eq!(setup.chain.current_tip_with_hash(), (101, hash(b'A', 101)));
    assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());
}

#[tokio::test]
async fn replaced_block_with_the_same_parent_drops_only_this_block() {
    let setup = Setup::new().await;

    setup.reorgs.update_head(head(b'B', 100, b'A')).await;

    assert_eq!(setup.chain.current_tip_with_hash(), (100, hash(b'B', 100)));
    assert_eq!(setup.cached(), (90..=99).collect::<Vec<_>>());
}

#[tokio::test]
async fn reorg_to_a_lower_block_lowers_the_tip() {
    let setup = Setup::new().await;

    setup.reorgs.update_head(head(b'B', 98, b'A')).await;

    assert_eq!(setup.chain.current_tip_with_hash(), (98, hash(b'B', 98)));
    assert_eq!(setup.cached(), (90..=97).collect::<Vec<_>>());

    // The rest of the new chain is ordinary progress
    setup.cache_block(b'B', 98).await;
    setup.reorgs.update_head(head(b'B', 99, b'B')).await;
    assert_eq!(setup.chain.current_tip(), 99);
    assert_eq!(setup.cached(), (90..=98).collect::<Vec<_>>());
}

#[tokio::test]
async fn next_block_with_another_parent_is_a_reorg() {
    let setup = Setup::new().await;
    setup.reorgs.update_finalized_block(94).await;

    // Block 100 was replaced too, but its new head never arrived
    setup.reorgs.update_head(head(b'B', 101, b'B')).await;

    assert_eq!(setup.chain.current_tip_with_hash(), (101, hash(b'B', 101)));
    assert_eq!(setup.cached(), (90..=94).collect::<Vec<_>>(), "only finalized blocks are safe");
}

#[tokio::test]
async fn cached_block_is_compared_with_its_head() {
    let setup = Setup::new().await;

    // A client requested block 101 from a provider that was on another fork
    let header = BlockHeader { number: 101, hash: hash(b'B', 101), ..BlockHeader::default() };
    setup.cache.insert_header(header).await;
    setup.reorgs.update_head(head(b'A', 101, b'A')).await;

    assert!(setup.cache.get_header_by_number(101).is_none());
    assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());
}

#[tokio::test]
async fn cached_block_does_not_hide_missed_heads() {
    let setup = Setup::new().await;

    let header = BlockHeader { number: 103, hash: hash(b'B', 103), ..BlockHeader::default() };
    setup.cache.insert_header(header).await;
    setup.reorgs.update_head(head(b'B', 103, b'B')).await;

    assert!(setup.cached().is_empty(), "still cached: {:?}", setup.cached());
}

#[tokio::test]
async fn confirmed_blocks_stay_cached_after_missed_heads() {
    let setup = Setup::new().await;

    let known = head(b'A', 100, b'A');
    setup.reorgs.update_head_after(known, head(b'A', 110, b'A')).await;

    assert_eq!(setup.chain.current_tip_with_hash(), (110, hash(b'A', 110)));
    assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());
}

#[tokio::test]
async fn known_block_that_was_replaced_is_not_confirmed() {
    let setup = Setup::new().await;

    let known = head(b'B', 100, b'B');
    setup.reorgs.update_head_after(known, head(b'B', 110, b'B')).await;

    assert_eq!(setup.chain.current_tip_with_hash(), (110, hash(b'B', 110)));
    assert!(setup.cached().is_empty(), "still cached: {:?}", setup.cached());
}

#[tokio::test]
async fn finalized_blocks_are_never_rolled_back() {
    let setup = Setup::new().await;
    setup.reorgs.update_finalized_block(95).await;

    setup.reorgs.update_tip_number_only(50).await;
    setup.reorgs.update_head(head(b'B', 95, b'B')).await;

    assert_eq!(setup.chain.current_tip_with_hash(), (100, hash(b'A', 100)));
    assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());
}

#[tokio::test]
async fn roll_back_is_skipped_if_the_tip_moved_on() {
    let setup = Setup::new().await;

    setup.reorgs.roll_back(99, 97).await;
    assert_eq!(setup.chain.current_tip(), 100);

    setup.reorgs.roll_back(100, 97).await;
    assert_eq!(setup.chain.current_tip(), 97);
    assert_eq!(setup.cached(), (90..=96).collect::<Vec<_>>());
}
