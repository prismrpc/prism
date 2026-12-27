//! With consensus, the cache only answers with data that enough providers agreed on.

use axum::{routing::post, Json, Router};
use prism_core::{
    alerts::AlertManager,
    cache::{CacheManager, CacheManagerConfig},
    chain::ChainState,
    metrics::MetricsCollector,
    proxy::ProxyEngine,
    types::{CacheStatus, JsonRpcRequest, UpstreamConfig},
    upstream::{ConsensusConfig, DisputeBehavior, UpstreamManager, UpstreamManagerBuilder},
};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MISS: Option<CacheStatus> = Some(CacheStatus::Miss);
const PARTIAL: Option<CacheStatus> = Some(CacheStatus::Partial);
const FULL: Option<CacheStatus> = Some(CacheStatus::Full);

const TIP: u64 = 130;

fn hash(byte: u8) -> String {
    format!("0x{}", format!("{byte:02x}").repeat(32))
}

fn address() -> String {
    format!("0x{}", "11".repeat(20))
}

/// The only log of block 100. The data differs between providers that contradict each other.
fn log(data: &str) -> Value {
    json!({
        "address": address(), "topics": [hash(5)], "data": data, "blockNumber": "0x64",
        "blockHash": hash(0xb1), "transactionHash": hash(1), "transactionIndex": "0x0",
        "logIndex": "0x0", "removed": false
    })
}

fn receipt(data: &str) -> Value {
    json!({
        "type": "0x2", "status": "0x1", "cumulativeGasUsed": "0x5208", "gasUsed": "0x5208",
        "logsBloom": format!("0x{}", "00".repeat(256)), "effectiveGasPrice": "0x1",
        "transactionHash": hash(1), "transactionIndex": "0x0", "blockHash": hash(0xb1),
        "blockNumber": "0x64", "from": address(), "to": address(), "contractAddress": null,
        "logs": [log(data)]
    })
}

fn transaction(data: &str) -> Value {
    json!({
        "hash": hash(1), "blockHash": hash(0xb1), "blockNumber": "0x64", "transactionIndex": "0x0",
        "from": address(), "to": address(), "value": "0x0", "gas": "0x5208", "gasPrice": "0x1",
        "input": data, "nonce": "0x0", "type": "0x0", "chainId": "0x1", "v": "0x1", "r": "0x1",
        "s": "0x1"
    })
}

fn block(data: &str, transactions: &Value) -> Value {
    json!({
        "hash": hash(0xb1), "number": "0x64", "parentHash": hash(0), "timestamp": "0x1",
        "gasLimit": "0x1", "gasUsed": "0x1", "miner": address(), "extraData": data,
        "logsBloom": "0x00", "transactionsRoot": hash(0), "stateRoot": hash(0),
        "receiptsRoot": hash(0), "transactions": transactions
    })
}

/// A provider whose data contains this text. It keeps the methods of all requests it gets.
struct Provider {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Provider {
    async fn start(data: &'static str) -> Self {
        Self::at_height(data, TIP).await
    }

