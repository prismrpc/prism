//! Integration tests for the `newHeads` subscriptions of the runtime.
//!
//! A mock provider counts the WebSocket connections it gets, and misbehaves in the ways that
//! real providers do: it closes connections at once, or rejects the subscription.

use crate::mock_infrastructure::BlockResponseBuilder;
use futures_util::{SinkExt, StreamExt};
use prism_core::{
    cache::types::LogFilter,
    config::{AppConfig, CacheConfig, UpstreamProvider, UpstreamsConfig},
    runtime::{PrismRuntime, PrismRuntimeBuilder},
    types::{CacheStatus, JsonRpcRequest},
    upstream::{manager::CreateUpstreamRequest, ConsensusConfig},
    verification::VerificationConfig,
};
use serde_json::{json, Value};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

/// What a [`Provider`] does once a client has subscribed.
#[derive(Clone, Copy)]
enum Behavior {
    /// Confirms the subscription, announces block 100 and keeps the connection open.
    Announce,
    /// Confirms the subscription, announces block 100 and closes the connection.
    AnnounceAndClose,
    /// Closes the connection without an answer.
    Close,
    /// Rejects the subscription, but keeps the connection open.
    Reject,
}

/// A WebSocket provider.
struct Provider {
    url: String,
    connections: Arc<AtomicUsize>,
    open: Arc<AtomicUsize>,
}

