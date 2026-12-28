//! The blocks that the light client has proven to be part of the chain.

use alloy_primitives::B256;
use lru::LruCache;
use parking_lot::{Mutex, RwLock};
use std::{collections::BTreeMap, num::NonZeroUsize};

/// How many blocks are remembered, about one week. One takes about 50 bytes.
const MAX_BLOCKS: usize = 50_000;

/// For how many blocks the state root is remembered.
const STATE_ROOTS: NonZeroUsize = NonZeroUsize::new(10_000).unwrap();

/// A block by its number and hash.
pub(crate) type BlockId = (u64, B256);

/// What is known about the block with a certain number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Proven {
    pub(crate) hash: B256,
    /// Whether it can never be replaced
    pub(crate) is_final: bool,
}

/// The new blocks contradict a finalized one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Contradiction;

/// Blocks that are linked with each other, from the newest that was proven back to older ones.
///
/// Those up to the finalized one can never be replaced. The others can, although this is rare: at
/// least two thirds of the sync committee have signed them, or a block after them.
pub(crate) struct ProvenBlocks {
    blocks: RwLock<Blocks>,
    /// By the hash of the block, so they are right even if the block is replaced
    state_roots: Mutex<LruCache<B256, B256>>,
}

impl Default for ProvenBlocks {
    fn default() -> Self {
        Self { blocks: RwLock::default(), state_roots: Mutex::new(LruCache::new(STATE_ROOTS)) }
    }
}

#[derive(Default)]
struct Blocks {
    hashes: BTreeMap<u64, B256>,
    finalized: u64,
}

impl Blocks {
    fn limit(&mut self) {
        while self.hashes.len() > MAX_BLOCKS {
            self.hashes.pop_first();
        }
    }

    /// Forgets the blocks from this number on.
    fn cut(&mut self, first: u64) {
        self.hashes.split_off(&first);
    }

    fn is_final(&self, number: u64) -> bool {
        number <= self.finalized && self.hashes.contains_key(&number)
    }
}

impl ProvenBlocks {
    /// Returns the proven block with this number.
    pub(crate) fn get(&self, number: u64) -> Option<Proven> {
        let blocks = self.blocks.read();
        let hash = *blocks.hashes.get(&number)?;
        Some(Proven { hash, is_final: number <= blocks.finalized })
    }

    /// Returns `true` if this block is proven.
    pub(crate) fn contains(&self, (number, hash): BlockId) -> bool {
        self.get(number).is_some_and(|proven| proven.hash == hash)
    }

    /// Returns `true` if another block is proven for this number.
    pub(crate) fn has_other(&self, (number, hash): BlockId) -> bool {
        self.get(number).is_some_and(|proven| proven.hash != hash)
    }

    /// Returns the newest finalized block.
    pub(crate) fn finalized(&self) -> Option<BlockId> {
        let blocks = self.blocks.read();
        Some((blocks.finalized, *blocks.hashes.get(&blocks.finalized)?))
    }

    /// Returns the newest block, unless it is finalized. Then newer ones exist that are not proven.
    pub(crate) fn newest(&self) -> Option<BlockId> {
        let blocks = self.blocks.read();
        let (number, hash) = blocks.hashes.last_key_value()?;
        (*number > blocks.finalized).then_some((*number, *hash))
    }

    /// Returns the root of the state after the block with this hash, if it is known.
    pub(crate) fn state_root(&self, block: &B256) -> Option<B256> {
        self.state_roots.lock().get(block).copied()
    }

    /// Remembers the state root of a block. It has to be from a header with this hash.
    pub(crate) fn remember_state_root(&self, block: B256, state_root: B256) {
        self.state_roots.lock().put(block, state_root);
    }

    /// Returns the oldest block of the chain that ends with the newest one.
    pub(crate) fn oldest(&self) -> Option<u64> {
        self.blocks.read().hashes.first_key_value().map(|(number, _)| *number)
    }

