//! Checks what beacon nodes send. Without network access and without a clock.
//!
//! The calculations are from `helios-consensus-core`. It takes new blocks with fewer signatures
//! than two thirds, so this is checked here.

use alloy_primitives::{fixed_bytes, B256};
use helios_consensus_core::{
    apply_bootstrap, apply_finality_update, apply_optimistic_update, apply_update,
    calc_sync_period,
    consensus_spec::{ConsensusSpec, MainnetConsensusSpec as Spec},
    get_bits,
    types::{
        Bootstrap, FinalityUpdate, Fork, Forks, LightClientHeader, LightClientStore,
        OptimisticUpdate, SyncAggregate, Update,
    },
    verify_bootstrap, verify_finality_update, verify_optimistic_update, verify_update,
};
use std::time::Duration;

/// When the beacon chain started, in seconds since 1970.
const GENESIS_TIME: u64 = 1_606_824_023;

/// The signatures contain this hash, so they are not valid on another chain.
const GENESIS_ROOT: B256 =
    fixed_bytes!("4b363db94e286120d76eb905340fdd4e54bfe9f06bf33ff6cf5ad27f511bfe95");

const SECONDS_PER_SLOT: u64 = 12;

/// The hard forks of Ethereum. Each one changes what is signed, so the light client stops at the
/// first one that is missing here.
fn forks() -> Forks {
    let fork = |epoch, version: u8| Fork { epoch, fork_version: [version, 0, 0, 0].into() };
    Forks {
        genesis: fork(0, 0),
        altair: fork(74_240, 1),
        bellatrix: fork(144_896, 2),
        capella: fork(194_048, 3),
        deneb: fork(269_568, 4),
        electra: fork(364_032, 5),
        fulu: fork(411_392, 6),
        // Not decided yet
        gloas: fork(u64::MAX, 7),
    }
}

/// Returns the slot at this time, in seconds since 1970.
pub(super) fn slot_at(unix_seconds: u64) -> u64 {
    unix_seconds.saturating_sub(GENESIS_TIME) / SECONDS_PER_SLOT
}

/// Returns when this slot starts, since 1970.
pub(super) fn start_of_slot(slot: u64) -> Duration {
    Duration::from_secs(GENESIS_TIME + slot * SECONDS_PER_SLOT)
}

/// Returns the period of the sync committee that signs in this slot.
pub(super) fn period_of(slot: u64) -> u64 {
    calc_sync_period::<Spec>(slot)
}

/// A block of the execution chain that is signed by the sync committee.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ProvenBlock {
    pub(super) slot: u64,
    pub(super) number: u64,
    pub(super) hash: B256,
    pub(super) parent_hash: B256,
    pub(super) state_root: B256,
}

impl ProvenBlock {
    /// Fails for a block whose header does not contain these values.
    fn read(header: &LightClientHeader) -> Result<Self, Rejected> {
        let execution = header.execution().map_err(|()| Rejected::UnknownFormat)?;
        Ok(Self {
            slot: header.beacon().slot,
            number: *execution.block_number(),
            hash: *execution.block_hash(),
            parent_hash: *execution.parent_hash(),
            state_root: *execution.state_root(),
        })
    }
}

/// A committee signs for one period, and the next one is known before.
const PERIODS_IN_REACH: u64 = 1;

/// Why something from a beacon node is not used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(super) enum Rejected {
    #[error("not valid: {0}")]
    Invalid(String),
    #[error("only {0} of 512 signatures")]
    TooFewSignatures(u64),
    #[error("the format of the block is not supported, a newer version of Prism may be needed")]
    UnknownFormat,
}

impl Rejected {
    #[allow(clippy::needless_pass_by_value)]
    fn because(reason: impl ToString) -> Self {
        Self::Invalid(reason.to_string())
    }
}

/// Follows the chain from a starting point, with the signatures of the sync committees.
pub(super) struct Follower {
    store: LightClientStore<Spec>,
    /// The finalized block of the store. It is read before the store changes, so that an update in
    /// an unknown format cannot get in the way of others
    finalized: ProvenBlock,
    forks: Forks,
}