    /// Height 0 means that the provider does not answer when it is asked for its height.
    async fn at_height(data: &'static str, height: u64) -> Self {
        let requests = Arc::<Mutex<Vec<String>>>::default();
        let methods = Arc::clone(&requests);
        let answer = move |Json(request): Json<Value>| {
            let method = request["method"].as_str().unwrap().to_string();
            methods.lock().unwrap().push(method.clone());
            async move {
                if method == "eth_blockNumber" && height == 0 {
                    std::future::pending::<()>().await;
                }
                let params = &request["params"];
                let number = |name: &str| {
                    let number = params[0][name].as_str().unwrap_or("0x0");
                    u64::from_str_radix(&number[2..], 16).unwrap()
                };
                let result = match method.as_str() {
                    "eth_blockNumber" => json!(format!("{height:#x}")),
                    "eth_getBlockByNumber" | "eth_getBlockByHash" if params[1] == true => {
                        block(data, &json!([transaction(data)]))
                    }
                    "eth_getBlockByNumber" | "eth_getBlockByHash" => block(data, &json!([hash(1)])),
                    "eth_getBlockReceipts" => json!([receipt(data)]),
                    "eth_getTransactionReceipt" => receipt(data),
                    "eth_getTransactionByHash" => transaction(data),
                    "eth_getLogs" if (number("fromBlock")..=number("toBlock")).contains(&100) => {
                        json!([log(data)])
                    }
                    _ => json!([]),
                };
                Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
            }
        };
        let app = Router::new().route("/", post(answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, requests }
    }

    fn requests(&self, method: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| *request == method)
            .count()
    }
}

struct Setup {
    engine: ProxyEngine,
    upstreams: Arc<UpstreamManager>,
    cache: Arc<CacheManager>,
}

impl Setup {
    async fn new(data: &[&'static str], consensus: ConsensusConfig) -> Self {
        let chain = Arc::new(ChainState::new());
        let _ = chain.update_tip_simple(TIP).await;
        let cache = CacheManager::new(&CacheManagerConfig::default(), chain.clone()).unwrap();
        let cache = Arc::new(cache);
        let upstreams = UpstreamManagerBuilder::new()
            .chain_state(chain)
            .consensus_config(consensus)
            .build();
        let upstreams = Arc::new(upstreams.unwrap());
        let engine = ProxyEngine::new(
            cache.clone(),
            upstreams.clone(),
            Arc::new(MetricsCollector::new().unwrap()),
            Arc::new(AlertManager::new()),
        );
        let setup = Self { engine, upstreams, cache };
        for (index, data) in data.iter().enumerate() {
            setup.add(&format!("provider-{index}"), &Provider::start(data).await).await;
        }
        setup
    }

    /// Adds a provider whose height is not known.
    fn add_unchecked(&self, name: &str, provider: &Provider) {
        self.upstreams.add_upstream(UpstreamConfig {
            name: name.into(),
            url: provider.url.clone(),
            timeout_seconds: 10,
            ..UpstreamConfig::default()
        });
    }

    /// Adds a provider whose height is known.
    async fn add(&self, name: &str, provider: &Provider) {
        self.add_unchecked(name, provider);
        let upstreams = self.upstreams.get_all_upstreams();
        upstreams.last().unwrap().health_check().await;
    }

    async fn call(&self, (method, params): &(&str, Value)) -> (String, Option<CacheStatus>) {
        let request = JsonRpcRequest::new(*method, Some(params.clone()), json!(1));
        let response = self.engine.process_request(request).await.unwrap();
        assert!(response.error.is_none(), "{:?}", response.error);
        (response.result.unwrap_or_default().to_string(), response.cache_status)
    }

    /// Returns where each of these requests is answered from.
    async fn statuses(&self, requests: &[&(&str, Value)]) -> Vec<Option<CacheStatus>> {
        let mut statuses = Vec::new();
        for request in requests {
            statuses.push(self.call(request).await.1);
        }
        statuses
    }
}

fn consensus(methods: &[&str]) -> ConsensusConfig {
    ConsensusConfig {
        enabled: true,
        dispute_behavior: DisputeBehavior::PreferBlockHeadLeader,
        methods: methods.iter().map(ToString::to_string).collect(),
        ..ConsensusConfig::default()
    }
}

const BLOCK_RECEIPTS: &str = "eth_getBlockReceipts";

/// The methods that the cache answers.
const METHODS: [&str; 6] = [
    "eth_getBlockByNumber",
    "eth_getBlockByHash",
    "eth_getTransactionByHash",
    "eth_getTransactionReceipt",
    "eth_getLogs",
    BLOCK_RECEIPTS,
];

fn block_by_number(with_transactions: bool) -> (&'static str, Value) {
    ("eth_getBlockByNumber", json!(["0x64", with_transactions]))
}

fn block_by_hash() -> (&'static str, Value) {
    ("eth_getBlockByHash", json!([hash(0xb1), false]))
}

fn transaction_by_hash() -> (&'static str, Value) {
    ("eth_getTransactionByHash", json!([hash(1)]))
}

fn transaction_receipt() -> (&'static str, Value) {
    ("eth_getTransactionReceipt", json!([hash(1)]))
}

fn block_receipts() -> (&'static str, Value) {
    (BLOCK_RECEIPTS, json!(["0x64"]))
}

fn logs(from: u64, to: u64) -> (&'static str, Value) {
    let filter = json!([{"fromBlock": format!("{from:#x}"), "toBlock": format!("{to:#x}")}]);
    ("eth_getLogs", filter)
}

#[tokio::test]
async fn only_agreed_answers_are_cached() {
    for request in [
        block_by_number(false),
        block_by_number(true),
        block_by_hash(),
        transaction_by_hash(),
        transaction_receipt(),
        logs(90, 100),
    ] {
        let setup = Setup::new(&["0xaa", "0xbb"], consensus(&METHODS)).await;
        for _ in 0..2 {
            assert_eq!(setup.call(&request).await.1, MISS, "{request:?}");
        }

        setup.add("provider-2", &Provider::start("0xbb").await).await;
        for status in [MISS, FULL, FULL] {
            let (answer, cache_status) = setup.call(&request).await;
            assert!(answer.contains("0xbb") && !answer.contains("0xaa"), "{request:?}: {answer}");
            assert_eq!(cache_status, status, "{request:?}");
        }
    }
}

#[tokio::test]
async fn only_agreed_block_receipts_are_cached() {
    // The block has to be in the cache first
    let setup = Setup::new(&["0xaa", "0xaa"], consensus(&METHODS)).await;
    setup.call(&block_by_number(false)).await;
    setup.upstreams.remove_upstream("provider-1");
    setup.add("provider-1", &Provider::start("0xbb").await).await;
    assert_eq!(setup.statuses(&[&block_receipts(), &block_receipts()]).await, [MISS, MISS]);
    assert!(setup.cache.get_receipt(&[1; 32]).is_none());

    setup.add("provider-2", &Provider::start("0xbb").await).await;
    let requests = [&block_receipts(), &block_receipts(), &transaction_receipt(), &logs(100, 100)];
    assert_eq!(setup.statuses(&requests).await, [MISS, FULL, FULL, FULL]);
    assert!(setup.call(&block_receipts()).await.0.contains("0xbb"));
}

/// One provider is not enough for the cache, whether the others failed or do not exist.
#[tokio::test]
async fn an_answer_that_nobody_confirms_is_not_cached() {
    let requests =
        [block_by_number(true), transaction_by_hash(), transaction_receipt(), logs(100, 100)];
    for request in requests {
        let setup = Setup::new(&["0xaa"], consensus(&METHODS)).await;
        for _ in 0..2 {
            let (answer, status) = setup.call(&request).await;
            assert!(answer.contains("0xaa"), "{request:?}");
            assert_eq!(status, MISS, "{request:?}");
        }
    }
}

#[tokio::test]
async fn only_agreed_logs_of_missing_ranges_are_cached() {
    let setup = Setup::new(&["0xaa", "0xbb"], consensus(&METHODS)).await;
    // Both have no logs in these blocks. A log is needed for a partial hit
    setup.call(&logs(80, 99)).await;
    let cached = prism_core::cache::types::LogRecord::new(
        [1; 20],
        [None; 4],
        vec![1],
        [2; 32],
        [3; 32],
        0,
        false,
    );
    let id = prism_core::cache::types::LogId::new(90, 0);
    setup.cache.insert_logs_bulk_no_stats(vec![(id, cached)]).await;

    assert_eq!(setup.statuses(&[&logs(80, 100), &logs(80, 100)]).await, [PARTIAL, PARTIAL]);
    setup.add("provider-2", &Provider::start("0xbb").await).await;
    assert_eq!(setup.statuses(&[&logs(80, 100), &logs(80, 100)]).await, [PARTIAL, FULL]);
    assert!(setup.call(&logs(80, 100)).await.0.contains("0xbb"));
}

/// Most answers fill the cache for several methods, and only some of them need consensus.
#[tokio::test]
async fn answers_of_one_provider_are_not_used_for_methods_with_consensus() {
    let (with, without) = (block_by_number(true), block_by_number(false));
    let (transaction, receipt, logs) =
        (transaction_by_hash(), transaction_receipt(), logs(100, 100));
    let receipts = block_receipts();
    let all = [&with, &without, &transaction, &receipt, &logs];

    // Receipts contain the logs, but only the logs need consensus
    let setup = Setup::new(&["0xaa", "0xbb"], consensus(&["eth_getLogs"])).await;
    setup.statuses(&all).await;
    assert_eq!(setup.statuses(&all).await, [FULL, FULL, FULL, FULL, MISS]);
    let setup = Setup::new(&["0xaa", "0xbb"], consensus(&["eth_getLogs"])).await;
    let requests = [&without, &receipts, &receipts, &logs];
    assert_eq!(setup.statuses(&requests).await, [MISS, MISS, FULL, MISS]);

    let setup = Setup::new(&["0xaa", "0xbb"], consensus(&["eth_getTransactionReceipt"])).await;
    let requests = [&without, &receipts, &receipts, &receipt];
    assert_eq!(setup.statuses(&requests).await, [MISS, MISS, MISS, MISS]);

    // Blocks contain transactions, and transactions are used for blocks
    let setup = Setup::new(&["0xaa", "0xbb"], consensus(&["eth_getTransactionByHash"])).await;
    let requests = [&with, &transaction, &without];
    assert_eq!(setup.statuses(&requests).await, [MISS, MISS, FULL]);
    let setup = Setup::new(&["0xaa", "0xbb"], consensus(&["eth_getBlockByNumber"])).await;
    assert_eq!(setup.statuses(&[&transaction, &transaction]).await, [MISS, MISS]);

    // The two kinds of requests for a block share a cache, which also says if there are receipts
    for method in ["eth_getBlockByNumber", "eth_getBlockByHash", BLOCK_RECEIPTS] {
        let setup = Setup::new(&["0xaa", "0xbb"], consensus(&[method])).await;
        for request in [&without, &block_by_hash()] {
            assert_eq!(setup.statuses(&[request, request]).await, [MISS, MISS], "{method}");
        }
    }
}

#[tokio::test]
async fn everything_is_cached_without_consensus() {
    let disabled = ConsensusConfig { enabled: false, ..consensus(&METHODS) };
    let (with, without) = (block_by_number(true), block_by_number(false));
    for consensus in [disabled, consensus(&[]), consensus(&["eth_call"])] {
        let setup = Setup::new(&["0xaa"], consensus.clone()).await;
        let requests = [&with, &without, &block_by_hash(), &transaction_by_hash()];
        assert_eq!(setup.statuses(&requests).await, [MISS, FULL, FULL, FULL]);
        let requests =
            [&block_receipts(), &block_receipts(), &transaction_receipt(), &logs(100, 100)];
        assert_eq!(setup.statuses(&requests).await, [MISS, FULL, FULL, FULL]);

        let setup = Setup::new(&["0xaa"], consensus).await;
        for request in [&transaction_receipt(), &transaction_by_hash(), &logs(90, 110)] {
            assert_eq!(setup.statuses(&[request, request]).await, [MISS, FULL], "{request:?}");
        }
        assert_eq!(setup.cache.log_cache.get_stats().await.log_store_size, 1);
    }
}

#[tokio::test]
async fn a_changed_configuration_applies_to_the_cache() {
    let setup = Setup::new(&["0xaa", "0xbb"], ConsensusConfig::default()).await;
    setup.upstreams.update_consensus_config(consensus(&METHODS)).await;
    let request = transaction_receipt();
    assert_eq!(setup.statuses(&[&request, &request]).await, [MISS, MISS]);
    setup.upstreams.update_consensus_config(ConsensusConfig::default()).await;
    assert_eq!(setup.statuses(&[&request, &request]).await, [MISS, FULL]);
}

/// Only as many providers as consensus needs are asked if they have a new block.
#[tokio::test]
async fn enough_providers_with_a_new_block_do_not_wait_for_others() {
    let request = ("eth_getBlockByNumber", json!([format!("{TIP:#x}"), false]));
    let setup = Setup::new(&["0xaa", "0xaa", "0xaa"], consensus(&METHODS)).await;
    let hanging = Provider::at_height("0xaa", 0).await;
    setup.add_unchecked("hanging", &hanging);
    let start = Instant::now();
    setup.call(&request).await;
    assert!(start.elapsed() < Duration::from_millis(500), "took {:?}", start.elapsed());
    assert_eq!(hanging.requests("eth_blockNumber"), 0);

    // With two, a third one is worth a short wait, but not more
    setup.upstreams.remove_upstream("provider-2");
    let start = Instant::now();
    setup.call(&request).await;
    assert!(start.elapsed() < Duration::from_millis(1500), "took {:?}", start.elapsed());
    assert_eq!(hanging.requests("eth_blockNumber"), 1);
}

/// Providers without a block answer with an empty list, which does not confirm anything.
#[tokio::test]
async fn logs_are_only_covered_as_far_as_enough_providers_have_the_blocks() {
    // The end of the range is above the height of everyone, so all of them are asked
    let (request, inside) = (logs(101, 600), logs(101, 110));
    let empty = Some(CacheStatus::Empty);
    for (heights, status) in [
        (vec![Some(TIP), Some(TIP - 100)], MISS),
        (vec![Some(TIP - 100), Some(TIP)], MISS),
        (vec![Some(TIP), None], MISS),
        (vec![Some(TIP), Some(TIP - 100), None], MISS),
        (vec![Some(TIP), Some(TIP)], empty.clone()),
        (vec![Some(TIP - 100), Some(TIP), Some(TIP)], empty.clone()),
        (vec![Some(TIP), Some(109)], MISS),
        (vec![Some(TIP), Some(110)], empty.clone()),
    ] {
        let setup = Setup::new(&[], consensus(&METHODS)).await;
        for (index, height) in heights.iter().enumerate() {
            let name = format!("provider-{index}");
            match height {
                Some(height) => {
                    setup.add(&name, &Provider::at_height("0xaa", *height).await).await;
                }
                None => setup.add_unchecked(&name, &Provider::start("0xaa").await),
            }
        }
        assert_eq!(setup.call(&request).await, ("[]".to_string(), MISS));
        assert_eq!(setup.call(&inside).await.1, status, "{heights:?}");
    }
}

#[tokio::test]
async fn ignored_fields_are_not_cached_for_other_methods() {
    let config = |methods: &[&str], method: &str, fields: &[&str]| ConsensusConfig {
        ignore_fields: [(method.to_string(), fields.iter().map(ToString::to_string).collect())]
            .into(),
        ..consensus(methods)
    };
    let (by_number, by_transaction) = ("eth_getBlockByNumber", "eth_getTransactionByHash");
    let single_receipt = "eth_getTransactionReceipt";
    let (with, without) = (block_by_number(true), block_by_number(false));
    let ignored = ["extraData", "transactions.*"];

    // Blocks are only used for this method, but transactions also for the other one
    let blocks = config(&[by_number, by_transaction], by_number, &ignored);
    let setup = Setup::new(&["0xaa", "0xbb"], blocks).await;
    let requests = [&with, &with, &without];
    assert_eq!(setup.statuses(&requests).await, [MISS, MISS, FULL]);
    assert!(setup.cache.get_transaction(&[1; 32]).is_none());

    // Blocks are used for all three methods for blocks
    let setup = Setup::new(&["0xaa", "0xbb"], config(&METHODS, by_number, &ignored)).await;
    assert_eq!(setup.statuses(&[&with, &with, &without]).await, [MISS; 3]);

    let receipts = config(&[single_receipt, "eth_getLogs"], single_receipt, &["logs.*.data"]);
    let setup = Setup::new(&["0xaa", "0xbb"], receipts).await;
    let receipt = transaction_receipt();
    assert_eq!(setup.statuses(&[&receipt, &receipt]).await, [MISS, FULL]);
    assert_eq!(setup.cache.log_cache.get_stats().await.log_store_size, 0);

    // Only this method uses the logs
    let setup = Setup::new(&["0xaa", "0xbb"], config(&METHODS, "eth_getLogs", &["*.data"])).await;
    let logs = logs(90, 110);
    assert_eq!(setup.statuses(&[&logs, &logs]).await, [MISS, FULL]);

    // Fields of other methods and an empty list make no difference
    for (method, fields) in [("eth_getBalance", &["x"][..]), (by_number, &[])] {
        let setup = Setup::new(&["0xaa", "0xaa"], config(&METHODS, method, fields)).await;
        let transaction = transaction_by_hash();
        assert_eq!(setup.statuses(&[&with, &with, &transaction]).await, [MISS, FULL, FULL]);
    }
}

/// Which providers have a new block is only checked for as many as are needed.
#[tokio::test]
async fn providers_with_an_unknown_height_are_reserves() {
    let request = ("eth_getBlockByNumber", json!([format!("{TIP:#x}"), false]));
    let config = |max_count: usize| ConsensusConfig {
        max_count,
        dispute_behavior: DisputeBehavior::RejectConflicts,
        ..consensus(&METHODS)
    };

    let setup = Setup::new(&["0xaa", "0xbb", "0xcc"], config(3)).await;
    let behind = Provider::at_height("0xaa", TIP - 1).await;
    let (current, last) = (Provider::start("0xbb").await, Provider::start("0xbb").await);
    for (name, provider) in [("behind", &behind), ("current", &current), ("last", &last)] {
        setup.add_unchecked(name, provider);
    }
    let (answer, _) = setup.call(&request).await;
    assert!(answer.contains("0xbb"), "{answer}");
    assert_eq!((behind.requests("eth_blockNumber"), behind.requests(request.0)), (1, 0));
    assert_eq!((current.requests("eth_blockNumber"), current.requests(request.0)), (1, 1));
    assert_eq!((last.requests("eth_blockNumber"), last.requests(request.0)), (0, 0));

    // Those without the block do not count for the limit of two times `max_count`
    let setup = Setup::new(&["0xaa", "0xbb"], config(2)).await;
    for index in 0..5 {
        setup.add_unchecked(&format!("behind-{index}"), &behind);
    }
    setup.add_unchecked("other", &Provider::start("0xcc").await);
    setup.add_unchecked("current", &current);
    let (answer, _) = setup.call(&request).await;
    assert!(answer.contains("0xbb"), "{answer}");
}
