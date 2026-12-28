//! The whole light client with recorded data, and what follows for the answers of providers.

use super::{test_data::TestData, *};
use crate::{
    cache::{reorg_manager::ReorgManagerConfig, CacheManager, CacheManagerConfig},
    chain::ChainState,
    types::{Agreement, JsonRpcResponse, UpstreamConfig},
    upstream::{errors::UpstreamError, UpstreamManagerBuilder},
    verification::{
        block_hash,
        test_data::{hoodi, TestBlock},
        VerificationConfig,
    },
};
use mockito::{Mock, Server, ServerGuard};
use serde_json::{json, Value};

/// The time at which the recorded block was signed.
fn time_of_recording() -> Duration {
    follower::start_of_slot(TestData::mainnet().slot())
}

fn six_minutes_later() -> Duration {
    time_of_recording() + Duration::from_secs(360)
}

struct Setup {
    data: TestData,
    upstreams: Arc<UpstreamManager>,
    cache: Arc<CacheManager>,
    reorgs: Arc<ReorgManager>,
}

impl Setup {
    fn new() -> Self {
        Self::with(&VerificationConfig::default())
    }

    fn with(verification: &VerificationConfig) -> Self {
        let chain_state = Arc::new(ChainState::new());
        let upstreams = UpstreamManagerBuilder::new()
            .chain_state(chain_state.clone())
            .verification_config(verification.clone())
            .build()
            .unwrap();
        let cache = CacheManager::new(&CacheManagerConfig::default(), chain_state.clone()).unwrap();
        let cache = Arc::new(cache);
        let reorgs =
            ReorgManager::new(ReorgManagerConfig::default(), chain_state, Arc::clone(&cache));
        Self {
            data: TestData::mainnet(),
            upstreams: Arc::new(upstreams),
            cache,
            reorgs: Arc::new(reorgs),
        }
    }

    fn client(&self, beacons: &[&ServerGuard], services: &[&ServerGuard]) -> LightClient {
        let urls = |servers: &[&ServerGuard]| servers.iter().map(|server| server.url()).collect();
        let config = LightClientConfig {
            enabled: true,
            beacon_urls: urls(beacons),
            checkpoint_urls: urls(services),
            checkpoint: None,
        };
        let (upstreams, reorgs) = (Arc::clone(&self.upstreams), Arc::clone(&self.reorgs));
        let mut client = LightClient::new(&config, upstreams, reorgs).unwrap();
        client.clock = time_of_recording;
        client
    }

    fn add_provider(&self, name: &str, server: &ServerGuard) {
        self.upstreams.add_upstream(UpstreamConfig {
            name: name.into(),
            url: server.url(),
            chain_id: 1,
            ..UpstreamConfig::default()
        });
    }

    fn proven(&self, block: BlockId) -> bool {
        self.upstreams.proven_blocks().contains(block)
    }

    async fn cache_header(&self, number: u64, hash: [u8; 32]) {
        let header = crate::cache::types::BlockHeader { hash, number, ..Default::default() };
        self.cache.insert_header(header).await;
    }

    async fn request(&self, method: &str, params: Value) -> Result<JsonRpcResponse, UpstreamError> {
        let request = JsonRpcRequest::new(method, Some(params), json!(1));
        self.upstreams.send_request_auto(&request).await
    }
}

async fn beacon(data: &TestData) -> ServerGuard {
    let mut server = Server::new_async().await;
    data.serve(&mut server).await;
    server
}

/// A service that names this block as the starting point. Some leave out the `0x`.
async fn service(root: B256) -> ServerGuard {
    let mut server = Server::new_async().await;
    let body = json!({"data": {"root": hex::encode(root)}}).to_string();
    server.mock("GET", Beacon::FINALIZED_ROOT).with_body(body).create_async().await;
    server
}

/// A provider that has the block 1712890, and always returns the same result.
async fn answer(server: &mut ServerGuard, result: Value) -> Mock {
    server
        .mock("POST", "/")
        .with_body_from_request(move |request| {
            let request: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            let is_height = request["method"] == "eth_blockNumber";
            let result = if is_height {
                json!("0x1a22fa")
            } else {
                result.clone()
            };
            json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string().into_bytes()
        })
        .create_async()
        .await
}