    /// Adds a new block after a known parent, and forgets the blocks that it replaces.
    ///
    /// Returns `false` if the parent is not known. Then nothing changes, and the blocks in between
    /// are needed, see [`Self::replace_after_finalized`].
    pub(crate) fn add_head(&self, (number, hash): BlockId, parent: B256) -> bool {
        let mut blocks = self.blocks.write();
        if blocks.hashes.get(&number) == Some(&hash) {
            return true;
        }
        let has_parent =
            number.checked_sub(1).and_then(|number| blocks.hashes.get(&number)) == Some(&parent);
        if !has_parent || blocks.is_final(number) {
            return false;
        }
        blocks.cut(number);
        blocks.hashes.insert(number, hash);
        blocks.limit();
        true
    }

    /// Replaces all blocks after the finalized one with a head and blocks before it.
    ///
    /// If finalized blocks are among the new ones, they have to be the same.
    pub(crate) fn replace_after_finalized(
        &self,
        head: BlockId,
        before: &[BlockId],
    ) -> Result<(), Contradiction> {
        let mut blocks = self.blocks.write();
        let new = || before.iter().copied().chain([head]);
        if new().any(|(number, hash)| {
            blocks.is_final(number) && blocks.hashes.get(&number) != Some(&hash)
        }) {
            return Err(Contradiction);
        }
        let first = blocks.finalized + 1;
        blocks.cut(first);
        blocks.hashes.extend(new());
        blocks.limit();
        Ok(())
    }

    /// Adds blocks before the oldest one.
    pub(crate) fn add_older(&self, older: &[BlockId]) {
        let mut blocks = self.blocks.write();
        for (number, hash) in older {
            blocks.hashes.entry(*number).or_insert(*hash);
        }
        blocks.limit();
    }

    /// Marks a block and those before it as finalized.
    pub(crate) fn finalize(&self, (number, hash): BlockId) -> Result<(), Contradiction> {
        let mut blocks = self.blocks.write();
        if number <= blocks.finalized {
            let known = blocks.hashes.get(&number);
            return if known.is_none_or(|known| *known == hash) {
                Ok(())
            } else {
                Err(Contradiction)
            };
        }
        let first = blocks.finalized + 1;
        match blocks.hashes.get(&number) {
            Some(known) if *known == hash => {}
            // Those after the last finalized one belong to another chain
            Some(_) => blocks.cut(first),
            // Nobody knows if the ones before it belong to the same chain. The ones after it are
            // signed as well
            None => blocks.hashes.retain(|other, _| *other < first || *other > number),
        }
        blocks.hashes.insert(number, hash);
        blocks.finalized = number;
        Ok(())
    }

    /// Forgets the blocks that can be replaced, because nothing new is known about them.
    pub(crate) fn forget_after_finalized(&self) {
        let mut blocks = self.blocks.write();
        let first = blocks.finalized + 1;
        blocks.cut(first);
    }

