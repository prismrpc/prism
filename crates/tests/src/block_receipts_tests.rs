//! `eth_getBlockReceipts` is answered from the cache only if the answer is complete.

use axum::{extract::State, routing::post, Json, Router};
use prism_core::{
    alerts::AlertManager,
    cache::{
        reorg_manager::{Head, ReorgManager, ReorgManagerConfig},
        CacheManager, CacheManagerConfig,
    },
    chain::ChainState,
    metrics::MetricsCollector,
    proxy::ProxyEngine,
    types::{CacheStatus, JsonRpcRequest, UpstreamConfig},
    upstream::UpstreamManagerBuilder,
};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

const MISS: Option<CacheStatus> = Some(CacheStatus::Miss);
const FULL: Option<CacheStatus> = Some(CacheStatus::Full);

/// The hash of block 100, and of another block at the same height.
const BLOCK: u8 = 0xb1;
const FORK: u8 = 0xb2;

fn hash(byte: u8) -> String {
    format!("0x{}", format!("{byte:02x}").repeat(32))
}

/// Block 100 with these transactions.
fn block(block_hash: u8, transactions: &[u8]) -> Value {
    let (zero, address) = (hash(0), format!("0x{}", "11".repeat(20)));
    let transactions: Vec<_> = transactions.iter().map(|tx| hash(*tx)).collect();
    json!({
        "hash": hash(block_hash), "number": "0x64", "parentHash": zero, "timestamp": "0x1",
        "gasLimit": "0x1", "gasUsed": "0x1", "miner": address, "extraData": "0x",
        "logsBloom": "0x00", "transactionsRoot": zero, "stateRoot": zero, "receiptsRoot": zero,
        "transactions": transactions
    })
}

/// A receipt with one log.
fn receipt(block_hash: u8, transaction: u8, index: u64) -> Value {
    let address = format!("0x{}", "22".repeat(20));
    let index = format!("{index:#x}");
    json!({
        "type": "0x2", "status": "0x1", "cumulativeGasUsed": "0x5208", "gasUsed": "0x5208",
        "logsBloom": format!("0x{}", "00".repeat(256)), "effectiveGasPrice": "0x3b9aca07",
        "transactionHash": hash(transaction), "transactionIndex": index,
        "blockHash": hash(block_hash), "blockNumber": "0x64",
        "from": address, "to": address, "contractAddress": null,
        "logs": [{
            "address": address, "topics": [hash(5)], "data": "0x01", "blockNumber": "0x64",
            "blockHash": hash(block_hash), "transactionHash": hash(transaction),
            "transactionIndex": index, "logIndex": index, "removed": false,
            "blockTimestamp": "0x676e0001"
        }]
    })
}

/// The receipts of block 100 with the transactions 1, 2 and 3.
fn receipts() -> Vec<Value> {
    (1..).zip(0..3).map(|(tx, index)| receipt(BLOCK, tx, index)).collect()
}

/// A provider whose answers can be changed. It counts the requests for block receipts.
#[derive(Clone, Default)]
struct Provider {
    block: Arc<Mutex<Value>>,
    receipts: Arc<Mutex<Value>>,
    delay: Arc<Mutex<Duration>>,
    requests: Arc<Mutex<usize>>,
}

impl Provider {
    async fn answer(State(provider): State<Self>, Json(request): Json<Value>) -> Json<Value> {
        let result = match request["method"].as_str().unwrap() {
            "eth_getBlockByNumber" | "eth_getBlockByHash" => provider.block.lock().unwrap().clone(),
            "eth_getBlockReceipts" => {
                *provider.requests.lock().unwrap() += 1;
                let (answer, delay) =
                    (provider.receipts.lock().unwrap().clone(), *provider.delay.lock().unwrap());
                tokio::time::sleep(delay).await;
                answer
            }
            "eth_getTransactionReceipt" => {
                let receipts = provider.receipts.lock().unwrap();
                let mut receipts = receipts.as_array().unwrap().iter();
                receipts.find(|r| r["transactionHash"] == request["params"][0]).cloned().into()
            }
            "eth_getLogs" => json!([]),
            _ => Value::Null,
        };
        Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
    }
}

struct Setup {
    provider: Provider,
    engine: Arc<ProxyEngine>,
    cache: Arc<CacheManager>,
    chain: Arc<ChainState>,
    reorgs: ReorgManager,
}