#[tokio::test]
async fn test_blocks_are_proven_from_the_starting_point_to_the_newest_one() {
    let setup = Setup::new();
    let (head, finalized) = (setup.data.head(), setup.data.finalized());
    let server = beacon(&setup.data).await;
    // A provider has reported another block before
    setup.reorgs.update_tip(head.0, [7; 32]).await;
    let header =
        crate::cache::types::BlockHeader { number: head.0, hash: [7; 32], ..Default::default() };
    setup.cache.insert_header(header).await;

    let mut client = setup.client(&[&server], &[&server]);
    client.step().await;
    assert!(!client.has_warned);
    assert!(setup.proven(head) && setup.proven(finalized));
    assert!(setup.upstreams.proven_blocks().is_final(finalized.0));
    assert!(!setup.upstreams.proven_blocks().is_final(head.0));
    assert_eq!(setup.reorgs.get_finalized_block(), finalized.0);
    assert!(setup.cache.get_header_by_number(head.0).is_none());
    assert!(!setup.cache.is_replaced_block(head.0, &head.1 .0));

    // Without new blocks, only the finalized ones stay
    client.clock = six_minutes_later;
    client.step().await;
    assert!(client.has_warned);
    assert!(!setup.proven(head) && setup.proven(finalized));
}

#[tokio::test]
async fn test_other_beacon_nodes_are_used_if_one_fails_or_lies() {
    let setup = Setup::new();
    let down = Server::new_async().await;
    let path = "/optimistic_update/attested_header/execution/block_hash";
    let liar = beacon(&setup.data.with(path, |_| json!(B256::repeat_byte(7)))).await;
    let path = "/bootstrap/header/beacon/state_root";
    let other_start = beacon(&setup.data.with(path, |_| json!(B256::repeat_byte(7)))).await;
    let honest = beacon(&setup.data).await;

    let mut client = setup.client(&[&down, &other_start, &liar, &honest], &[&honest]);
    client.step().await;
    assert!(setup.proven(setup.data.head()));
    assert_eq!(client.current, 3);

    let setup = Setup::new();
    let mut client = setup.client(&[&down, &liar], &[&honest]);
    client.step().await;
    assert!(setup.proven(setup.data.finalized()));
    assert_eq!(setup.upstreams.proven_blocks().hash(setup.data.head().0), None);
}

#[tokio::test]
async fn test_the_services_have_to_agree_on_the_starting_point() {
    let setup = Setup::new();
    let right = setup.data.checkpoint();
    let down = Server::new_async().await;
    let same = [service(right).await, service(right).await, service(right).await];
    let [a, b, c] = &same;
    let mut others = Vec::new();
    for _ in 0..3 {
        others.push(service(B256::repeat_byte(1)).await);
    }
    let other = &others[0];
    for (services, is_enough) in [
        (vec![a], true),
        (vec![a, b], true),
        (vec![a, other], false),
        (vec![a, &down], false),
        (vec![a, b, other], false),
        (vec![a, b, &down], false),
        (vec![a, b, c, &down, other], true),
        (vec![a, b, c, other, &others[1], &others[2]], false),
        (vec![&down], false),
    ] {
        let vote = setup.client(&[], &services).vote().await;
        assert_eq!(vote, is_enough.then_some(right), "{} services", services.len());
    }

    // Everything else is right, but nobody confirms it
    let server = beacon(&setup.data).await;
    let mut client = setup.client(&[&server], &[a, other]);
    assert_eq!(client.step().await, RESTART_DELAY);
    assert!(client.has_warned);
    assert_eq!(setup.upstreams.proven_blocks().oldest(), None);

    client.checkpoint = Some(right);
    client.step().await;
    assert!(setup.proven(setup.data.head()));
}

#[tokio::test]
async fn test_contradicting_finalized_blocks_lead_to_a_new_start() {
    let setup = Setup::new();
    let server = beacon(&setup.data).await;
    let finalized = setup.data.finalized();
    let mut client = setup.client(&[&server], &[&server]);
    client.step().await;
    client.upstream_manager.proven_blocks().clear();
    setup.upstreams.proven_blocks().finalize((finalized.0, B256::ZERO)).unwrap();
    (client.follower, client.asked_for_finalized) = (None, 0);

    assert_eq!(client.step().await, RESTART_DELAY);
    assert_eq!(setup.upstreams.proven_blocks().oldest(), None);
    client.step().await;
    assert!(setup.proven(finalized));
}