    /// Forgets everything.
    pub(crate) fn clear(&self) {
        *self.blocks.write() = Blocks::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl ProvenBlocks {
        pub(crate) fn hash(&self, number: u64) -> Option<B256> {
            self.get(number).map(|proven| proven.hash)
        }

        pub(crate) fn is_final(&self, number: u64) -> bool {
            self.get(number).is_some_and(|proven| proven.is_final)
        }
    }

    fn block(number: u64, chain: u8) -> BlockId {
        let mut hash = B256::repeat_byte(chain);
        hash[..8].copy_from_slice(&number.to_be_bytes());
        (number, hash)
    }

    fn add(blocks: &ProvenBlocks, number: u64, chain: u8, parent: u8) -> bool {
        blocks.add_head(block(number, chain), block(number - 1, parent).1)
    }

    #[test]
    fn test_a_head_needs_its_parent() {
        let blocks = ProvenBlocks::default();
        assert!(!add(&blocks, 10, 1, 1));
        blocks.finalize(block(9, 1)).unwrap();
        assert!(add(&blocks, 10, 1, 1));
        assert!(add(&blocks, 10, 1, 1));
        assert!(!add(&blocks, 12, 1, 1));
        assert_eq!(blocks.hash(10), Some(block(10, 1).1));
        assert_eq!(blocks.hash(12), None);
        assert!(blocks.is_final(9) && !blocks.is_final(10) && !blocks.is_final(8));
    }

    #[test]
    fn test_a_reorg_replaces_the_blocks_from_there_on() {
        let blocks = ProvenBlocks::default();
        blocks.finalize(block(9, 1)).unwrap();
        for number in 10..=13 {
            assert!(add(&blocks, number, 1, 1));
        }
        assert!(add(&blocks, 11, 2, 1));
        assert_eq!(blocks.hash(11), Some(block(11, 2).1));
        assert_eq!(blocks.hash(12), None);
        // A longer chain whose fork is not known
        assert!(!add(&blocks, 12, 3, 3));
        blocks
            .replace_after_finalized(block(12, 3), &[block(9, 1), block(10, 3), block(11, 3)])
            .unwrap();
        assert_eq!(blocks.hash(10), Some(block(10, 3).1));
        assert_eq!(blocks.hash(12), Some(block(12, 3).1));
    }

    #[test]
    fn test_finalized_blocks_are_never_replaced() {
        let blocks = ProvenBlocks::default();
        blocks.finalize(block(9, 1)).unwrap();
        assert!(add(&blocks, 10, 1, 1));
        blocks.finalize(block(10, 1)).unwrap();
        assert!(!add(&blocks, 10, 2, 1));
        assert_eq!(
            blocks.replace_after_finalized(block(11, 2), &[block(10, 2)]),
            Err(Contradiction)
        );
        assert_eq!(blocks.finalize(block(9, 2)), Err(Contradiction));
        assert_eq!(blocks.finalize(block(9, 1)), Ok(()));
        assert_eq!(blocks.finalized(), Some(block(10, 1)));
        // Not known, so nothing contradicts it
        assert_eq!(blocks.finalize(block(5, 2)), Ok(()));
    }

    #[test]
    fn test_another_finalized_block_replaces_those_that_were_not_final() {
        let blocks = ProvenBlocks::default();
        blocks.finalize(block(9, 1)).unwrap();
        for number in 10..=13 {
            assert!(add(&blocks, number, 1, 1));
        }
        blocks.finalize(block(12, 2)).unwrap();
        assert_eq!((blocks.hash(10), blocks.hash(13)), (None, None));
        assert!(blocks.is_final(12) && !blocks.is_final(11) && blocks.is_final(9));
    }

    /// This happens if no provider can prove the blocks in between.
    #[test]
    fn test_newer_blocks_stay_if_the_finalized_one_was_not_known() {
        let blocks = ProvenBlocks::default();
        blocks.finalize(block(9, 1)).unwrap();
        blocks.replace_after_finalized(block(20, 1), &[]).unwrap();
        blocks.finalize(block(15, 1)).unwrap();
        assert_eq!(blocks.hash(20), Some(block(20, 1).1));
        assert!(add(&blocks, 21, 1, 1));
        blocks.finalize(block(25, 1)).unwrap();
        assert_eq!((blocks.hash(20), blocks.hash(21)), (None, None));
        assert!(blocks.is_final(15) && blocks.is_final(25));
    }

    #[test]
    fn test_older_blocks_and_the_limit() {
        let blocks = ProvenBlocks::default();
        blocks.finalize(block(100_000, 1)).unwrap();
        let older: Vec<_> = (40_000..100_000).map(|number| block(number, 1)).collect();
        blocks.add_older(&older);
        assert_eq!(blocks.oldest(), Some(100_001 - MAX_BLOCKS as u64));
        assert!(blocks.is_final(99_999));
        blocks.clear();
        assert_eq!(blocks.finalized(), None);
    }
}
