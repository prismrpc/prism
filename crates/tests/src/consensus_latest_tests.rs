//! Integration tests for consensus about the newest block, which not all providers have yet.

use axum::{routing::post, Json, Router};
use prism_core::{
    chain::ChainState,
    types::{JsonRpcRequest, JsonRpcResponse, UpstreamConfig},
    upstream::{
        consensus::{ConsensusConfig, DisputeBehavior},
        manager::UpstreamManager,
        UpstreamManagerBuilder,
    },
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicU64, Ordering::SeqCst},
    Arc, Mutex,
};

const BLOCK: &str = "eth_getBlockByNumber";
const RECEIPTS: &str = "eth_getBlockReceipts";
const NUMBER: &str = "eth_blockNumber";

/// A provider that has all blocks up to its height, which can change.
struct Provider {
    height: Arc<AtomicU64>,
    /// The method and the first parameter of all requests.
    requests: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Provider {
    /// The `fork` is part of the hashes. A block without transactions has no receipts.
    async fn start(height: u64, fork: &'static str, empty: Option<u64>) -> (Self, String) {
        let height = Arc::new(AtomicU64::new(height));
        let requests = Arc::<Mutex<Vec<_>>>::default();
        let (current, received) = (Arc::clone(&height), Arc::clone(&requests));
        let answer = move |Json(request): Json<Value>| {
            let method = request["method"].as_str().unwrap().to_string();
            let param = request["params"][0].clone();
            let newest = current.load(SeqCst);
            let block = match param.as_str() {
                Some(number) if number.starts_with("0x") => {
                    u64::from_str_radix(&number[2..], 16).unwrap()
                }
                _ => newest,
            };
            received.lock().unwrap().push((method.clone(), param));
            let (number, hash) = (format!("{block:#x}"), format!("{fork}-{block}"));
            let result = match method.as_str() {
                NUMBER => json!(number),
                _ if block > newest => Value::Null,
                BLOCK => json!({"number": number, "hash": hash}),
                RECEIPTS if empty == Some(block) => json!([]),
                RECEIPTS => json!([{"blockNumber": number, "blockHash": hash}]),
                _ => Value::Null,
            };
            async move { Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result})) }
        };
        let app = Router::new().route("/", post(answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (Self { height, requests }, url)
    }

    /// Returns how many requests with this method and first parameter there were.
    fn requests(&self, method: &str, param: &str) -> usize {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request.0 == method && request.1 == param)
            .count()
    }
}

/// Providers whose first heights are known, and the chain tip is the highest of them.
struct Setup {
    manager: UpstreamManager,
    chain: Arc<ChainState>,
    providers: Vec<Provider>,
}

impl Setup {
    async fn new(heights: &[u64], config: ConsensusConfig) -> Self {
        let providers: Vec<_> = heights.iter().map(|height| (*height, "main", None)).collect();
        Self::with_providers(&providers, config).await
    }