/// A provider that answers `eth_getProof` with the parts of the recorded proof that were requested.
async fn proving_provider(data: &TestData) -> ServerGuard {
    let mut server = Server::new_async().await;
    let proof = data.proof();
    server
        .mock("POST", "/")
        .with_body_from_request(move |request| {
            let request: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            assert_eq!(request["method"], "eth_getProof");
            let mut answer = proof.clone();
            let all = proof["storageProof"].as_array().unwrap();
            let find = |key: &Value| {
                let number = |key: &Value| {
                    let digits = key.as_str().unwrap().trim_start_matches("0x");
                    u64::from_str_radix(digits.trim_start_matches('0'), 16).unwrap_or(0)
                };
                all.iter().find(|part| number(&part["key"]) == number(key)).unwrap().clone()
            };
            let parts = request["params"][1].as_array().unwrap().iter().map(find).collect();
            answer["storageProof"] = Value::Array(parts);
            json!({"jsonrpc": "2.0", "id": 1, "result": answer}).to_string().into_bytes()
        })
        .create_async()
        .await;
    server
}

#[tokio::test]
async fn test_missing_blocks_are_proven_by_the_providers() {
    let setup = Setup::new();
    let hashes = setup.data.proven_hashes();
    let mut without_proofs = Server::new_async().await;
    let error = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32603, "message": "no"}});
    let failing = without_proofs
        .mock("POST", "/")
        .with_body(error.to_string())
        .expect(1)
        .create_async()
        .await;
    let provider = proving_provider(&setup.data).await;
    setup.add_provider("without", &without_proofs);
    setup.add_provider("with", &provider);

    let server = beacon(&setup.data).await;
    let mut client = setup.client(&[&server], &[&server]);
    let mut follower = Follower::new(&setup.data.bootstrap(), setup.data.checkpoint()).unwrap();
    for update in setup.data.updates() {
        follower.add_committee(&update, setup.data.slot()).unwrap();
    }
    let head = follower.add_head(&setup.data.optimistic_update(), setup.data.slot()).unwrap();

    // The second block before the head is known, the one in between was missed
    let proven = setup.upstreams.proven_blocks();
    proven.finalize(hashes[1]).unwrap();
    client.add_head(head).await.unwrap();
    assert!(setup.proven(hashes[0]) && setup.proven((head.number, head.hash)));

    // A block before the head was replaced
    let other = (hashes[0].0, B256::repeat_byte(7));
    proven.replace_after_finalized(other, &[]).unwrap();
    client.add_head(head).await.unwrap();
    assert!(setup.proven(hashes[0]) && setup.proven((head.number, head.hash)));

    // Nobody can change a finalized block like this
    proven.clear();
    proven.finalize((hashes[1].0, B256::repeat_byte(7))).unwrap();
    assert_eq!(client.add_head(head).await, Err(Contradiction));
    // It is not asked again for a while
    failing.expect_at_most(1).assert_async().await;
}

/// Makes up another block with the same number and a hash that fits.
fn invented(data: &TestBlock) -> Value {
    let mut block = data.block.clone();
    block["gasUsed"] = json!("0x1");
    let hash = block_hash(&block).unwrap();
    block["hash"] = json!(B256::from(hash));
    for transaction in block["transactions"].as_array_mut().unwrap() {
        transaction["blockHash"] = json!(B256::from(hash));
    }
    block
}

fn id(block: &Value) -> BlockId {
    let number = block["number"].as_str().unwrap().trim_start_matches("0x");
    (
        u64::from_str_radix(number, 16).unwrap(),
        serde_json::from_value(block["hash"].clone()).unwrap(),
    )
}

