//! Proves which blocks are part of the Ethereum mainnet, with the signatures of its validators.
//!
//! A light client does not run the chain. It follows the sync committee: 512 validators that sign
//! every new block, and that change about every 27 hours. Each committee also signs the next one,
//! so one trusted starting point is enough to check everything after it. This takes a few
//! milliseconds and a few kilobytes for each block.
//!
//! [`crate::verification`] compares the blocks in the answers of all providers with the proven
//! hashes. The content of a block is checked against its hash there, so both together show that a
//! block, its transactions and its receipts are part of the chain.
//!
//! # Who has to be trusted
//!
//! - **The starting point.** By default, several independent services have to name the same
//!   finalized block. It can also be set in the configuration.
//! - **Two thirds of the sync committee.** If they lie together, a wrong block can be proven.
//! - **Not the beacon nodes.** They can hold back data, but they cannot falsify it.
//! - **Not the providers that prove older blocks.** Their proof is checked against a proven block.
//!
//! # If something does not work
//!
//! Then no new blocks are proven, and their answers are used as without the light client. It never
//! stops a request. Finalized blocks stay proven. The others are forgotten after a while, because
//! they can have been replaced.

mod beacon;
mod follower;
mod history;
#[cfg(test)]
mod test_data;
#[cfg(test)]
mod tests;

use crate::{
    cache::reorg_manager::ReorgManager,
    metrics::record_proven_block,
    types::JsonRpcRequest,
    upstream::UpstreamManager,
    verification::proven::{BlockId, Contradiction},
};
use alloy_primitives::B256;
use beacon::{Beacon, BeaconError};
use follower::{Follower, ProvenBlock};
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::broadcast, task::JoinHandle, time::timeout};
use tracing::{debug, error, info, warn};
use url::Url;

/// Time until the next attempt if there is no starting point.
const RESTART_DELAY: Duration = Duration::from_secs(30);

/// Time until the next attempt if a block is expected at any moment.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How long after the start of the next slot the signatures for a block are usually available.
const SIGNATURE_DELAY: Duration = Duration::from_secs(3);

/// Blocks are finalized once per epoch.
const SLOTS_PER_EPOCH: u64 = 32;

/// Without a new block for this many slots, 2 minutes, the blocks that are not finalized count as
/// unknown.
const MAX_SLOTS_BEHIND: u64 = 10;

/// Longest time between two steps, also if the clock of the server was changed.
const MAX_DELAY: Duration = Duration::from_secs(15);

/// After this many slots without a block, the other beacon nodes are asked as well.
const SLOTS_UNTIL_OTHER_NODES: u64 = 3;

/// A starting point that is older than two weeks is not safe: validators that have left since then
/// can sign another chain without a loss.
const MAX_START_AGE: u64 = 14 * 24 * 3600 / 12;

/// How many services have to name the same block, unless fewer are configured.
const MIN_VOTES: usize = 3;

/// How many blocks are proven with one request to a provider. The answer has about 3.5 MB.
const BLOCKS_PER_PROOF: u64 = 1000;

/// How long a provider is not asked for proofs after it failed, and how long to wait if all did.
const PROOF_PAUSE: Duration = Duration::from_secs(600);

/// How long a provider may take for a proof, and how many are asked for one. New blocks have to
/// wait for this.
const PROOF_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PROOF_ATTEMPTS: usize = 3;

/// How often the next sync committee is requested while it is not known. It is known soon after
/// the change, and needed one day later.
const COMMITTEE_INTERVAL: Duration = Duration::from_secs(300);

/// Settings for the light client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LightClientConfig {
    /// Whether the blocks of Ethereum mainnet are proven. Defaults to `false`.
    pub enabled: bool,

    /// Beacon nodes with the light client API. The first one that works is used. They do not have
    /// to be trusted. Defaults to public ones.
    pub beacon_urls: Vec<String>,

    /// Services that name the starting point, a finalized block. At least three have to agree, or
    /// all if there are fewer, and more than half of those that answer. Defaults to public ones.
    pub checkpoint_urls: Vec<String>,

    /// The starting point: the hash of a finalized block of the beacon chain, not older than two
    /// weeks. `checkpoint_urls` are not used then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
}