impl Follower {
    /// Starts at a finalized block. `checkpoint` is its hash in the beacon chain, and everything
    /// that follows depends on it.
    pub(super) fn new(bootstrap: &Bootstrap<Spec>, checkpoint: B256) -> Result<Self, Rejected> {
        let forks = forks();
        verify_bootstrap(bootstrap, checkpoint, &forks).map_err(Rejected::because)?;
        let finalized = ProvenBlock::read(&bootstrap.header())?;
        let mut store = LightClientStore::default();
        apply_bootstrap(&mut store, bootstrap);
        Ok(Self { store, finalized, forks })
    }

    /// Returns the finalized block that was reached.
    pub(super) fn finalized(&self) -> ProvenBlock {
        self.finalized
    }

    /// Takes over a finalized block that was read before the update, if the store has it now.
    fn set_finalized(&mut self, finalized: ProvenBlock) {
        if self.store.finalized_header.beacon().slot == finalized.slot {
            self.finalized = finalized;
        }
    }

    /// Returns the period whose update contains the next sync committee, if it is not known yet.
    /// Each committee signs for about 27 hours.
    pub(super) fn missing_period(&self) -> Option<u64> {
        let period = period_of(self.finalized.slot);
        self.store.next_sync_committee.is_none().then_some(period)
    }

    /// Returns `true` if the committee of this slot cannot be known, because nothing was finalized
    /// for more than a day. Then only a new start helps.
    pub(super) fn is_lost(&self, slot: u64) -> bool {
        period_of(slot) > period_of(self.finalized.slot) + PERIODS_IN_REACH
    }

    /// Takes the next sync committee from the update of a period. Returns `false` if the update is
    /// valid, but not good enough yet.
    pub(super) fn add_committee(
        &mut self,
        update: &Update<Spec>,
        slot: u64,
    ) -> Result<bool, Rejected> {
        verify_update(update, slot, &self.store, GENESIS_ROOT, &self.forks)
            .map_err(Rejected::because)?;
        Self::count_signatures(update.sync_aggregate())?;
        let finalized = ProvenBlock::read(&update.finalized_header())?;
        let before = (self.finalized, self.missing_period());
        apply_update(&mut self.store, update);
        self.set_finalized(finalized);
        Ok(before != (self.finalized, self.missing_period()))
    }

    /// Returns the newest block that the committee has signed.
    pub(super) fn add_head(
        &mut self,
        update: &OptimisticUpdate<Spec>,
        slot: u64,
    ) -> Result<ProvenBlock, Rejected> {
        verify_optimistic_update(update, slot, &self.store, GENESIS_ROOT, &self.forks)
            .map_err(Rejected::because)?;
        Self::count_signatures(update.sync_aggregate())?;
        let head = ProvenBlock::read(&update.attested_header())?;
        apply_optimistic_update(&mut self.store, update);
        Ok(head)
    }

    /// Returns the newest finalized block.
    pub(super) fn add_finalized(
        &mut self,
        update: &FinalityUpdate<Spec>,
        slot: u64,
    ) -> Result<ProvenBlock, Rejected> {
        verify_finality_update(update, slot, &self.store, GENESIS_ROOT, &self.forks)
            .map_err(Rejected::because)?;
        Self::count_signatures(update.sync_aggregate())?;
        let finalized = ProvenBlock::read(&update.finalized_header())?;
        apply_finality_update(&mut self.store, update);
        self.set_finalized(finalized);
        Ok(self.finalized)
    }