    async fn with_providers(
        providers: &[(u64, &'static str, Option<u64>)],
        config: ConsensusConfig,
    ) -> Self {
        let chain = Arc::new(ChainState::new());
        let manager = UpstreamManagerBuilder::new()
            .chain_state(Arc::clone(&chain))
            .consensus_config(config)
            .build()
            .unwrap();
        let mut started = Vec::new();
        for (index, (height, fork, empty)) in providers.iter().enumerate() {
            let (provider, url) = Provider::start(*height, fork, *empty).await;
            manager.add_upstream(UpstreamConfig {
                name: format!("provider-{index}").into(),
                url,
                ..UpstreamConfig::default()
            });
            manager.get_all_upstreams().last().unwrap().health_check().await;
            started.push(provider);
        }
        let tip = providers.iter().map(|provider| provider.0).max().unwrap();
        let _ = chain.update_tip_simple(tip).await;
        Self { manager, chain, providers: started }
    }

    fn set_heights(&self, heights: &[u64]) {
        for (provider, height) in self.providers.iter().zip(heights) {
            provider.height.store(*height, SeqCst);
        }
    }

    async fn latest(&self, method: &str) -> JsonRpcResponse {
        let params = if method == BLOCK {
            json!(["latest", false])
        } else {
            json!(["latest"])
        };
        let request = JsonRpcRequest::new(method, Some(params), json!(1));
        self.manager.send_request_auto(&request).await.expect("an answer")
    }

    /// Returns how often the providers were asked for a block by its number.
    fn by_number(&self, method: &str, number: u64) -> usize {
        let number = format!("{number:#x}");
        self.providers.iter().map(|provider| provider.requests(method, &number)).sum()
    }
}

fn config(max_count: usize) -> ConsensusConfig {
    ConsensusConfig {
        enabled: true,
        max_count,
        min_count: 2,
        methods: [BLOCK, RECEIPTS, NUMBER].map(ToString::to_string).to_vec(),
        ..ConsensusConfig::default()
    }
}

fn block_of(response: &JsonRpcResponse) -> u64 {
    let result = response.result.as_ref().unwrap();
    let block = result.get(0).unwrap_or(result);
    let number = block.get("number").or_else(|| block.get("blockNumber")).unwrap_or(block);
    u64::from_str_radix(&number.as_str().unwrap()[2..], 16).unwrap()
}

fn is_agreed(response: &JsonRpcResponse) -> bool {
    response.agreement.is_some_and(|agreement| agreement.is_reached)
}

#[tokio::test]
async fn providers_that_lag_behind_do_not_win_with_an_old_block() {
    for method in [BLOCK, RECEIPTS, NUMBER] {
        let setup = Setup::new(&[97, 97, 100, 100], config(2)).await;
        let response = setup.latest(method).await;
        assert_eq!(block_of(&response), 100, "{method}");
        assert!(is_agreed(&response), "{method}");
    }
}

#[tokio::test]
async fn the_newest_block_that_enough_providers_have_is_the_answer() {
    for method in [BLOCK, RECEIPTS, NUMBER] {
        for (heights, expected) in [
            (vec![101, 100, 99], 100),
            (vec![99, 100, 101], 100),
            (vec![100, 99], 99),
            (vec![100, 100, 99], 100),
            (vec![99, 99, 100], 99),
        ] {
            let setup = Setup::new(&heights, config(3)).await;
            let response = setup.latest(method).await;
            assert_eq!(block_of(&response), expected, "{method} {heights:?}");
            if method != NUMBER {
                assert!(is_agreed(&response), "{method} {heights:?}");
            }
        }
    }
}

#[tokio::test]
async fn one_provider_cannot_make_up_a_newer_block() {
    for (heights, invented) in
        [(vec![100, 100], vec![5000, 100]), (vec![100; 3], vec![5000, 100, 99])]
    {
        let setup = Setup::new(&heights, config(3)).await;
        setup.set_heights(&invented);
        for method in [BLOCK, RECEIPTS, NUMBER] {
            assert_eq!(block_of(&setup.latest(method).await), 100, "{method}");
        }
        assert_eq!(setup.chain.current_tip(), 100, "nobody confirms the other block");
    }
}

#[tokio::test]
async fn a_known_height_from_before_a_rollback_does_not_count() {
    for method in [BLOCK, RECEIPTS, NUMBER] {
        let setup = Setup::new(&[100, 100, 100, 100], config(4)).await;
        setup.set_heights(&[97, 100, 100, 99]);
        assert_eq!(block_of(&setup.latest(method).await), 100, "{method}");
        // Only one of them still has the known block
        setup.set_heights(&[97, 98, 100, 96]);
        assert_eq!(block_of(&setup.latest(method).await), 98, "{method}");
    }
}

#[tokio::test]
async fn nothing_else_is_requested_if_the_newest_block_is_agreed() {
    for heights in [vec![100, 100, 100], vec![100, 100, 99], vec![101, 100, 100]] {
        let setup = Setup::new(&heights, config(3)).await;
        assert_eq!(block_of(&setup.latest(BLOCK).await), 100, "{heights:?}");
        assert_eq!(setup.by_number(BLOCK, 100), 0, "{heights:?}");
        for provider in &setup.providers {
            assert_eq!(provider.requests(BLOCK, "latest"), 1, "{heights:?}");
        }
    }
}

#[tokio::test]
async fn the_agreed_block_stays_if_nobody_confirms_the_newer_one() {
    let main = |height| (height, "main", None);
    let providers = [main(99), main(99), main(100), (100, "other", None)];
    let setup = Setup::with_providers(&providers, config(2)).await;
    let response = setup.latest(BLOCK).await;
    assert_eq!(block_of(&response), 99);
    assert!(is_agreed(&response));
    assert!(setup.by_number(BLOCK, 100) > 0);
}

#[tokio::test]
async fn different_blocks_with_the_same_number_are_not_requested_again() {
    let setup =
        Setup::with_providers(&[(100, "main", None), (100, "other", None)], config(2)).await;
    let response = setup.latest(BLOCK).await;
    assert_eq!(block_of(&response), 100);
    assert!(!is_agreed(&response));
    assert_eq!(setup.by_number(BLOCK, 100), 0);
}

/// Without agreement about any block, the answer with the newest one is used, not the answer of the
/// provider that had the newest one before.
#[tokio::test]
async fn the_newest_answer_wins_a_dispute() {
    let providers = [(100, "main", None), (99, "other", None)];
    let config =
        ConsensusConfig { dispute_behavior: DisputeBehavior::PreferBlockHeadLeader, ..config(2) };
    let setup = Setup::with_providers(&providers, config).await;
    setup.set_heights(&[97, 99]);
    let response = setup.latest(BLOCK).await;
    assert_eq!(block_of(&response), 99);
    assert!(!is_agreed(&response));
}

/// An empty list does not say which block it is about.
#[tokio::test]
async fn empty_receipts_that_are_agreed_stay() {
    let empty = |height| (height, "main", Some(height));
    let setup = Setup::with_providers(&[empty(100), empty(100), empty(100)], config(3)).await;
    assert_eq!(setup.latest(RECEIPTS).await.result, Some(json!([])));
    assert_eq!(setup.by_number(RECEIPTS, 100), 0);
}

#[tokio::test]
async fn too_few_providers_answer_as_before() {
    let setup = Setup::new(&[100], config(3)).await;
    for method in [BLOCK, RECEIPTS, NUMBER] {
        assert_eq!(block_of(&setup.latest(method).await), 100, "{method}");
    }
}