impl Default for LightClientConfig {
    fn default() -> Self {
        let list = |urls: &[&str]| urls.iter().map(ToString::to_string).collect();
        Self {
            enabled: false,
            beacon_urls: list(&[
                "https://ethereum-beacon-api.publicnode.com",
                "https://lodestar-mainnet.chainsafe.io",
                "https://ethereum.operationsolarstorm.org",
            ]),
            checkpoint_urls: list(&[
                "https://beaconstate.ethstaker.cc",
                "https://beaconstate-mainnet.chainsafe.io",
                "https://checkpointz.pietjepuk.net",
                "https://mainnet.checkpoint.sigp.io",
                "https://mainnet-checkpoint-sync.attestant.io",
                "https://mainnet-checkpoint-sync.stakely.io",
                "https://sync.invis.tools",
                "https://sync-mainnet.beaconcha.in",
            ]),
            checkpoint: None,
        }
    }
}

impl LightClientConfig {
    /// Checks the settings, if the light client is enabled.
    ///
    /// # Errors
    ///
    /// Returns a description of the first problem.
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        let has_checkpoint = self.checkpoint()?.is_some();
        for (name, urls, is_needed) in [
            ("beacon_urls", &self.beacon_urls, true),
            ("checkpoint_urls", &self.checkpoint_urls, !has_checkpoint),
        ] {
            if urls.is_empty() && is_needed {
                return Err(format!("light_client.{name} must not be empty"));
            }
            let is_http = |url: &String| {
                Url::parse(url).is_ok_and(|url| ["http", "https"].contains(&url.scheme()))
            };
            if let Some(index) = urls.iter().position(|url| !is_http(url)) {
                return Err(format!("light_client.{name}[{index}] is not an HTTP URL"));
            }
        }
        Ok(())
    }

    fn checkpoint(&self) -> Result<Option<B256>, String> {
        let parse = |text: &String| {
            text.parse()
                .map_err(|_| "light_client.checkpoint is not a block hash".to_string())
        };
        self.checkpoint.as_ref().map(parse).transpose()
    }
}