impl Setup {
    async fn new(block: Value, receipts: Value) -> Self {
        Self::at_tip(130, block, receipts).await
    }

    async fn at_tip(tip: u64, block: Value, receipts: Value) -> Self {
        let provider = Provider::default();
        *provider.block.lock().unwrap() = block;
        *provider.receipts.lock().unwrap() = receipts;
        let app = Router::new().route("/", post(Provider::answer)).with_state(provider.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let chain = Arc::new(ChainState::new());
        let _ = chain.update_tip_simple(tip).await;
        let cache = CacheManager::new(&CacheManagerConfig::default(), chain.clone()).unwrap();
        let cache = Arc::new(cache);
        let upstreams = UpstreamManagerBuilder::new().chain_state(chain.clone()).build().unwrap();
        upstreams.add_upstream(UpstreamConfig {
            name: "provider".into(),
            url,
            timeout_seconds: 10,
            ..UpstreamConfig::default()
        });
        let engine = Arc::new(ProxyEngine::new(
            cache.clone(),
            Arc::new(upstreams),
            Arc::new(MetricsCollector::new().unwrap()),
            Arc::new(AlertManager::new()),
        ));
        let reorgs = ReorgManager::new(ReorgManagerConfig::default(), chain.clone(), cache.clone());
        Self { provider, engine, cache, chain, reorgs }
    }

    /// Same as [`Self::new`], but the block is in the cache already.
    async fn with_cached_block(block: Value, receipts: Value) -> Self {
        let setup = Self::new(block, receipts).await;
        setup.load_block().await;
        setup
    }

    async fn load_block(&self) {
        self.call("eth_getBlockByNumber", json!(["0x64", false])).await;
        assert!(self.cache.get_block_by_number(100).is_some());
    }

    async fn call(&self, method: &str, params: Value) -> (Value, Option<CacheStatus>) {
        let request = JsonRpcRequest::new(method, Some(params), json!(1));
        let response = self.engine.process_request(request).await.unwrap();
        assert!(response.error.is_none(), "{:?}", response.error);
        (response.result.unwrap_or_default(), response.cache_status)
    }

    async fn block_receipts(&self, block: Value) -> (Value, Option<CacheStatus>) {
        self.call("eth_getBlockReceipts", json!([block])).await
    }

    /// Returns the number of logs of block 100. The provider says that it has none.
    async fn logs(&self) -> (usize, Option<CacheStatus>) {
        let filter = json!([{"fromBlock": "0x64", "toBlock": "0x64"}]);
        let (logs, status) = self.call("eth_getLogs", filter).await;
        (logs.as_array().unwrap().len(), status)
    }

    fn requests(&self) -> usize {
        *self.provider.requests.lock().unwrap()
    }
}

#[tokio::test]
async fn cached_receipts_equal_those_of_the_provider() {
    let mut list = receipts();
    // A blob transaction, one that sets code, and one of another network that creates a contract
    list[0]["type"] = json!("0x3");
    list[0]["blobGasUsed"] = json!("0x20000");
    list[0]["blobGasPrice"] = json!("0x1");
    list[1]["type"] = json!("0x4");
    list[1]["status"] = json!("0x0");
    list[1]["logs"] = json!([]);
    list[1]["effectiveGasPrice"] = json!("0x10000000000000000");
    list[2]["type"] = json!("0x7e");
    list[2]["contractAddress"] = list[2]["to"].take();
    list[2]["depositNonce"] = json!("0x7");
    list[2]["l1FeeScalar"] = json!("0.684");
    list[2]["futureField"] = json!({"list": [1, null], "flag": true});
    list[2]["logs"][0]["futureField"] = json!(["0x1"]);
    let list = Value::Array(list);
    let setup = Setup::with_cached_block(block(BLOCK, &[1, 2, 3]), list.clone()).await;

    let blocks_read = setup.cache.block_cache.hit_count();
    assert_eq!(setup.block_receipts(json!("0x64")).await, (list.clone(), MISS));
    for param in [
        json!("0x64"),
        json!(hash(BLOCK)),
        json!({"blockNumber": "0x64"}),
        json!({"blockHash": hash(BLOCK)}),
    ] {
        assert_eq!(setup.block_receipts(param.clone()).await, (list.clone(), FULL), "{param}");
    }
    assert_eq!(setup.requests(), 1);
    assert_eq!(setup.cache.block_cache.hit_count(), blocks_read, "these are no block requests");
    let receipts = &setup.cache.transaction_cache;
    let lookups = (receipts.receipt_hit_count(), receipts.receipt_miss_count());
    assert_eq!(lookups, (4, 1), "one for each request");

    let metrics = setup.engine.get_metrics_collector().get_prometheus_metrics();
    for name in ["rpc_cache_hits_total", "rpc_cache_misses_total"] {
        let counted = format!(r#"{name}{{method="eth_getBlockReceipts"}}"#);
        assert!(metrics.contains(&counted), "{counted}");
    }
}

#[tokio::test]
async fn receipts_and_logs_of_the_block_are_cached_as_well() {
    let setup = Setup::with_cached_block(block(BLOCK, &[1, 2, 3]), json!(receipts())).await;
    setup.block_receipts(json!("0x64")).await;

    let answer = setup.call("eth_getTransactionReceipt", json!([hash(2)])).await;
    assert_eq!(answer, (receipt(BLOCK, 2, 1), FULL));
    assert_eq!(setup.logs().await, (3, FULL));
}

/// A provider can return the receipts of an abandoned block if it is asked for its hash.
#[tokio::test]
async fn logs_are_not_cached_if_the_block_is_requested_by_its_hash() {
    let setup = Setup::with_cached_block(block(BLOCK, &[1, 2, 3]), json!(receipts())).await;
    setup.block_receipts(json!(hash(BLOCK))).await;

    assert_eq!(setup.block_receipts(json!(hash(BLOCK))).await, (json!(receipts()), FULL));
    assert_eq!(setup.logs().await, (0, MISS));
}

/// Without a WebSocket connection, nobody tells Prism that a block near the tip was replaced.
#[tokio::test]
async fn logs_of_a_block_near_the_tip_are_not_cached() {
    let setup = Setup::at_tip(111, block(BLOCK, &[1, 2, 3]), json!(receipts())).await;
    setup.load_block().await;
    setup.block_receipts(json!("0x64")).await;
    assert_eq!(setup.block_receipts(json!("0x64")).await, (json!(receipts()), FULL));

    let _ = setup.chain.update_tip_simple(130).await;
    assert_eq!(setup.logs().await, (0, MISS));
}

#[tokio::test]
async fn data_of_a_replaced_block_is_removed_if_the_block_is_requested_by_its_number() {
    for (param, is_confirmed) in [(json!("0x64"), true), (json!(hash(BLOCK)), false)] {
        let old_receipt = receipt(FORK, 9, 9);
        let setup =
            Setup::with_cached_block(block(BLOCK, &[1, 2, 3]), json!([old_receipt.clone()])).await;
        let answer = setup.call("eth_getTransactionReceipt", json!([hash(9)])).await;
        assert_eq!(answer, (old_receipt, MISS));
        *setup.provider.receipts.lock().unwrap() = json!(receipts());

        setup.block_receipts(param.clone()).await;

        // The hash alone does not show which of the blocks is the current one
        let status = if is_confirmed { FULL } else { MISS };
        assert_eq!(setup.cache.get_receipt(&[9; 32]).is_none(), is_confirmed, "{param}");
        assert_eq!(setup.block_receipts(param.clone()).await, (json!(receipts()), status));
        let logs = if is_confirmed { (3, FULL) } else { (0, MISS) };
        assert_eq!(setup.logs().await, logs, "{param}");
    }
}

#[tokio::test]
async fn an_answer_that_does_not_fit_the_block_is_not_cached() {
    let change = |change: &dyn Fn(&mut Vec<Value>)| {
        let mut list = receipts();
        change(&mut list);
        Value::Array(list)
    };
    for (what, list) in [
        ("empty", json!([])),
        ("the last one is missing", change(&|list| drop(list.pop()))),
        ("the first one is missing", change(&|list| drop(list.remove(0)))),
        ("one too many", change(&|list| list.push(receipt(BLOCK, 4, 3)))),
        ("one of them twice", change(&|list| list[1] = list[0].clone())),
        ("wrong order", change(&|list| list.swap(0, 1))),
        ("wrong position", change(&|list| list[1]["transactionIndex"] = json!("0x5"))),
        ("other transaction", change(&|list| list[2] = receipt(BLOCK, 4, 2))),
        ("other block", change(&|list| list[2] = receipt(FORK, 3, 2))),
        ("other number", change(&|list| list[2]["blockNumber"] = json!("0x65"))),
        (
            "log of another block",
            change(&|list| list[2]["logs"][0]["blockHash"] = json!(hash(FORK))),
        ),
        (
            "log of another height",
            change(&|list| list[2]["logs"][0]["blockNumber"] = json!("0x65")),
        ),
        (
            "log of another transaction",
            change(&|list| {
                list[2]["logs"][0]["transactionHash"] = json!(hash(1));
            }),
        ),
        ("no logs", change(&|list| list[2]["logs"] = Value::Null)),
    ] {
        let setup = Setup::with_cached_block(block(BLOCK, &[1, 2, 3]), list.clone()).await;
        for _ in 0..2 {
            assert_eq!(setup.block_receipts(json!("0x64")).await, (list.clone(), MISS), "{what}");
        }
        for transaction in 1..=4 {
            assert!(setup.cache.get_receipt(&[transaction; 32]).is_none(), "{what}");
        }
        let filter = json!([{"fromBlock": "0x64", "toBlock": "0x64"}]);
        assert_eq!(setup.call("eth_getLogs", filter).await.1, MISS, "{what}");
    }
}

/// Receipts of blocks before Byzantium have no status, so the cache cannot hold them.
#[tokio::test]
async fn a_receipt_that_cannot_be_cached_is_not_left_out() {
    let mut list = receipts();
    list[1].as_object_mut().unwrap().remove("status");
    list[1]["root"] = json!(hash(9));
    let list = Value::Array(list);
    let setup = Setup::with_cached_block(block(BLOCK, &[1, 2, 3]), list.clone()).await;
    for _ in 0..2 {
        assert_eq!(setup.block_receipts(json!("0x64")).await, (list.clone(), MISS));
    }
}

#[tokio::test]
async fn an_empty_block_has_no_receipts() {
    let setup = Setup::with_cached_block(block(BLOCK, &[]), json!([])).await;
    assert_eq!(setup.block_receipts(json!("0x64")).await, (json!([]), FULL));
    assert_eq!(setup.block_receipts(json!(hash(BLOCK))).await, (json!([]), FULL));
    assert_eq!(setup.requests(), 0);
}

#[tokio::test]
async fn receipts_of_an_unknown_block_are_not_cached() {
    let setup = Setup::new(block(BLOCK, &[1, 2, 3]), json!(receipts())).await;
    for param in [json!("0x64"), json!(hash(BLOCK))] {
        assert_eq!(setup.block_receipts(param).await, (json!(receipts()), MISS));
    }
    assert!(setup.cache.get_receipt(&[1; 32]).is_none());

    // The hash of a block does not tell if it is part of the chain
    setup.call("eth_getBlockByHash", json!([hash(BLOCK), false])).await;
    assert!(setup.cache.get_block_by_hash(&[BLOCK; 32]).is_some());
    for _ in 0..2 {
        assert_eq!(setup.block_receipts(json!(hash(BLOCK))).await, (json!(receipts()), MISS));
    }
    assert!(setup.cache.get_receipt(&[1; 32]).is_none());

    let setup = Setup::new(Value::Null, Value::Null).await;
    for _ in 0..2 {
        assert_eq!(setup.block_receipts(json!("0x64")).await, (Value::Null, MISS));
    }
}

/// The transactions of an abandoned block are usually in the current one too.
#[tokio::test]
async fn receipts_of_an_abandoned_block_do_not_replace_the_current_ones() {
    let setup = Setup::with_cached_block(block(BLOCK, &[1, 2, 3]), json!(receipts())).await;
    setup.block_receipts(json!("0x64")).await;

    let list: Vec<_> = (1..).zip(0..3).map(|(tx, index)| receipt(FORK, tx, index)).collect();
    *setup.provider.block.lock().unwrap() = block(FORK, &[1, 2, 3]);
    *setup.provider.receipts.lock().unwrap() = json!(list);
    setup.call("eth_getBlockByHash", json!([hash(FORK), false])).await;
    assert!(setup.cache.get_block_by_hash(&[FORK; 32]).is_some());
    for _ in 0..2 {
        assert_eq!(setup.block_receipts(json!(hash(FORK))).await, (json!(list), MISS));
    }

    assert_eq!(setup.block_receipts(json!("0x64")).await, (json!(receipts()), FULL));
    let answer = setup.call("eth_getTransactionReceipt", json!([hash(1)])).await;
    assert_eq!(answer, (receipt(BLOCK, 1, 0), FULL));
}

#[tokio::test]
async fn tags_and_unknown_parameters_are_sent_to_the_provider() {
    let setup = Setup::with_cached_block(block(BLOCK, &[1, 2, 3]), json!(receipts())).await;
    setup.block_receipts(json!("0x64")).await;
    let blocks = [
        json!("latest"),
        json!("pending"),
        json!("safe"),
        json!("finalized"),
        json!("earliest"),
        json!({"blockNumber": "latest"}),
        json!({"blockHash": hash(BLOCK), "requireCanonical": true}),
        json!("100"),
        json!(100),
        json!(null),
    ];
    for (count, param) in (2..).zip(blocks) {
        assert_eq!(setup.block_receipts(param.clone()).await.1, MISS, "{param}");
        assert_eq!(setup.requests(), count, "{param}");
    }
}

fn head(block_hash: u8) -> Head {
    Head { number: 100, hash: [block_hash; 32], parent_hash: Some([0; 32]) }
}

#[tokio::test]
async fn a_replaced_block_is_not_answered_from_the_cache() {
    let setup = Setup::with_cached_block(block(BLOCK, &[1, 2, 3]), json!(receipts())).await;
    setup.block_receipts(json!("0x64")).await;
    setup.reorgs.update_head(head(FORK)).await;

    // The provider lags behind and still has the old block
    for _ in 0..2 {
        assert_eq!(setup.block_receipts(json!("0x64")).await.1, MISS);
        setup.call("eth_getBlockByNumber", json!(["0x64", false])).await;
    }
    assert!(setup.cache.get_receipt(&[1; 32]).is_none());
}

#[tokio::test]
async fn an_answer_from_before_a_reorg_is_not_cached() {
    let setup = Setup::with_cached_block(block(BLOCK, &[1, 2, 3]), json!(receipts())).await;
    *setup.provider.delay.lock().unwrap() = Duration::from_millis(300);
    let engine = setup.engine.clone();
    let request = JsonRpcRequest::new("eth_getBlockReceipts", Some(json!(["0x64"])), json!(1));
    let call = tokio::spawn(async move { engine.process_request(request).await });
    while setup.requests() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Prism learns of the reorg, and gets the new block, which has the same transactions
    setup.reorgs.update_head(head(FORK)).await;
    *setup.provider.block.lock().unwrap() = block(FORK, &[1, 2, 3]);
    setup.call("eth_getBlockByNumber", json!(["0x64", false])).await;
    // A second reorg brings the first block back, so that its hash is the current one again
    setup.reorgs.update_head(head(BLOCK)).await;
    *setup.provider.block.lock().unwrap() = block(BLOCK, &[1, 2, 3]);
    setup.call("eth_getBlockByNumber", json!(["0x64", false])).await;

    call.await.unwrap().unwrap();
    assert!(setup.cache.get_receipt(&[1; 32]).is_none(), "blocks were invalidated meanwhile");
}

#[tokio::test]
async fn hit_rate_of_blocks_is_about_what_clients_requested() {
    let setup = Setup::new(block(BLOCK, &[1]), json!([])).await;
    let counts = || {
        let blocks = &setup.cache.block_cache;
        (blocks.hit_count(), blocks.miss_count())
    };

    // As for each new block from a WebSocket
    drop(setup.cache.try_begin_fetch(100).expect("not cached yet"));
    assert_eq!(counts(), (0, 0));

    let request = |full: bool| setup.call("eth_getBlockByNumber", json!(["0x64", full]));
    assert_eq!(request(false).await.1, MISS);
    assert_eq!(counts(), (0, 1));
    assert!(setup.cache.try_begin_fetch(100).is_none(), "cached");
    assert_eq!(request(false).await.1, FULL);
    assert_eq!(setup.call("eth_getBlockByHash", json!([hash(BLOCK), false])).await.1, FULL);
    assert_eq!(counts(), (2, 1));

    // Only the hashes of the transactions are in the cache
    assert_eq!(request(true).await.1, MISS);
    assert_eq!(counts(), (2, 2));
}