#[tokio::test]
async fn test_an_invented_block_is_never_used_if_another_one_is_finalized() {
    let [data, _] = hoodi();
    let (number, right_hash) = id(&data.block);
    let invented = invented(&data);
    let by_number = json!([format!("{number:#x}"), true]);

    let setup = Setup::new();
    let mut liar = Server::new_async().await;
    let _lie = answer(&mut liar, invented.clone()).await;
    setup.add_provider("liar", &liar);
    // The content fits its hash, so nothing else finds this
    let response = setup.request("eth_getBlockByNumber", by_number.clone()).await.unwrap();
    assert_eq!(response.result, Some(invented.clone()));
    assert_eq!(response.agreement, None);

    setup.upstreams.proven_blocks().finalize((number, right_hash)).unwrap();
    for (method, params) in [
        ("eth_getBlockByNumber", by_number.clone()),
        ("eth_getBlockByNumber", json!(["finalized", true])),
    ] {
        let result = setup.request(method, params).await;
        assert!(matches!(result, Err(UpstreamError::HashMismatch(_))), "{result:?}");
    }
    assert!(setup.upstreams.get_all_upstreams()[0].should_be_avoided());
    assert!(setup.upstreams.get_all_upstreams()[0].is_healthy().await);

    // By its hash, a block that was replaced can still be requested
    let by_hash = json!([invented["hash"], true]);
    let response = setup.request("eth_getBlockByHash", by_hash).await.unwrap();
    assert_eq!(response.result, Some(invented));

    let mut honest = Server::new_async().await;
    let _right = answer(&mut honest, data.block.clone()).await;
    setup.add_provider("honest", &honest);
    let response = setup.request("eth_getBlockByNumber", by_number).await.unwrap();
    assert_eq!(response.result, Some(data.block.clone()));
    assert_eq!(response.agreement, None);
}

/// Before a block is finalized, a provider can also just not know about a reorg.
#[tokio::test]
async fn test_another_block_is_used_uncached_as_long_as_the_proven_one_is_not_final() {
    let [data, _] = hoodi();
    let (number, hash) = id(&data.block);
    let invented = invented(&data);
    let by_number = json!([format!("{number:#x}"), true]);
    for is_strict in [false, true] {
        let setup =
            Setup::with(&VerificationConfig { strict: is_strict, ..VerificationConfig::default() });
        setup
            .upstreams
            .proven_blocks()
            .replace_after_finalized((number, hash), &[])
            .unwrap();
        let mut other = Server::new_async().await;
        let _other = answer(&mut other, invented.clone()).await;
        setup.add_provider("other", &other);
        let result = setup.request("eth_getBlockByNumber", by_number.clone()).await;
        if is_strict {
            assert!(matches!(result, Err(UpstreamError::HashMismatch(_))));
        } else {
            let response = result.unwrap();
            assert_eq!(response.result, Some(invented.clone()));
            assert_eq!(response.agreement, Some(Agreement::NONE));
        }

        let mut honest = Server::new_async().await;
        let _right = answer(&mut honest, data.block.clone()).await;
        setup.add_provider("honest", &honest);
        for _ in 0..4 {
            let response = setup.request("eth_getBlockByNumber", by_number.clone()).await.unwrap();
            assert_eq!(response.result, Some(data.block.clone()));
            assert_eq!(response.agreement, None);
        }
        for upstream in setup.upstreams.get_all_upstreams().iter() {
            assert!(!upstream.should_be_avoided());
        }
    }
}

/// Receipts and transactions of another block are found as well, also if nothing else is known
/// about it.
#[tokio::test]
async fn test_receipts_and_transactions_of_another_block() {
    let [data, _] = hoodi();
    let (number, hash) = id(&data.block);
    let setup = Setup::new();
    setup.upstreams.proven_blocks().finalize((number, hash)).unwrap();

    let mut receipts = data.receipts.clone();
    for receipt in receipts.as_array_mut().unwrap() {
        receipt["blockHash"] = json!(B256::repeat_byte(7));
    }
    let mut transaction = data.block["transactions"][0].clone();
    let transaction_hash = transaction["hash"].clone();
    transaction["blockHash"] = json!(B256::repeat_byte(7));
    for (method, params, right, wrong) in [
        ("eth_getBlockReceipts", json!([format!("{number:#x}")]), data.receipts.clone(), receipts),
        (
            "eth_getTransactionByHash",
            json!([transaction_hash]),
            data.block["transactions"][0].clone(),
            transaction,
        ),
    ] {
        let mut server = Server::new_async().await;
        setup.add_provider(method, &server);
        let mock = answer(&mut server, wrong).await;
        let result = setup.request(method, params.clone()).await;
        assert!(matches!(result, Err(UpstreamError::HashMismatch(_))), "{method}: {result:?}");
        mock.remove_async().await;

        let _right = answer(&mut server, right.clone()).await;
        let response = setup.request(method, params).await.unwrap();
        assert_eq!(response.result, Some(right));
        setup.upstreams.remove_upstream(method);
    }
}