impl Provider {
    async fn start(behavior: Behavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        let (connections, open) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let counters = (Arc::clone(&connections), Arc::clone(&open));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counters.0.fetch_add(1, Ordering::SeqCst);
                let open = Arc::clone(&counters.1);
                tokio::spawn(async move {
                    let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                    open.fetch_add(1, Ordering::SeqCst);
                    serve(&mut socket, behavior).await;
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Self { url, connections, open }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

async fn serve(socket: &mut WebSocketStream<TcpStream>, behavior: Behavior) {
    let Some(Ok(Message::Text(request))) = socket.next().await else { return };
    let request: Value = serde_json::from_str(&request).unwrap();
    assert_eq!(request["method"], "eth_subscribe");

    let hash = format!("0x{}", "11".repeat(32));
    let head = json!({"jsonrpc": "2.0", "method": "eth_subscription", "params": {
        "subscription": "0x1",
        "result": {"number": "0x64", "hash": hash, "parentHash": hash}
    }});
    let confirmation = json!({"jsonrpc": "2.0", "id": request["id"], "result": "0x1"});
    let rejection = json!({"jsonrpc": "2.0", "id": request["id"], "error": {
        "code": -32601, "message": "notifications not supported"
    }});
    let (messages, close) = match behavior {
        Behavior::Announce => (vec![confirmation, head], false),
        Behavior::AnnounceAndClose => (vec![confirmation, head], true),
        Behavior::Close => (vec![], true),
        Behavior::Reject => (vec![rejection], false),
    };
    for message in messages {
        let _ = socket.send(Message::Text(message.to_string().into())).await;
    }
    if close {
        let _ = socket.close(None).await;
        return;
    }
    while let Some(Ok(_)) = socket.next().await {}
}

/// Starts a runtime with one provider. No HTTP requests are answered.
fn start_runtime(ws_url: Option<&str>) -> PrismRuntime {
    start_runtime_with("http://127.0.0.1:9/", ws_url, true)
}

fn start_runtime_with(https_url: &str, ws_url: Option<&str>, cache_enabled: bool) -> PrismRuntime {
    start(https_url, ws_url, cache_enabled, ConsensusConfig::default())
}

fn start_runtime_with_consensus(
    https_url: &str,
    ws_url: &str,
    consensus: ConsensusConfig,
) -> PrismRuntime {
    start(https_url, Some(ws_url), true, consensus)
}

fn start(
    https_url: &str,
    ws_url: Option<&str>,
    cache_enabled: bool,
    consensus: ConsensusConfig,
) -> PrismRuntime {
    PrismRuntimeBuilder::new()
        .with_config(AppConfig {
            upstreams: UpstreamsConfig {
                providers: vec![UpstreamProvider {
                    name: "provider".to_string(),
                    chain_id: 1,
                    https_url: https_url.to_string(),
                    wss_url: ws_url.map(String::from),
                    weight: 1,
                    timeout_seconds: 1,
                    circuit_breaker_threshold: 2,
                    circuit_breaker_timeout_seconds: 1,
                }],
                ..Default::default()
            },
            cache: CacheConfig { enabled: cache_enabled, ..Default::default() },
            consensus,
            // The hashes of these blocks are made up
            verification: VerificationConfig { enabled: false, ..Default::default() },
            ..Default::default()
        })
        .enable_websocket_subscriptions()
        .build()
        .unwrap()
}

/// Waits up to 5 seconds until the condition is met.
async fn eventually(what: &str, condition: impl Fn() -> bool) {
    let met = tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    assert!(met.await.is_ok(), "timed out: {what}");
}

async fn within<T>(seconds: u64, what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(seconds), future)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

#[tokio::test]
async fn test_connections_that_close_at_once_are_retried_with_a_growing_delay() {
    let provider = Provider::start(Behavior::Close).await;
    let runtime = start_runtime(Some(&provider.url));

    tokio::time::sleep(Duration::from_millis(3500)).await;
    // The first connection, and others after one and three seconds
    let connections = provider.connections();
    assert!((2..=3).contains(&connections), "{connections} connections in 3.5 seconds");
    runtime.shutdown().await;
}

#[tokio::test]
async fn test_connection_that_delivered_blocks_is_replaced_soon() {
    let provider = Provider::start(Behavior::AnnounceAndClose).await;
    let runtime = start_runtime(Some(&provider.url));

    tokio::time::sleep(Duration::from_millis(3500)).await;
    // The delay stays at one second, as each connection worked
    let connections = provider.connections();
    assert!((3..=4).contains(&connections), "{connections} connections in 3.5 seconds");
    assert_eq!(runtime.cache_manager().get_current_tip(), 100);
    runtime.shutdown().await;
}

#[tokio::test]
async fn test_rejected_subscription_is_a_failure() {
    let provider = Provider::start(Behavior::Reject).await;
    let runtime = start_runtime(Some(&provider.url));

    eventually("no second attempt", || provider.connections() >= 2).await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn test_provider_added_at_runtime_is_subscribed_to_until_it_is_removed() {
    let provider = Provider::start(Behavior::Announce).await;
    let runtime = start_runtime(None);
    let manager = Arc::clone(runtime.upstream_manager());

    let added = manager
        .add_dynamic_upstream(CreateUpstreamRequest {
            name: "added".to_string(),
            url: "http://127.0.0.1:9/".to_string(),
            ws_url: Some(provider.url.clone()),
            weight: 1,
            chain_id: 1,
            timeout_seconds: 1,
        })
        .unwrap();
    eventually("no block from the new provider", || {
        runtime.cache_manager().get_current_tip() == 100
    })
    .await;
    assert_eq!((provider.connections(), provider.open()), (1, 1));

    manager.remove_dynamic_upstream(&added.id).unwrap();
    eventually("the connection is still open", || provider.open() == 0).await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn test_shutdown_closes_connections() {
    let provider = Provider::start(Behavior::Announce).await;
    let runtime = start_runtime(Some(&provider.url));
    eventually("no connection", || provider.open() == 1).await;

    within(2, "shutdown", runtime.shutdown()).await;
    eventually("the connection is still open", || provider.open() == 0).await;
    assert_eq!(provider.connections(), 1);
}

#[tokio::test]
async fn test_cache_can_be_disabled() {
    let hash = format!("0x{}", "11".repeat(32));
    let block = BlockResponseBuilder::new(100).with_hash(&hash).with_parent_hash(&hash).build();
    for enabled in [true, false] {
        let requests = Arc::new(AtomicUsize::new(0));
        let mut http = mockito::Server::new_async().await;
        let body = json!({"jsonrpc": "2.0", "id": 1, "result": block}).to_string();
        let counter = Arc::clone(&requests);
        http.mock("POST", "/")
            .match_body(mockito::Matcher::Regex("eth_getBlockByNumber".into()))
            .with_body_from_request(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                body.clone().into()
            })
            .create_async()
            .await;
        let provider = Provider::start(Behavior::Announce).await;
        let runtime = start_runtime_with(&http.url(), Some(&provider.url), enabled);

        // An announced block is only fetched in advance to be cached
        eventually("no block", || runtime.cache_manager().get_current_tip() == 100).await;
        if enabled {
            eventually("the block is not cached", || {
                runtime.cache_manager().get_header_by_number(100).is_some()
            })
            .await;
        } else {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        assert_eq!(requests.load(Ordering::SeqCst), usize::from(enabled));

        for _ in 0..2 {
            let request =
                JsonRpcRequest::new("eth_getBlockByNumber", Some(json!(["0x64", false])), json!(1));
            let response = runtime.proxy_engine().process_request(request).await.unwrap();
            assert_eq!(response.result.unwrap()["hash"], json!(hash));
            let expected = if enabled {
                CacheStatus::Full
            } else {
                CacheStatus::Miss
            };
            assert_eq!(response.cache_status, Some(expected));
        }
        assert_eq!(requests.load(Ordering::SeqCst), if enabled { 1 } else { 2 });
        runtime.shutdown().await;
    }
}

/// Consensus compares the answers to requests. New blocks would come from one provider only.
#[tokio::test]
async fn test_new_blocks_are_not_loaded_if_they_need_consensus() {
    let hash = format!("0x{}", "11".repeat(32));
    let transaction = format!("0x{}", "aa".repeat(32));
    let address = format!("0x{}", "22".repeat(20));
    let mut block = BlockResponseBuilder::new(100).with_hash(&hash).with_parent_hash(&hash).build();
    block["transactions"] = json!([{
        "hash": transaction, "blockHash": hash, "blockNumber": "0x64", "transactionIndex": "0x0",
        "from": address, "to": address, "value": "0x0", "gas": "0x1", "gasPrice": "0x1",
        "input": "0x", "nonce": "0x0", "type": "0x0", "chainId": "0x1", "v": "0x1", "r": "0x1",
        "s": "0x1"
    }]);
    let receipts = json!([{
        "transactionHash": transaction, "transactionIndex": "0x0", "blockHash": hash,
        "blockNumber": "0x64", "from": address, "to": address, "cumulativeGasUsed": "0x1",
        "gasUsed": "0x1", "contractAddress": null, "logsBloom": "0x00", "status": "0x1",
        "type": "0x2", "effectiveGasPrice": "0x1",
        "logs": [{
            "address": address, "topics": [], "data": "0x", "blockNumber": "0x64",
            "blockHash": hash, "transactionHash": transaction, "transactionIndex": "0x0",
            "logIndex": "0x0", "removed": false
        }]
    }]);
    let consensus = |enabled: bool, methods: &[&str]| ConsensusConfig {
        enabled,
        methods: methods.iter().map(ToString::to_string).collect(),
        ..ConsensusConfig::default()
    };
    let (by_number, transactions) = ("eth_getBlockByNumber", "eth_getTransactionByHash");
    let single_receipt = "eth_getTransactionReceipt";

    // Which of the block, its transactions, its receipts and its logs are cached
    for (config, expected) in [
        (consensus(false, &[by_number, single_receipt, "eth_getLogs"]), [true; 4]),
        (consensus(true, &["eth_call"]), [true; 4]),
        (consensus(true, &["eth_getLogs"]), [true, true, true, false]),
        (consensus(true, &[single_receipt]), [true, true, false, false]),
        // Without the block, nothing shows if its receipts are complete
        (consensus(true, &[by_number]), [false; 4]),
        (consensus(true, &[transactions]), [true, false, true, true]),
        (consensus(true, &["eth_getBlockReceipts"]), [false; 4]),
        (ConsensusConfig { enabled: true, ..ConsensusConfig::default() }, [false; 4]),
    ] {
        let mut http = mockito::Server::new_async().await;
        let mut mocks = Vec::new();
        for (method, result, is_expected) in [
            ("eth_getBlockByNumber", &block, expected[0]),
            ("eth_getBlockReceipts", &receipts, expected[2]),
        ] {
            let mock = http
                .mock("POST", "/")
                .match_body(mockito::Matcher::Regex(method.into()))
                .with_body(json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string())
                .expect(usize::from(is_expected))
                .create_async()
                .await;
            mocks.push(mock);
        }
        let provider = Provider::start(Behavior::Announce).await;
        let runtime = start_runtime_with_consensus(&http.url(), &provider.url, config.clone());

        eventually("no block", || runtime.cache_manager().get_current_tip() == 100).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let cache = runtime.cache_manager();
        let filter = LogFilter::new(100, 100);
        let cached = [
            cache.get_block_by_number(100).is_some(),
            cache.get_transaction(&[0xaa; 32]).is_some(),
            cache.get_receipt(&[0xaa; 32]).is_some(),
            cache.log_cache.query_logs(&filter, 1000).await.1.is_empty(),
        ];
        assert_eq!(cached, expected, "{:?}", config.methods);
        for mock in mocks {
            mock.assert_async().await;
        }
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn test_new_blocks_are_loaded_once_they_do_not_need_consensus_anymore() {
    let hash = format!("0x{}", "11".repeat(32));
    let block = BlockResponseBuilder::new(100).with_hash(&hash).with_parent_hash(&hash).build();
    let mut http = mockito::Server::new_async().await;
    http.mock("POST", "/")
        .with_body(json!({"jsonrpc": "2.0", "id": 1, "result": block}).to_string())
        .create_async()
        .await;
    // Announces the same block again with each connection
    let provider = Provider::start(Behavior::AnnounceAndClose).await;
    let config = ConsensusConfig { enabled: true, ..ConsensusConfig::default() };
    let runtime = start_runtime_with_consensus(&http.url(), &provider.url, config);
    eventually("no second connection", || provider.connections() >= 2).await;
    let is_cached = || runtime.cache_manager().get_header_by_number(100).is_some();
    assert!(!is_cached());

    runtime
        .upstream_manager()
        .update_consensus_config(ConsensusConfig::default())
        .await;
    eventually("the block is not cached", is_cached).await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn test_receipts_of_an_announced_block_come_from_the_cache() {
    let hash = format!("0x{}", "11".repeat(32));
    let transactions = ["aa", "bb"].map(|byte| format!("0x{}", byte.repeat(32)));
    let mut block = BlockResponseBuilder::new(100).with_hash(&hash).with_parent_hash(&hash).build();
    block["transactions"] = json!(transactions);
    let address = format!("0x{}", "22".repeat(20));
    let receipts: Vec<_> = transactions
        .iter()
        .enumerate()
        .map(|(index, transaction)| {
            json!({
                "transactionHash": transaction, "transactionIndex": format!("{index:#x}"),
                "blockHash": hash, "blockNumber": "0x64", "from": address, "to": address,
                "cumulativeGasUsed": "0x1", "gasUsed": "0x1", "contractAddress": null,
                "logs": [], "logsBloom": "0x00", "status": "0x1", "type": "0x3",
                "effectiveGasPrice": "0x1", "blobGasPrice": "0x1", "blobGasUsed": "0x20000"
            })
        })
        .collect();

    // Each of them is only requested once, by Prism itself
    let mut http = mockito::Server::new_async().await;
    let mut mocks = Vec::new();
    for (method, result) in
        [("eth_getBlockByNumber", block), ("eth_getBlockReceipts", json!(receipts))]
    {
        let mock = http
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(method.into()))
            .with_body(json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string())
            .expect(1)
            .create_async()
            .await;
        mocks.push(mock);
    }
    let provider = Provider::start(Behavior::Announce).await;
    let runtime = start_runtime_with(&http.url(), Some(&provider.url), true);
    eventually("the receipts are not cached", || {
        runtime.cache_manager().get_receipt(&[0xbb; 32]).is_some()
    })
    .await;

    for block in ["0x64", &hash] {
        let request = JsonRpcRequest::new("eth_getBlockReceipts", Some(json!([block])), json!(1));
        let response = runtime.proxy_engine().process_request(request).await.unwrap();
        assert_eq!(response.cache_status, Some(CacheStatus::Full), "{block}");
        assert_eq!(response.result, Some(json!(receipts)), "{block}");
    }
    for mock in mocks {
        mock.assert_async().await;
    }
    runtime.shutdown().await;
}

#[tokio::test]
async fn test_calls_for_new_blocks_are_counted() {
    let requests = Arc::new(AtomicUsize::new(0));
    let hash = format!("0x{}", "11".repeat(32));
    let block = BlockResponseBuilder::new(100).with_hash(&hash).with_parent_hash(&hash).build();
    let mut http = mockito::Server::new_async().await;
    let counter = Arc::clone(&requests);
    http.mock("POST", "/")
        .with_body_from_request(move |request| {
            counter.fetch_add(1, Ordering::SeqCst);
            let body = request.utf8_lossy_body().unwrap();
            let result = if body.contains("eth_getBlockByNumber") {
                &block
            } else {
                &Value::Null
            };
            json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string().into()
        })
        .create_async()
        .await;
    let provider = Provider::start(Behavior::Announce).await;
    let runtime = start_runtime_with(&http.url(), Some(&provider.url), true);

    let metrics = || runtime.metrics_collector().get_prometheus_metrics();
    for method in ["eth_subscribe", "eth_getBlockByNumber", "eth_getBlockReceipts"] {
        let line = format!(
            r#"rpc_upstream_calls_total{{upstream="provider",method="{method}",reason="internal"}} "#
        );
        eventually(method, || metrics().contains(&line)).await;
    }
    // All HTTP requests, and the one for the subscription. The announced blocks do not count
    tokio::time::sleep(Duration::from_millis(200)).await;
    let calls = runtime.upstream_manager().get_http_client().calls().of_upstream("provider");
    assert_eq!((calls.client, calls.internal), (0, requests.load(Ordering::SeqCst) as u64 + 1));
    runtime.shutdown().await;
}