/// Starts to prove blocks in the background, until the shutdown.
///
/// # Errors
///
/// Returns a description if the settings are not valid.
pub fn start(
    config: &LightClientConfig,
    upstream_manager: Arc<UpstreamManager>,
    reorg_manager: Arc<ReorgManager>,
    mut shutdown_rx: broadcast::Receiver<()>,
) -> Result<JoinHandle<()>, String> {
    let mut client = LightClient::new(config, upstream_manager, reorg_manager)?;
    Ok(tokio::spawn(async move {
        info!("light client started");
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => break,
                delay = client.step() => {
                    tokio::select! {
                        _ = shutdown_rx.recv() => break,
                        () = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
        info!("light client stopped");
    }))
}

/// Returns the time since 1970.
fn unix_time() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

/// Why the light client cannot start.
#[derive(Debug, thiserror::Error)]
enum StartError {
    #[error("not enough services name the same starting point")]
    NoCheckpoint,
    #[error("no beacon node has valid data for the starting point")]
    NoBeaconNode,
    #[error("the finalized blocks contradict those that were proven before")]
    Contradiction,
}

struct LightClient {
    beacons: Vec<Beacon>,
    /// The one that worked last
    current: usize,
    checkpoint_services: Vec<Beacon>,
    checkpoint: Option<B256>,
    upstream_manager: Arc<UpstreamManager>,
    reorg_manager: Arc<ReorgManager>,
    clock: fn() -> Duration,
    follower: Option<Follower>,
    head: Option<ProvenBlock>,
    /// Slot of the last request for a finalized block
    asked_for_finalized: u64,
    asked_for_committee: Option<Instant>,
    /// Providers that could not prove older blocks, and when
    without_proofs: HashMap<Arc<str>, Instant>,
    /// Whether the log says that no blocks are proven
    has_warned: bool,
}

impl LightClient {
    fn new(
        config: &LightClientConfig,
        upstream_manager: Arc<UpstreamManager>,
        reorg_manager: Arc<ReorgManager>,
    ) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("prism/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| format!("cannot create the HTTP client: {error}"))?;
        let list = |urls: &[String]| -> Vec<_> {
            urls.iter().map(|url| Beacon::new(client.clone(), url)).collect()
        };
        Ok(Self {
            beacons: list(&config.beacon_urls),
            current: 0,
            checkpoint_services: list(&config.checkpoint_urls),
            checkpoint: config.checkpoint()?,
            upstream_manager,
            reorg_manager,
            clock: unix_time,
            follower: None,
            head: None,
            asked_for_finalized: 0,
            asked_for_committee: None,
            without_proofs: HashMap::new(),
            has_warned: false,
        })
    }

    fn slot(&self) -> u64 {
        follower::slot_at((self.clock)().as_secs())
    }

    /// Does what is due, and returns the time until the next step.
    async fn step(&mut self) -> Duration {
        let slot = self.slot();
        if self.follower.as_ref().is_none_or(|follower| follower.is_lost(slot)) {
            if let Err(error) = self.start_over().await {
                self.upstream_manager.proven_blocks().forget_after_finalized();
                self.head = None;
                self.warn(&error);
                return RESTART_DELAY;
            }
        }
        self.update_committee(slot).await;
        let result = match self.update_finalized(slot).await {
            Ok(()) => self.update_head(slot).await,
            error => error,
        };
        if result.is_err() {
            error!(
                "the light client has proven two different finalized blocks for the same height, \
                 starting over"
            );
            self.upstream_manager.proven_blocks().clear();
            (self.follower, self.head) = (None, None);
            return RESTART_DELAY;
        }

        let behind = slot.saturating_sub(self.head.map_or(0, |head| head.slot));
        if behind > MAX_SLOTS_BEHIND {
            self.upstream_manager.proven_blocks().forget_after_finalized();
            self.warn(
                &"no beacon node has a valid new block, or the clock of this server is wrong",
            );
            return POLL_INTERVAL;
        }
        if std::mem::take(&mut self.has_warned) {
            info!("the light client proves new blocks again");
        }
        self.extend_history().await;
        self.time_until_next_head()
    }

    /// Logs that nothing is proven, but only once until it works again.
    fn warn(&mut self, reason: &(impl std::fmt::Display + ?Sized)) {
        if !std::mem::replace(&mut self.has_warned, true) {
            warn!(
                %reason,
                "the light client cannot prove new blocks, answers are used without it"
            );
        }
    }

    /// The signatures for a block are in the next one, so they are not available before.
    fn time_until_next_head(&self) -> Duration {
        let now = (self.clock)();
        let Some(head) = self.head else {
            return POLL_INTERVAL;
        };
        let expected = follower::start_of_slot(head.slot + 2) + SIGNATURE_DELAY;
        expected.saturating_sub(now).clamp(POLL_INTERVAL, MAX_DELAY)
    }

    /// Finds a starting point, and follows the committees from there.
    async fn start_over(&mut self) -> Result<(), StartError> {
        let checkpoint = match self.checkpoint {
            Some(checkpoint) => checkpoint,
            None => self.vote().await.ok_or(StartError::NoCheckpoint)?,
        };
        let slot = self.slot();
        for index in self.order() {
            let beacon = self.beacons[index].clone();
            let follower = match Self::follow_from(&beacon, checkpoint, slot).await {
                Ok(follower) => follower,
                Err(error) => {
                    debug!(beacon = beacon.name(), %error, "beacon node cannot be used for the start");
                    continue;
                }
            };
            if follower.is_lost(slot) {
                debug!(beacon = beacon.name(), "beacon node does not have the newest committees");
                continue;
            }
            let finalized = follower.finalized();
            let proven = self.upstream_manager.proven_blocks();
            let is_known = proven.contains((finalized.number, finalized.hash));
            if proven.finalize((finalized.number, finalized.hash)).is_err() {
                proven.clear();
                return Err(StartError::Contradiction);
            }
            proven.remember_state_root(finalized.hash, finalized.state_root);
            info!(
                %checkpoint,
                block = finalized.number,
                beacon = beacon.name(),
                "light client has a starting point"
            );
            record_proven_block("finalized", finalized.number);
            self.current = index;
            self.follower = Some(follower);
            self.head = None;
            self.asked_for_finalized = 0;
            self.confirm(&[(finalized.number, finalized.hash)], is_known).await;
            return Ok(());
        }
        Err(StartError::NoBeaconNode)
    }

    /// Checks a starting point, and all changes of the committee since then.
    async fn follow_from(
        beacon: &Beacon,
        checkpoint: B256,
        slot: u64,
    ) -> Result<Follower, BeaconError> {
        let mut follower = Follower::new(&beacon.bootstrap(checkpoint).await?, checkpoint)?;
        if slot.saturating_sub(follower.finalized().slot) > MAX_START_AGE {
            warn!(%checkpoint, "the starting point of the light client is older than two weeks");
        }
        let last = follower::period_of(slot);
        for period in follower::period_of(follower.finalized().slot)..=last {
            let result = match beacon.update(period).await {
                Ok(update) => follower.add_committee(&update, slot).map_err(Into::into),
                Err(error) => Err(error),
            };
            match result {
                Ok(_) => {}
                // The next committee is only needed later, see `update_committee`
                Err(error) if period == last => debug!(%error, period, "no update for this period"),
                Err(error) => return Err(error),
            }
        }
        Ok(follower)
    }

    /// Asks all services for the newest finalized block, and returns the one that enough of them
    /// name.
    async fn vote(&self) -> Option<B256> {
        let services = &self.checkpoint_services;
        let answers = join_all(services.iter().map(Beacon::finalized_root)).await;
        let mut votes: BTreeMap<B256, usize> = BTreeMap::new();
        for (service, answer) in services.iter().zip(answers) {
            match answer {
                Ok(root) => *votes.entry(root).or_default() += 1,
                Err(error) => debug!(service = service.name(), %error, "no starting point"),
            }
        }
        let count: usize = votes.values().sum();
        let (root, agreed) = votes.into_iter().max_by_key(|(_, votes)| *votes)?;
        debug!(%root, agreed, count, "services named a starting point");
        (agreed >= MIN_VOTES.min(services.len()) && agreed * 2 > count).then_some(root)
    }

    /// Returns the beacon nodes in the order in which they are asked.
    fn order(&self) -> Vec<usize> {
        let count = self.beacons.len();
        (0..count).map(|offset| (self.current + offset) % count).collect()
    }

    /// Loads the next sync committee if it is not known.
    async fn update_committee(&mut self, slot: u64) {
        let is_too_early =
            self.asked_for_committee.is_some_and(|last| last.elapsed() < COMMITTEE_INTERVAL);
        let order = self.order();
        let Some(follower) = self.follower.as_mut().filter(|_| !is_too_early) else {
            return;
        };
        let Some(period) = follower.missing_period() else {
            return;
        };
        self.asked_for_committee = Some(Instant::now());
        for index in order {
            let beacon = &self.beacons[index];
            let result = match beacon.update(period).await {
                Ok(update) => follower.add_committee(&update, slot).map_err(Into::into),
                Err(error) => Err(error),
            };
            match result {
                Ok(_) if follower.missing_period().is_none() => return,
                Ok(_) => {}
                Err(error) => debug!(beacon = beacon.name(), %error, "no next sync committee"),
            }
        }
    }

    /// Loads the newest finalized block once per epoch.
    async fn update_finalized(&mut self, slot: u64) -> Result<(), Contradiction> {
        let order = self.order();
        let Some(follower) = self.follower.as_mut() else {
            return Ok(());
        };
        // It is finalized two epochs later at the earliest
        // The last request is in the future if the clock was changed
        let was_asked = (self.asked_for_finalized..self.asked_for_finalized + SLOTS_PER_EPOCH / 4)
            .contains(&slot);
        if slot < follower.finalized().slot + 3 * SLOTS_PER_EPOCH || was_asked {
            return Ok(());
        }
        self.asked_for_finalized = slot;
        let before = follower.finalized().slot;
        for index in order {
            let beacon = &self.beacons[index];
            let result = match beacon.finality_update().await {
                Ok(update) => follower.add_finalized(&update, slot).map_err(Into::into),
                Err(error) => Err(error),
            };
            match result {
                Ok(finalized) if finalized.slot > before => {
                    let block = (finalized.number, finalized.hash);
                    let proven = self.upstream_manager.proven_blocks();
                    let is_known = proven.contains(block);
                    proven.finalize(block)?;
                    proven.remember_state_root(finalized.hash, finalized.state_root);
                    debug!(block = finalized.number, "finalized block proven");
                    record_proven_block("finalized", finalized.number);
                    self.confirm(&[block], is_known).await;
                    self.reorg_manager.update_finalized_block(finalized.number).await;
                    return Ok(());
                }
                Ok(_) => {}
                Err(error) => {
                    debug!(beacon = beacon.name(), %error, "no finalized block");
                }
            }
        }
        Ok(())
    }

    /// Loads the newest block that is signed.
    async fn update_head(&mut self, slot: u64) -> Result<(), Contradiction> {
        let last = self.head.map_or(0, |head| head.slot);
        let mut newest: Option<(usize, ProvenBlock)> = None;
        for index in self.order() {
            let Some(follower) = self.follower.as_mut() else {
                return Ok(());
            };
            let beacon = &self.beacons[index];
            let result = match beacon.optimistic_update().await {
                Ok(update) => follower.add_head(&update, slot).map_err(Into::into),
                Err(error) => Err(error),
            };
            match result {
                Ok(head) => {
                    if head.slot > newest.map_or(last, |(_, newest)| newest.slot) {
                        newest = Some((index, head));
                    }
                    // A slot can be empty, so this is normal
                    let newest = newest.map_or(last, |(_, newest)| newest.slot);
                    if slot.saturating_sub(newest) <= SLOTS_UNTIL_OTHER_NODES {
                        break;
                    }
                }
                Err(error) => debug!(beacon = beacon.name(), %error, "no new block"),
            }
        }
        let Some((index, head)) = newest else {
            return Ok(());
        };
        self.current = index;
        self.head = Some(head);
        self.add_head(head).await
    }

    /// Adds a new block, and those before it that are missing or were replaced.
    async fn add_head(&mut self, head: ProvenBlock) -> Result<(), Contradiction> {
        let id = (head.number, head.hash);
        let upstream_manager = Arc::clone(&self.upstream_manager);
        let proven = upstream_manager.proven_blocks();
        let finalized = proven.finalized().map_or(0, |(number, _)| number);
        if head.number <= finalized {
            return Ok(());
        }
        proven.remember_state_root(head.hash, head.state_root);
        let (mut new, mut is_linked) = (Vec::new(), true);
        if !proven.add_head(id, head.parent_hash) {
            let first = finalized.max(head.number.saturating_sub(history::LENGTH));
            // Without the ones in between, the new block is still proven
            let before = self.prove(&head, first, head.number).await;
            is_linked = before.is_some();
            new = before.unwrap_or_default();
            proven.replace_after_finalized(id, &new)?;
        }
        new.push(id);
        debug!(block = head.number, with = new.len(), "block proven");
        record_proven_block("head", head.number);
        self.confirm(&new, is_linked).await;
        Ok(())
    }

    /// Removes other blocks at these heights from the cache, and also what a reorg can have
    /// replaced before them, unless those blocks are proven as well.
    async fn confirm(&self, blocks: &[BlockId], is_linked: bool) {
        let blocks: Vec<_> = blocks.iter().map(|(number, hash)| (*number, hash.0)).collect();
        self.reorg_manager.confirm_blocks(&blocks, is_linked).await;
    }

    /// Proves some more of the blocks before the first one, until all that the newest state
    /// contains are known.
    async fn extend_history(&mut self) {
        let oldest = self.upstream_manager.proven_blocks().oldest();
        let Some((head, oldest)) = self.head.zip(oldest) else {
            return;
        };
        let limit = head.number.saturating_sub(history::LENGTH);
        // The limit rises with each block, so a few are not worth another request
        if oldest <= limit + BLOCKS_PER_PROOF / 4 {
            return;
        }
        let first = limit.max(oldest.saturating_sub(BLOCKS_PER_PROOF));
        if let Some(older) = self.prove(&head, first, oldest).await {
            self.upstream_manager.proven_blocks().add_older(&older);
            self.confirm(&older, true).await;
            if first == limit {
                info!(first, "light client has proven all blocks of the last day");
            } else {
                debug!(first, "light client has proven older blocks");
            }
        }
    }

    /// Lets the providers prove the blocks from `first` up to, but not including, `end`. Returns
    /// `None` if nobody can.
    async fn prove(&mut self, anchor: &ProvenBlock, first: u64, end: u64) -> Option<Vec<BlockId>> {
        let numbers: Vec<_> = (first..end).collect();
        let mut blocks = Vec::with_capacity(numbers.len());
        for part in numbers.chunks(usize::try_from(BLOCKS_PER_PROOF).unwrap_or(1)) {
            blocks.extend(self.prove_part(anchor, part).await?);
        }
        Some(blocks)
    }

    async fn prove_part(&mut self, anchor: &ProvenBlock, numbers: &[u64]) -> Option<Vec<BlockId>> {
        self.without_proofs.retain(|_, failed| failed.elapsed() < PROOF_PAUSE);
        let params = Some(history::params(anchor, numbers));
        let request = JsonRpcRequest::new("eth_getProof", params, 1.into());
        let mut upstreams = self.upstream_manager.get_healthy_upstreams().await;
        upstreams.retain(|upstream| !self.without_proofs.contains_key(&upstream.config().name));
        upstreams.sort_by_key(|upstream| upstream.should_be_avoided());
        let has_upstreams = !upstreams.is_empty();
        for upstream in upstreams.into_iter().take(MAX_PROOF_ATTEMPTS) {
            let error = match timeout(PROOF_TIMEOUT, upstream.send(&request)).await {
                Ok(Ok(response)) => {
                    let answer = response.result.unwrap_or_default();
                    match history::verify(anchor, numbers, answer) {
                        Ok(blocks) => return Some(blocks),
                        Err(error) => error,
                    }
                }
                Ok(Err(error)) => error.to_string(),
                Err(_) => "timeout".to_string(),
            };
            let name = Arc::clone(&upstream.config().name);
            debug!(upstream = %name, error, "provider cannot prove older blocks");
            self.without_proofs.insert(name, Instant::now());
        }
        if has_upstreams {
            info!(
                "no provider can prove older blocks for the light client, so only new and finalized \
                 ones are proven. It needs eth_getProof for the newest blocks"
            );
        }
        None
    }
}