/// Nobody can prove the blocks in between, so nobody knows if a reorg has replaced them.
#[tokio::test]
async fn test_a_reorg_is_not_hidden_by_a_proven_block() {
    let setup = Setup::new();
    let server = beacon(&setup.data).await;
    let (head, finalized) = (setup.data.head(), setup.data.finalized());
    for number in head.0 - 2..=head.0 {
        setup.reorgs.update_tip(number, [7; 32]).await;
        setup.cache_header(number, [7; 32]).await;
    }
    setup.client(&[&server], &[&server]).step().await;
    for number in head.0 - 2..=head.0 {
        assert!(setup.cache.get_header_by_number(number).is_none(), "{number}");
        assert_eq!(setup.cache.is_replaced_block(number, &[8; 32]), number == head.0);
    }

    // The same block as before does not remove anything
    setup.cache_header(head.0 - 1, [9; 32]).await;
    setup.reorgs.confirm_blocks(&[(head.0, head.1 .0)], false).await;
    assert!(setup.cache.get_header_by_number(head.0 - 1).is_some());
    assert!(finalized.0 < head.0 - 2);
}

#[tokio::test]
async fn test_a_new_start_after_more_than_a_day() {
    let setup = Setup::new();
    let server = beacon(&setup.data).await;
    let mut client = setup.client(&[&server], &[&server]);
    client.step().await;
    assert!(client.follower.is_some() && setup.proven(setup.data.head()));

    // The beacon node has nothing new, so the start fails, but it is tried
    client.clock = || time_of_recording() + Duration::from_secs(2 * 8192 * 12);
    assert_eq!(client.step().await, RESTART_DELAY);
    assert!(!setup.proven(setup.data.head()));

    client.clock = time_of_recording;
    client.step().await;
    assert!(setup.proven(setup.data.head()));
}

/// Providers that agree on something wrong do not win against the proven block, also if their
/// block does not even match its own hash.
#[tokio::test]
async fn test_the_proven_block_wins_against_a_majority() {
    let [data, _] = hoodi();
    let proven = id(&data.block);
    let by_number = json!([format!("{:#x}", proven.0), true]);
    let mut without_match = invented(&data);
    without_match["gasUsed"] = json!("0x2");
    let mut in_other_block = data.block["transactions"][0].clone();
    in_other_block["blockHash"] = json!(B256::repeat_byte(7));
    let by_hash = json!([in_other_block["hash"]]);

    for (method, params, right, wrong) in [
        ("eth_getBlockByNumber", by_number.clone(), data.block.clone(), without_match),
        ("eth_getBlockByNumber", by_number, data.block.clone(), invented(&data)),
        (
            "eth_getTransactionByHash",
            by_hash,
            data.block["transactions"][0].clone(),
            in_other_block,
        ),
    ] {
        for is_final in [true, false] {
            let setup = Setup::new();
            if is_final {
                setup.upstreams.proven_blocks().finalize(proven).unwrap();
            } else {
                setup.upstreams.proven_blocks().replace_after_finalized(proven, &[]).unwrap();
            }
            let mut servers = Vec::new();
            for name in ["liar", "other liar"] {
                let mut server = Server::new_async().await;
                answer(&mut server, wrong.clone()).await;
                setup.add_provider(name, &server);
                servers.push(server);
            }
            let result = setup.request(method, params.clone()).await;
            assert_eq!(result.is_err(), is_final, "{method}: {result:?}");

            let mut honest = Server::new_async().await;
            answer(&mut honest, right.clone()).await;
            setup.add_provider("honest", &honest);
            for _ in 0..4 {
                let response = setup.request(method, params.clone()).await.unwrap();
                assert_eq!(response.result.as_ref(), Some(&right), "{method}, final: {is_final}");
                assert_eq!(response.agreement, None);
            }
        }
    }
}
