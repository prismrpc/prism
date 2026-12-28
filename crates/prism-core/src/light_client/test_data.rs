//! Recorded data of mainnet: a starting point in one period of the sync committee, and the newest
//! blocks in the next one.

use super::beacon::Beacon;
use alloy_primitives::B256;
use helios_consensus_core::{
    consensus_spec::MainnetConsensusSpec as Spec,
    types::{Bootstrap, FinalityUpdate, OptimisticUpdate, Update},
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

#[derive(Clone)]
pub(crate) struct TestData(Value);

impl TestData {
    pub(crate) fn mainnet() -> Self {
        Self(serde_json::from_str(include_str!("test_data/mainnet.json")).unwrap())
    }

    /// Returns a copy in which one value is replaced.
    pub(crate) fn with(&self, path: &str, value: impl Fn(&Value) -> Value) -> Self {
        let mut data = self.clone();
        *data.0.pointer_mut(path).expect(path) = value(&self.0);
        data
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> T {
        serde_json::from_value(self.0[name].clone()).unwrap()
    }

    pub(crate) fn checkpoint(&self) -> B256 {
        self.read("checkpoint")
    }

    pub(crate) fn bootstrap(&self) -> Bootstrap<Spec> {
        self.read("bootstrap")
    }

    pub(crate) fn updates(&self) -> Vec<Update<Spec>> {
        self.read("updates")
    }

    pub(crate) fn optimistic_update(&self) -> OptimisticUpdate<Spec> {
        self.read("optimistic_update")
    }

    pub(crate) fn finality_update(&self) -> FinalityUpdate<Spec> {
        self.read("finality_update")
    }

    /// The slot in which the newest block was signed.
    pub(crate) fn slot(&self) -> u64 {
        self.0["optimistic_update"]["signature_slot"].as_str().unwrap().parse().unwrap()
    }

    fn block(&self, header: &str) -> (u64, B256) {
        let execution = &self.0.pointer(header).unwrap()["execution"];
        let number = execution["block_number"].as_str().unwrap().parse().unwrap();
        (number, serde_json::from_value(execution["block_hash"].clone()).unwrap())
    }

    pub(crate) fn head(&self) -> (u64, B256) {
        self.block("/optimistic_update/attested_header")
    }

    pub(crate) fn finalized(&self) -> (u64, B256) {
        self.block("/finality_update/finalized_header")
    }

    pub(crate) fn state_root(&self) -> B256 {
        let path = "/optimistic_update/attested_header/execution/state_root";
        serde_json::from_value(self.0.pointer(path).unwrap().clone()).unwrap()
    }

    /// The answer to `eth_getProof` for some blocks before the newest one.
    pub(crate) fn proof(&self) -> Value {
        self.0["history"]["proof"].clone()
    }

    /// The hashes of these blocks, in the order of the proof.
    pub(crate) fn proven_hashes(&self) -> Vec<(u64, B256)> {
        let hashes = self.0["history"]["hashes"].as_object().unwrap();
        let mut hashes: Vec<_> = hashes
            .iter()
            .map(|(number, hash)| {
                (number.parse().unwrap(), serde_json::from_value(hash.clone()).unwrap())
            })
            .collect();
        hashes.sort_unstable_by_key(|(number, _): &(u64, B256)| std::cmp::Reverse(*number));
        hashes
    }

    /// Lets a server answer like a beacon node that has this data.
    pub(crate) async fn serve(&self, server: &mut mockito::ServerGuard) {
        let root = self.0["checkpoint"].as_str().unwrap();
        let updates: Vec<_> = self.0["updates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|data| json!({"data": data}))
            .collect();
        let first = self.slot() / 8192 - 1;
        for (path, answer) in [
            (Beacon::FINALIZED_ROOT.to_string(), json!({"data": {"root": root}})),
            (format!("{}/{root}", Beacon::BOOTSTRAP), json!({"data": self.0["bootstrap"]})),
            (Beacon::updates_path(first), json!([updates[0]])),
            (Beacon::updates_path(first + 1), json!([updates[1]])),
            (Beacon::OPTIMISTIC_UPDATE.into(), json!({"data": self.0["optimistic_update"]})),
            (Beacon::FINALITY_UPDATE.into(), json!({"data": self.0["finality_update"]})),
        ] {
            server
                .mock("GET", path.as_str())
                .with_body(answer.to_string())
                .create_async()
                .await;
        }
    }
}