    fn count_signatures(aggregate: &SyncAggregate<Spec>) -> Result<(), Rejected> {
        let count = get_bits::<Spec>(&aggregate.sync_committee_bits);
        if count * 3 < Spec::sync_committee_size() * 2 {
            return Err(Rejected::TooFewSignatures(count));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{super::test_data::TestData, *};
    use helios_consensus_core::types::LightClientHeaderGloas;
    use serde_json::json;

    fn follower(data: &TestData) -> Follower {
        Follower::new(&data.bootstrap(), data.checkpoint()).unwrap()
    }

    /// One that knows the committee of the newest block.
    fn current(data: &TestData) -> Follower {
        let mut follower = follower(data);
        for update in data.updates() {
            assert_eq!(follower.add_committee(&update, data.slot()), Ok(true));
        }
        follower
    }

    #[test]
    fn test_the_chain_is_followed_over_a_change_of_the_committee() {
        let data = TestData::mainnet();
        let mut follower = follower(&data);
        let start = follower.finalized().slot;
        assert!(follower.missing_period().is_some());
        assert!(!follower.is_lost(data.slot()));
        assert!(follower.is_lost(data.slot() + 8192));

        // Signed by the next committee, which is not known yet
        assert!(follower.add_head(&data.optimistic_update(), data.slot()).is_err());

        let mut follower = current(&data);
        assert!(follower.finalized().slot > start);
        let head = follower.add_head(&data.optimistic_update(), data.slot()).unwrap();
        assert_eq!((head.number, head.hash), data.head());
        let finalized = follower.add_finalized(&data.finality_update(), data.slot()).unwrap();
        assert_eq!((finalized.number, finalized.hash), data.finalized());
        assert_eq!(follower.finalized(), finalized);

        // The next committee is known, but not the one after it
        assert_eq!(follower.missing_period(), None);
        assert!(!follower.is_lost(data.slot() + 8192));
        assert!(follower.is_lost(data.slot() + 2 * 8192));
    }

    /// The header that is planned for the hard fork Gloas has no number and no state root. It can
    /// be made from a real block already.
    #[test]
    fn test_blocks_in_an_unknown_format_change_nothing() {
        let data = TestData::mainnet();
        let header = LightClientHeader::Gloas(LightClientHeaderGloas::default());
        assert_eq!(ProvenBlock::read(&header), Err(Rejected::UnknownFormat));

        let mut follower = current(&data);
        let before = follower.finalized();
        follower.set_finalized(ProvenBlock { slot: before.slot + 1, ..before });
        assert_eq!(follower.finalized(), before);
    }

    #[test]
    fn test_another_starting_point_is_refused() {
        let data = TestData::mainnet();
        assert!(Follower::new(&data.bootstrap(), B256::repeat_byte(1)).is_err());
        let changed = data.with("/bootstrap/current_sync_committee/pubkeys/0", |all| {
            all["bootstrap"]["current_sync_committee"]["pubkeys"][1].clone()
        });
        assert!(Follower::new(&changed.bootstrap(), data.checkpoint()).is_err());
    }

    #[test]
    fn test_falsified_updates_are_refused() {
        let data = TestData::mainnet();
        let other_hash = json!(B256::repeat_byte(7));
        for field in ["block_hash", "parent_hash", "state_root", "receipts_root"] {
            let head = format!("/optimistic_update/attested_header/execution/{field}");
            let changed = data.with(&head, |_| other_hash.clone());
            assert!(current(&data).add_head(&changed.optimistic_update(), data.slot()).is_err());

            let finalized = format!("/finality_update/finalized_header/execution/{field}");
            let changed = data.with(&finalized, |_| other_hash.clone());
            assert!(current(&data).add_finalized(&changed.finality_update(), data.slot()).is_err());
        }
        // The signature is for another block
        let changed = data
            .with("/optimistic_update/attested_header/beacon/parent_root", |_| other_hash.clone());
        assert!(current(&data).add_head(&changed.optimistic_update(), data.slot()).is_err());

        let changed = data.with("/updates/0/next_sync_committee/pubkeys/0", |all| {
            all["updates"][0]["next_sync_committee"]["pubkeys"][1].clone()
        });
        let mut follower = follower(&data);
        assert!(follower.add_committee(&changed.updates()[0], data.slot()).is_err());
        assert!(follower.missing_period().is_some());
    }

    #[test]
    fn test_updates_from_the_future_are_refused() {
        let data = TestData::mainnet();
        assert!(current(&data).add_head(&data.optimistic_update(), data.slot() - 1).is_err());
    }

    #[test]
    fn test_two_thirds_have_to_sign() {
        let bits = |count: usize| {
            let mut aggregate = SyncAggregate::<Spec>::default();
            for index in 0..count {
                aggregate.sync_committee_bits.set(index, true).unwrap();
            }
            aggregate
        };
        assert_eq!(Follower::count_signatures(&bits(342)), Ok(()));
        assert_eq!(Follower::count_signatures(&bits(341)), Err(Rejected::TooFewSignatures(341)));
    }

    #[test]
    fn test_slots() {
        assert_eq!(slot_at(0), 0);
        assert_eq!(slot_at(GENESIS_TIME + 11), 0);
        assert_eq!(slot_at(GENESIS_TIME + 12), 1);
    }
}
