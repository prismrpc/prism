//! Loads the data for the light client from beacon nodes. Nothing here is trusted.

use super::follower::Rejected;
use crate::{
    upstream::{errors::UpstreamError, http_client::read_limited},
    utils::mask_url,
};
use alloy_primitives::B256;
use helios_consensus_core::{
    consensus_spec::MainnetConsensusSpec as Spec,
    types::{Bootstrap, FinalityUpdate, OptimisticUpdate, Update},
};
use reqwest::{header::ACCEPT, Client, StatusCode};
use serde::{de::DeserializeOwned, Deserialize};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

/// The largest answers have about 60 KB.
const MAX_SIZE: usize = 1024 * 1024;

/// Why a beacon node could not be used. The texts do not contain its URL.
#[derive(Debug, thiserror::Error)]
pub(super) enum BeaconError {
    #[error("not reachable: {0}")]
    Unreachable(UpstreamError),
    #[error("status {0}")]
    Status(StatusCode),
    #[error("answer cannot be read: {0}")]
    Unreadable(serde_json::Error),
    #[error("answer is empty")]
    Empty,
    #[error(transparent)]
    Rejected(#[from] Rejected),
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

/// A beacon node, or a service that only names finalized blocks.
#[derive(Clone)]
pub(super) struct Beacon {
    client: Client,
    url: String,
}

impl Beacon {
    pub(super) const FINALIZED_ROOT: &'static str = "/eth/v1/beacon/blocks/finalized/root";
    pub(super) const BOOTSTRAP: &'static str = "/eth/v1/beacon/light_client/bootstrap";
    pub(super) const OPTIMISTIC_UPDATE: &'static str =
        "/eth/v1/beacon/light_client/optimistic_update";
    pub(super) const FINALITY_UPDATE: &'static str = "/eth/v1/beacon/light_client/finality_update";

    pub(super) fn updates_path(period: u64) -> String {
        format!("/eth/v1/beacon/light_client/updates?start_period={period}&count=1")
    }

    pub(super) fn new(client: Client, url: &str) -> Self {
        Self { client, url: url.trim_end_matches('/').to_string() }
    }

    /// Returns the URL without credentials, for logs.
    pub(super) fn name(&self) -> String {
        mask_url(&self.url)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, BeaconError> {
        let url = format!("{}{path}", self.url);
        let request = self.client.get(url).header(ACCEPT, "application/json").timeout(TIMEOUT);
        let response = request.send().await.map_err(|error| {
            BeaconError::Unreachable(UpstreamError::ConnectionFailed(
                error.without_url().to_string(),
            ))
        })?;
        if !response.status().is_success() {
            return Err(BeaconError::Status(response.status()));
        }
        let body = read_limited(response, MAX_SIZE).await.map_err(BeaconError::Unreachable)?;
        serde_json::from_slice(&body).map_err(BeaconError::Unreadable)
    }

    /// Returns the hash of the newest finalized block of the beacon chain.
    pub(super) async fn finalized_root(&self) -> Result<B256, BeaconError> {
        #[derive(Deserialize)]
        struct Root {
            // Some services leave out the 0x, which is accepted here
            root: B256,
        }
        let answer: Data<Root> = self.get(Self::FINALIZED_ROOT).await?;
        Ok(answer.data.root)
    }

    pub(super) async fn bootstrap(&self, root: B256) -> Result<Bootstrap<Spec>, BeaconError> {
        let answer: Data<_> = self.get(&format!("{}/{root}", Self::BOOTSTRAP)).await?;
        Ok(answer.data)
    }

    /// Returns the best update of a period, which contains the next sync committee.
    pub(super) async fn update(&self, period: u64) -> Result<Update<Spec>, BeaconError> {
        let answer: Vec<Data<_>> = self.get(&Self::updates_path(period)).await?;
        Ok(answer.into_iter().next().ok_or(BeaconError::Empty)?.data)
    }

    pub(super) async fn optimistic_update(&self) -> Result<OptimisticUpdate<Spec>, BeaconError> {
        let answer: Data<_> = self.get(Self::OPTIMISTIC_UPDATE).await?;
        Ok(answer.data)
    }

    pub(super) async fn finality_update(&self) -> Result<FinalityUpdate<Spec>, BeaconError> {
        let answer: Data<_> = self.get(Self::FINALITY_UPDATE).await?;
        Ok(answer.data)
    }
}
