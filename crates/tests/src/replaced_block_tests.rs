//! Data of blocks that a reorg replaced must not be answered from the cache.
use crate::mock_infrastructure::RpcMockBuilder;
use prism_core::{
    alerts::AlertManager,
    cache::{
        reorg_manager::{Head, ReorgManager, ReorgManagerConfig},
        types::{LogFilter, LogId, LogRecord},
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
    fmt::Write,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

fn h(chain: u8, n: u64) -> [u8; 32] {
    let mut x = [chain; 32];
    x[..8].copy_from_slice(&n.to_be_bytes());
    x
}
fn hx(b: &[u8]) -> String {
    b.iter().fold(String::from("0x"), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}
fn head(c: u8, n: u64, p: u8) -> Head {
    Head { number: n, hash: h(c, n), parent_hash: Some(h(p, n - 1)) }
}

fn receipt(chain: u8, block: u64) -> Value {
    json!({
        "transactionHash": hx(&[0x77; 32]), "transactionIndex": "0x0",
        "blockHash": hx(&h(chain, block)), "blockNumber": format!("{block:#x}"),
        "from": hx(&[1; 20]), "to": hx(&[2; 20]), "cumulativeGasUsed": "0x5208",
        "gasUsed": "0x5208", "contractAddress": null, "effectiveGasPrice": "0x1",
        "status": "0x1", "type": "0x2", "logsBloom": hx(&[0; 256]),
        "logs": [{"address": hx(&[9; 20]), "topics": [hx(&[5; 32])], "data": "0x01",
            "blockNumber": format!("{block:#x}"), "blockHash": hx(&h(chain, block)),
            "transactionHash": hx(&[0x77; 32]), "transactionIndex": "0x0", "logIndex": "0x0", "removed": false}]
    })
}
fn block(chain: u8, n: u64) -> Value {
    json!({
        "hash": hx(&h(chain, n)), "number": format!("{n:#x}"), "parentHash": hx(&h(b'A', n - 1)),
        "timestamp": "0x1", "gasLimit": "0x1", "gasUsed": "0x1", "miner": hx(&[1; 20]),
        "extraData": "0x", "logsBloom": hx(&[0; 256]), "transactionsRoot": hx(&[1; 32]),
        "stateRoot": hx(&[1; 32]), "receiptsRoot": hx(&[1; 32]), "transactions": [], "uncles": []
    })
}

struct Rig {
    engine: Arc<ProxyEngine>,
    cache: Arc<CacheManager>,
    reorgs: ReorgManager,
}

fn rig(url: &str) -> Rig {
    let chain = Arc::new(ChainState::new());
    let cache = Arc::new(CacheManager::new(&CacheManagerConfig::default(), chain.clone()).unwrap());
    let ups = Arc::new(UpstreamManagerBuilder::new().chain_state(chain.clone()).build().unwrap());
    ups.add_upstream(UpstreamConfig {
        name: "p".into(),
        url: url.into(),
        timeout_seconds: 10,
        ..UpstreamConfig::default()
    });
    let engine = Arc::new(ProxyEngine::new(
        cache.clone(),
        ups,
        Arc::new(MetricsCollector::new().unwrap()),
        Arc::new(AlertManager::new()),
    ));
    let reorgs = ReorgManager::new(ReorgManagerConfig::default(), chain, cache.clone());
    Rig { engine, cache, reorgs }
}
async fn call(e: &ProxyEngine, m: &str, p: Value) -> (Value, Option<CacheStatus>) {
    let r = e.process_request(JsonRpcRequest::new(m, Some(p), json!(1))).await.unwrap();
    (r.result.unwrap(), r.cache_status)
}

fn good_log() -> LogRecord {
    let topics = [Some([5; 32]), None, None, None];
    LogRecord::new([8; 20], topics, vec![2], [0x88; 32], h(b'A', 100), 0, false)
}

/// The provider is still on chain B, although the block of chain A is known.
#[tokio::test]
async fn answers_of_a_provider_that_lags_behind_are_not_cached() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_method("eth_getTransactionReceipt", &receipt(b'B', 100));
    mock.mock_method("eth_getBlockByNumber", &block(b'B', 100));
    let r = rig(&mock.url());
    for n in 90..=100 {
        r.reorgs.update_head(head(b'A', n, b'A')).await;
    }
    r.cache.insert_logs_bulk_no_stats(vec![(LogId::new(100, 0), good_log())]).await;
    r.cache.log_cache.mark_range_covered(100, 100);

    call(&r.engine, "eth_getTransactionReceipt", json!([hx(&[0x77; 32])])).await;
    call(&r.engine, "eth_getBlockByNumber", json!(["0x64", false])).await;
    for n in 101..=130 {
        r.reorgs.update_head(head(b'A', n, b'A')).await;
    }

    assert!(r.cache.get_receipt(&[0x77; 32]).is_none());
    assert!(r.cache.get_block_by_number(100).is_none());
    let (logs, status) =
        call(&r.engine, "eth_getLogs", json!([{"fromBlock": "0x64", "toBlock": "0x64"}])).await;
    assert_eq!(status, Some(CacheStatus::Full));
    assert_eq!(logs.as_array().unwrap().len(), 1, "{logs}");
    assert_eq!(logs[0]["blockHash"], hx(&h(b'A', 100)));
}

/// A receipt of chain B is cached before Prism learns that chain A has another block there.
#[tokio::test]
async fn new_head_drops_cached_data_of_another_block() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_method("eth_getTransactionReceipt", &receipt(b'B', 100));
    // The first head can also be the one after the replaced block
    for first_head in [100, 101] {
        let r = rig(&mock.url());
        r.reorgs.update_head(head(b'A', 99, b'A')).await;
        call(&r.engine, "eth_getTransactionReceipt", json!([hx(&[0x77; 32])])).await;
        assert!(r.cache.get_receipt(&[0x77; 32]).is_some());

        for n in first_head..=130 {
            r.reorgs.update_head(head(b'A', n, b'A')).await;
        }
        assert!(r.cache.get_receipt(&[0x77; 32]).is_none());
        r.cache.log_cache.mark_range_covered(100, 100);
        let (logs, missing) = r.cache.get_logs(&LogFilter::new(100, 100), 130).await;
        assert!(logs.is_empty() && missing.is_empty(), "{logs:?} {missing:?}");
    }
}

#[tokio::test]
async fn replaced_log_is_not_found_by_its_old_address() {
    let r = rig("http://127.0.0.1:1");
    let old = LogRecord { address: [9; 20], ..good_log() };
    r.cache.insert_logs_bulk_no_stats(vec![(LogId::new(100, 0), old)]).await;
    r.cache.insert_logs_bulk_no_stats(vec![(LogId::new(100, 0), good_log())]).await;
    r.cache.log_cache.mark_range_covered(100, 100);

    for (address, count) in [([9; 20], 0), ([8; 20], 1)] {
        let filter = LogFilter { address: Some(address), ..LogFilter::new(100, 100) };
        let (logs, missing) = r.cache.get_logs(&filter, 130).await;
        assert_eq!((logs.len(), missing.len()), (count, 0), "{address:?}");
    }
}

/// The block is replaced while the provider works on the requests.
#[tokio::test]
async fn answers_from_before_a_reorg_are_not_cached() {
    use axum::{extract::State, routing::post, Json, Router};
    #[derive(Clone, Default)]
    struct S {
        reorged: Arc<AtomicBool>,
    }
    async fn answer(State(s): State<S>, Json(q): Json<Value>) -> Json<Value> {
        let old = !s.reorged.load(Ordering::SeqCst);
        let c = if old { b'B' } else { b'A' };
        let result = match q["method"].as_str().unwrap() {
            "eth_getTransactionReceipt" => receipt(c, if old { 100 } else { 101 }),
            "eth_getBlockByNumber" => block(c, 100),
            _ => json!("0x65"),
        };
        if old {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Json(json!({"jsonrpc": "2.0", "id": q["id"], "result": result}))
    }
    let state = S::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route("/", post(answer)).with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let rig = rig(&url);
    for n in 90..=99 {
        rig.reorgs.update_head(head(b'A', n, b'A')).await;
    }
    rig.reorgs.update_head(head(b'B', 100, b'A')).await;
    let (for_receipt, for_block) = (rig.engine.clone(), rig.engine.clone());
    let receipt_call = tokio::spawn(async move {
        call(&for_receipt, "eth_getTransactionReceipt", json!([hx(&[0x77; 32])])).await
    });
    let block_call = tokio::spawn(async move {
        call(&for_block, "eth_getBlockByNumber", json!(["0x64", false])).await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    state.reorged.store(true, Ordering::SeqCst);
    rig.reorgs.update_head(head(b'A', 100, b'A')).await;
    receipt_call.await.unwrap();
    block_call.await.unwrap();
    for n in 101..=130 {
        rig.reorgs.update_head(head(b'A', n, b'A')).await;
    }
    let (receipt, _) =
        call(&rig.engine, "eth_getTransactionReceipt", json!([hx(&[0x77; 32])])).await;
    let (block, _) = call(&rig.engine, "eth_getBlockByNumber", json!(["0x64", false])).await;
    assert_eq!(block["hash"], json!(hx(&h(b'A', 100))), "replaced block by number");
    assert_eq!(receipt["blockHash"], json!(hx(&h(b'A', 101))), "replaced receipt");
}
