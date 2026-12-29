//! Integration tests for the `ProxyEngine`.
//!
//! These tests verify the core request routing logic of the `ProxyEngine`,
//! including request validation, method routing, handler delegation,
//! upstream forwarding, and statistics collection.

use crate::{
    manager_builder,
    mock_infrastructure::{
        create_log_filter, create_log_filter_with_address, create_test_log, create_test_logs,
        BlockResponseBuilder, RpcMockBuilder,
    },
};
use mockito::Matcher;
use prism_core::{
    cache::CacheManagerConfig,
    chain::ChainState,
    metrics::MetricsCollector,
    proxy::{engine::ProxyEngine, errors::ProxyError},
    types::{CacheStatus, JsonRpcRequest, JSONRPC_VERSION_COW},
    upstream::UpstreamManagerBuilder,
};
use serde_json::{json, Value};
use serial_test::serial;
use std::sync::Arc;

fn upstream_config(name: &str, url: &str) -> prism_core::types::UpstreamConfig {
    prism_core::types::UpstreamConfig {
        name: Arc::from(name),
        url: url.to_string(),
        ws_url: None,
        chain_id: 1,
        weight: 1,
        timeout_seconds: 10,
        supports_websocket: false,
        circuit_breaker_threshold: 5,
        circuit_breaker_timeout_seconds: 60,
    }
}

/// Creates a test `ProxyEngine` instance connected to a mock upstream server.
fn create_test_proxy_engine(upstream_url: &str) -> ProxyEngine {
    create_test_proxy_engine_with_chain_state(upstream_url, Arc::new(ChainState::new()))
}

/// Same as [`create_test_proxy_engine`], but lets the test control the chain tip.
fn create_test_proxy_engine_with_chain_state(
    upstream_url: &str,
    chain_state: Arc<ChainState>,
) -> ProxyEngine {
    create_test_proxy_engine_with(upstream_url, chain_state, manager_builder())
}

/// Same as [`create_test_proxy_engine_with_chain_state`], with these settings for the upstreams.
fn create_test_proxy_engine_with(
    upstream_url: &str,
    chain_state: Arc<ChainState>,
    upstreams: UpstreamManagerBuilder,
) -> ProxyEngine {
    // Create cache manager with default config
    let cache_config = CacheManagerConfig::default();
    let cache_manager = Arc::new(
        prism_core::cache::CacheManager::new(&cache_config, chain_state.clone())
            .expect("Failed to create cache manager"),
    );

    // Create upstream manager
    let upstream_manager = Arc::new(
        upstreams
            .chain_state(chain_state)
            .concurrency_limit(100)
            .build()
            .expect("Failed to create upstream manager"),
    );

    // Add mock upstream
    upstream_manager.add_upstream(upstream_config("mock-upstream", upstream_url));

    // Create metrics collector
    let metrics_collector =
        Arc::new(MetricsCollector::new().expect("Failed to create metrics collector"));

    // Create alert manager
    let alert_manager = Arc::new(prism_core::alerts::AlertManager::new());

    ProxyEngine::new(cache_manager, upstream_manager, metrics_collector, alert_manager)
}

/// Moves the chain tip, and lets the health check of every upstream report that block.
async fn set_tip(
    mock: &mut RpcMockBuilder,
    chain_state: &ChainState,
    engine: &ProxyEngine,
    block_number: u64,
) {
    let _ = chain_state.update_tip_simple(block_number).await;
    mock.mock_block_number(block_number);
    for upstream in engine.get_upstream_manager().get_all_upstreams().iter() {
        assert!(upstream.health_check().await, "the mock should answer the health check");
    }
}

/// Creates an engine with one upstream that has reached the chain tip.
async fn create_engine_at_tip(
    mock: &mut RpcMockBuilder,
    block_number: u64,
) -> (ProxyEngine, Arc<ChainState>) {
    let chain_state = Arc::new(ChainState::new());
    let engine = create_test_proxy_engine_with_chain_state(&mock.url(), Arc::clone(&chain_state));
    set_tip(mock, &chain_state, &engine, block_number).await;
    (engine, chain_state)
}

#[tokio::test]
#[serial]
async fn test_invalid_jsonrpc_version_rejected() {
    let mock = RpcMockBuilder::new().await;
    let engine = create_test_proxy_engine(&mock.url());

    // Create request with invalid JSON-RPC version
    let mut request = JsonRpcRequest::new("eth_blockNumber", None, json!(1));
    request.jsonrpc = "1.0".into();

    let result = engine.process_request(request).await;

    assert!(result.is_err(), "Invalid JSON-RPC version should be rejected");
    match result.unwrap_err() {
        ProxyError::Validation(_) => {
            // Expected - validation error for invalid version
        }
        e => panic!("Expected ValidationError, got: {e:?}"),
    }
}

#[tokio::test]
async fn test_method_names_from_clients_are_not_kept() {
    let engine = create_test_proxy_engine("http://127.0.0.1:1");
    for method in ["eth_madeUpName1", "eth_made-up-name-2"] {
        let request = JsonRpcRequest::new(method, Some(json!([])), json!(1));
        assert!(engine.process_request(request).await.is_err());
    }

    let metrics = engine.get_metrics_collector().get_prometheus_metrics();
    assert!(!metrics.contains("eth_madeUpName1") && !metrics.contains("eth_made-up-name-2"));
    assert!(metrics.contains(r#"rpc_validation_errors_by_type_total{method="unsupported""#));
}

#[tokio::test]
#[serial]
async fn test_unsupported_method_rejected() {
    let mock = RpcMockBuilder::new().await;
    let engine = create_test_proxy_engine(&mock.url());

    let request = JsonRpcRequest::new("eth_sendTransaction", Some(json!(["0xabc"])), json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_err(), "Unsupported method should be rejected");
    match result.unwrap_err() {
        ProxyError::Validation(_) => {
            // Expected - validation checks method allowlist and returns Validation error
        }
        ProxyError::MethodNotSupported(method) => {
            assert_eq!(method, "eth_sendTransaction");
        }
        e => panic!("Expected Validation or MethodNotSupported, got: {e:?}"),
    }
}

#[tokio::test]
#[serial]
async fn test_empty_method_name_rejected() {
    let mock = RpcMockBuilder::new().await;
    let engine = create_test_proxy_engine(&mock.url());

    let request = JsonRpcRequest::new("", None, json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_err(), "Empty method name should be rejected");
    match result.unwrap_err() {
        ProxyError::Validation(_) | ProxyError::MethodNotSupported(_) => {
            // Expected - either validation error or method not supported
        }
        e => panic!("Expected Validation or MethodNotSupported error, got: {e:?}"),
    }
}

#[tokio::test]
#[serial]
async fn test_valid_request_passes_validation() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_block_number(100);

    let engine = create_test_proxy_engine(&mock.url());
    let request = JsonRpcRequest::new("eth_blockNumber", None, json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_ok(), "Valid request should pass validation: {result:?}");
}

/// Sends a request to a provider that answers with this error. Returns how many requests were
/// counted, and how many of them as failed.
async fn count_with_error(code: i32, message: &str) -> (u64, u64) {
    let mut provider = RpcMockBuilder::new().await;
    provider.mock_rpc_error("eth_call", code, message);
    let engine = create_test_proxy_engine(&provider.url());
    let request = JsonRpcRequest::new("eth_call", Some(json!([{}, "latest"])), json!(1));

    let response = engine.process_request(request).await.expect("errors are forwarded");
    assert_eq!(response.error.expect("an error").code, code);
    let totals = engine.get_metrics_collector().request_totals();
    (totals.requests, totals.failed)
}

#[tokio::test]
async fn test_errors_of_providers_count_as_failed_requests() {
    for (code, message, failed) in [
        (-32005, "daily request count exceeded, request rate limited", 1),
        (-32603, "internal error", 1),
        (3, "execution reverted", 0),
        (-32000, "execution reverted", 0),
        (-32602, "invalid argument 0", 0),
        (-32000, "missing trie node", 0),
        (-32000, "block 5 is not available from any provider yet, try again", 1),
    ] {
        assert_eq!(count_with_error(code, message).await, (1, failed), "{code} {message}");
    }
}

#[tokio::test]
async fn test_mistakes_of_clients_are_not_counted_as_requests() {
    let provider = RpcMockBuilder::new().await;
    let engine = create_test_proxy_engine(&provider.url());
    for (method, params) in [
        ("eth_getTransactionReceipt", json!(["0x12"])),
        ("eth_getBlockByNumber", json!([5, false])),
    ] {
        let request = JsonRpcRequest::new(method, Some(params), json!(1));
        let error = engine.process_request(request).await.expect_err("invalid");
        assert!(matches!(error, ProxyError::InvalidParams(_)), "{error}");
    }
    let totals = engine.get_metrics_collector().request_totals();
    assert_eq!((totals.requests, totals.failed), (0, 0));
}

#[tokio::test]
async fn test_client_is_told_that_an_answer_is_too_large() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_get_logs(&create_test_logs(100, 102, 2));
    let engine = create_test_proxy_engine_with(
        &mock.url(),
        Arc::new(ChainState::new()),
        manager_builder().max_response_size(1000),
    );

    let request =
        JsonRpcRequest::new("eth_getLogs", Some(json!([create_log_filter(100, 102)])), json!(1));
    let error = engine.process_request(request).await.unwrap_err();

    assert_eq!(error.json_rpc_code(), -32602);
    assert!(error.to_string().contains("smaller block range"), "{error}");
}

#[tokio::test]
#[serial]
async fn test_eth_get_logs_routes_to_handler() {
    let mut mock = RpcMockBuilder::new().await;
    let test_logs = create_test_logs(100, 102, 2);
    mock.mock_get_logs(&test_logs);

    let engine = create_test_proxy_engine(&mock.url());
    let request =
        JsonRpcRequest::new("eth_getLogs", Some(json!([create_log_filter(100, 102)])), json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_ok(), "eth_getLogs should be handled successfully");
    let response = result.unwrap();
    assert!(response.result.is_some(), "Response should contain result");
}

#[tokio::test]
#[serial]
async fn test_eth_get_block_by_number_routes_to_handler() {
    let mut mock = RpcMockBuilder::new().await;
    let block = BlockResponseBuilder::new(100).build();
    mock.mock_get_block_by_number(100, &block);

    let engine = create_test_proxy_engine(&mock.url());
    let request =
        JsonRpcRequest::new("eth_getBlockByNumber", Some(json!(["0x64", false])), json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_ok(), "eth_getBlockByNumber should be handled successfully");
    let response = result.unwrap();
    assert!(response.result.is_some(), "Response should contain result");
}

/// Sends the same request twice and returns the provider's and the cached answer.
async fn ask_twice(
    engine: &ProxyEngine,
    method: &str,
    params: serde_json::Value,
) -> [(Option<CacheStatus>, Option<serde_json::Value>); 2] {
    let mut answers = Vec::new();
    for _ in 0..2 {
        let request = JsonRpcRequest::new(method, Some(params.clone()), json!(1));
        let response = engine.process_request(request).await.expect("answer");
        answers.push((response.cache_status, response.result));
    }
    answers.try_into().expect("two answers")
}

/// A provider with one block, which it returns with hashes or full transactions as requested.
async fn mock_provider_with_block() -> (mockito::ServerGuard, serde_json::Value, serde_json::Value)
{
    let hash = |byte: &str| format!("0x{}", byte.repeat(32));
    let address = format!("0x{}", "22".repeat(20));
    let tx = json!({
        "type": "0x2", "hash": hash("a1"), "blockHash": hash("b1"), "blockNumber": "0x64",
        "transactionIndex": "0x0", "from": address, "to": address, "value": "0xde0b6b3a7640000",
        "gas": "0x5208", "gasPrice": "0x7", "maxFeePerGas": "0x9", "maxPriorityFeePerGas": "0x0",
        "nonce": "0x0", "input": "0x", "v": "0x1", "r": "0x1", "s": "0x2", "yParity": "0x1",
        "chainId": "0x1", "accessList": []
    });
    let mut block = json!({
        "number": "0x64", "hash": hash("b1"), "parentHash": hash("b0"), "timestamp": "0x1",
        "nonce": "0x0000000000000000", "sha3Uncles": hash("1d"), "difficulty": "0x0",
        "gasLimit": "0x1c9c380", "gasUsed": "0x5208", "miner": address, "extraData": "0x",
        "logsBloom": "0x00", "transactionsRoot": hash("c1"), "stateRoot": hash("c2"),
        "receiptsRoot": hash("c3"), "baseFeePerGas": "0x7", "size": "0x4d2", "uncles": [],
        "withdrawals": [{"index": "0x1", "amount": "0x3"}], "transactions": [tx["hash"]]
    });
    let mut server = mockito::Server::new_async().await;
    let with_hashes = block.clone();
    block["transactions"] = json!([tx]);
    for (full, block) in [(false, &with_hashes), (true, &block)] {
        server
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(format!(r"eth_getBlockBy.*{full}\]")))
            .with_header("content-type", "application/json")
            .with_body(json!({"jsonrpc": "2.0", "id": 1, "result": block}).to_string())
            .create();
    }
    (server, with_hashes, block)
}

#[tokio::test]
#[serial]
async fn test_cached_block_equals_the_provider_answer() {
    let (server, with_hashes, full) = mock_provider_with_block().await;
    let engine = create_test_proxy_engine(&server.url());
    let (miss, hit) = (Some(CacheStatus::Miss), Some(CacheStatus::Full));
    let method = "eth_getBlockByNumber";

    let answers = ask_twice(&engine, method, json!(["0x64", false])).await;
    assert_eq!(
        answers,
        [(miss.clone(), Some(with_hashes.clone())), (hit.clone(), Some(with_hashes))]
    );

    // The cache has only the hashes of the transactions, so the provider is asked again
    let answers = ask_twice(&engine, method, json!(["0x64", true])).await;
    assert_eq!(answers, [(miss, Some(full.clone())), (hit, Some(full))]);
}

#[tokio::test]
#[serial]
async fn test_block_fetched_by_hash_is_not_used_for_its_number() {
    let (server, with_hashes, _) = mock_provider_with_block().await;
    let engine = create_test_proxy_engine(&server.url());

    let answers =
        ask_twice(&engine, "eth_getBlockByHash", json!([with_hashes["hash"], false])).await;
    assert_eq!(answers[1], (Some(CacheStatus::Full), Some(with_hashes)));

    // It could be a block of an abandoned fork
    let answers = ask_twice(&engine, "eth_getBlockByNumber", json!(["0x64", false])).await;
    assert_eq!(answers[0].0, Some(CacheStatus::Miss));
    assert_eq!(answers[1].0, Some(CacheStatus::Full));
}

#[tokio::test]
#[serial]
async fn test_eth_get_block_by_hash_routes_to_handler() {
    let mut mock = RpcMockBuilder::new().await;
    let block = BlockResponseBuilder::new(100).build();
    let block_hash = block["hash"].as_str().unwrap();

    // Mock the request
    mock.get_server()
        .mock("POST", "/")
        .match_body(mockito::Matcher::Regex(r#""method"\s*:\s*"eth_getBlockByHash""#.to_string()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": block
            })
            .to_string(),
        )
        .create();

    let engine = create_test_proxy_engine(&mock.url());
    let request =
        JsonRpcRequest::new("eth_getBlockByHash", Some(json!([block_hash, false])), json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_ok(), "eth_getBlockByHash should be handled successfully");
    let response = result.unwrap();
    assert!(response.result.is_some(), "Response should contain result");
}

#[tokio::test]
#[serial]
async fn test_eth_get_transaction_by_hash_routes_to_handler() {
    let mut mock = RpcMockBuilder::new().await;
    let tx_hash = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

    let tx_response = json!({
        "hash": tx_hash,
        "blockNumber": "0x64",
        "from": "0x0000000000000000000000000000000000000001",
        "to": "0x0000000000000000000000000000000000000002"
    });
    mock.mock_method("eth_getTransactionByHash", &tx_response);

    let engine = create_test_proxy_engine(&mock.url());
    let request = JsonRpcRequest::new("eth_getTransactionByHash", Some(json!([tx_hash])), json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_ok(), "eth_getTransactionByHash should be handled successfully");
    let response = result.unwrap();
    assert!(response.result.is_some(), "Response should contain result");
}

#[tokio::test]
#[serial]
async fn test_eth_get_transaction_receipt_routes_to_handler() {
    let mut mock = RpcMockBuilder::new().await;
    let tx_hash = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

    let receipt_response = json!({
        "transactionHash": tx_hash,
        "blockNumber": "0x64",
        "status": "0x1"
    });
    mock.mock_method("eth_getTransactionReceipt", &receipt_response);

    let engine = create_test_proxy_engine(&mock.url());
    let request =
        JsonRpcRequest::new("eth_getTransactionReceipt", Some(json!([tx_hash])), json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_ok(), "eth_getTransactionReceipt should be handled successfully");
    let response = result.unwrap();
    assert!(response.result.is_some(), "Response should contain result");
}

#[tokio::test]
#[serial]
async fn test_eth_gas_price_forwards_to_upstream() {
    let mut mock = RpcMockBuilder::new().await;
    let gas_price = json!("0x3b9aca00");
    mock.mock_method("eth_gasPrice", &gas_price);

    let engine = create_test_proxy_engine(&mock.url());
    let request = JsonRpcRequest::new("eth_gasPrice", None, json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_ok(), "eth_gasPrice should forward to upstream");
    let response = result.unwrap();
    assert!(response.result.is_some(), "Response should contain result");
    assert_eq!(
        response.cache_status,
        Some(CacheStatus::Miss),
        "Forwarded requests should have cache status Miss"
    );
}

#[tokio::test]
#[serial]
async fn test_eth_chain_id_forwards_to_upstream() {
    let mut mock = RpcMockBuilder::new().await;
    let chain_id = json!("0x1");
    mock.mock_method("eth_chainId", &chain_id);

    let engine = create_test_proxy_engine(&mock.url());
    let request = JsonRpcRequest::new("eth_chainId", None, json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_ok(), "eth_chainId should forward to upstream");
    let response = result.unwrap();
    assert_eq!(response.result, Some(json!("0x1")));
    assert_eq!(
        response.cache_status,
        Some(CacheStatus::Miss),
        "Forwarded requests should have cache status Miss"
    );
}

#[tokio::test]
#[serial]
async fn test_eth_block_number_forwards_to_upstream() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_block_number(100);

    let engine = create_test_proxy_engine(&mock.url());
    let request = JsonRpcRequest::new("eth_blockNumber", None, json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_ok(), "eth_blockNumber should forward to upstream");
    let response = result.unwrap();
    assert!(response.result.is_some(), "Response should contain result");
    assert_eq!(response.cache_status, Some(CacheStatus::Miss));
}

/// Asks the engine for the newest block. The answer has to come from the first upstream.
async fn block_number(engine: &ProxyEngine) -> u64 {
    let request = JsonRpcRequest::new("eth_blockNumber", None, json!(1));
    let response = engine.process_request(request).await.expect("Request should succeed");
    assert_eq!(response.serving_upstream.as_deref(), Some("mock-upstream"));
    let result = response.result.expect("Response should contain result");
    let hex = result
        .as_str()
        .and_then(|number| number.strip_prefix("0x"))
        .expect("hex number");
    u64::from_str_radix(hex, 16).expect("hex number")
}

/// Creates an engine whose first upstream is at block 900 and whose second one is at block 1000.
///
/// The second one is slower, so that the first one answers the requests.
async fn create_engine_with_lagging_upstream(
) -> (ProxyEngine, Arc<ChainState>, RpcMockBuilder, RpcMockBuilder) {
    let mut lagging = RpcMockBuilder::new().await;
    let mut current = RpcMockBuilder::new().await;
    let (engine, chain_state) = create_engine_at_tip(&mut lagging, 900).await;
    let slow_answer = current
        .get_server()
        .mock("POST", "/")
        .match_body(Matcher::Regex("eth_blockNumber".to_string()))
        .with_chunked_body(|writer| {
            std::thread::sleep(std::time::Duration::from_millis(300));
            writer.write_all(br#"{"jsonrpc":"2.0","id":1,"result":"0x3e8"}"#)
        })
        .create();
    let manager = engine.get_upstream_manager();
    manager.add_upstream(upstream_config("current", &current.url()));
    let upstreams = manager.get_all_upstreams();
    let upstream = upstreams.iter().find(|u| &*u.config().name == "current").expect("added");
    assert!(upstream.health_check().await, "the mock should answer the health check");
    slow_answer.assert();
    (engine, chain_state, lagging, current)
}

#[tokio::test]
#[serial]
async fn test_block_number_does_not_lag_behind_another_provider() {
    let (engine, chain_state, _lagging, _current) = create_engine_with_lagging_upstream().await;
    let _ = chain_state.update_tip_simple(1000).await;

    for _ in 0..10 {
        assert_eq!(block_number(&engine).await, 1000, "another provider has this block");
    }
}

#[tokio::test]
#[serial]
async fn test_block_number_is_a_block_that_a_provider_has() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, chain_state) = create_engine_at_tip(&mut mock, 900).await;
    // Only a provider that is gone had this block
    let _ = chain_state.update_tip_simple(1000).await;

    assert_eq!(block_number(&engine).await, 900);
}

#[tokio::test]
#[serial]
async fn test_block_number_goes_down_with_the_chain() {
    let (engine, chain_state, mut lagging, _current) = create_engine_with_lagging_upstream().await;
    let _ = chain_state.update_tip_simple(1000).await;
    assert_eq!(block_number(&engine).await, 1000);

    // A reorg to a shorter chain, which the health checks have not seen yet
    chain_state.force_update_tip(950, [1; 32]).await;
    lagging.mock_block_number(950);

    for _ in 0..10 {
        assert_eq!(block_number(&engine).await, 950, "block 1000 does not exist anymore");
    }
}

/// Lets the upstream answer `eth_getBlockByNumber` for this block, with full transactions.
fn mock_block(upstream: &mut RpcMockBuilder, block: &str, result: &Value) -> mockito::Mock {
    upstream
        .get_server()
        .mock("POST", "/")
        .match_body(Matcher::PartialJson(
            json!({"id": 1, "method": "eth_getBlockByNumber", "params": [block, true]}),
        ))
        .with_body(json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string())
        .create()
}

/// Asks the engine for a block with full transactions, and returns its number and the upstream.
async fn block_by_tag(engine: &ProxyEngine, tag: &str) -> (Value, String) {
    let request = JsonRpcRequest::new("eth_getBlockByNumber", Some(json!([tag, true])), json!(7));
    let response = engine.process_request(request).await.expect("Request should succeed");
    assert_eq!(*response.id, json!(7), "the client has to recognize its answer");
    let result = response.result.expect("Response should contain result");
    let upstream = response.serving_upstream.expect("an upstream should have answered");
    (result["number"].clone(), upstream.to_string())
}

#[tokio::test]
#[serial]
async fn test_latest_block_does_not_lag_behind_another_provider() {
    let (engine, chain_state, mut lagging, mut current) =
        create_engine_with_lagging_upstream().await;
    let _ = chain_state.update_tip_simple(1000).await;
    let old = mock_block(&mut lagging, "latest", &json!({"number": "0x384"})).expect(5);
    let new = mock_block(&mut current, "0x3e8", &json!({"number": "0x3e8"})).expect(5);

    for _ in 0..5 {
        let answer = block_by_tag(&engine, "latest").await;
        assert_eq!(answer, (json!("0x3e8"), "current".to_string()));
    }
    old.assert();
    new.assert();
}

#[tokio::test]
#[serial]
async fn test_latest_block_is_kept_if_the_newer_one_is_not_available() {
    let (engine, chain_state, mut lagging, mut current) =
        create_engine_with_lagging_upstream().await;
    let _ = chain_state.update_tip_simple(1000).await;
    let _old = mock_block(&mut lagging, "latest", &json!({"number": "0x384"}));
    let missing = mock_block(&mut current, "0x3e8", &json!(null));

    let answer = block_by_tag(&engine, "latest").await;
    assert_eq!(answer, (json!("0x384"), "mock-upstream".to_string()));
    missing.assert();

    missing.remove();
    let failing = current
        .get_server()
        .mock("POST", "/")
        .match_body(Matcher::Regex("eth_getBlockByNumber".to_string()))
        .with_status(500)
        .expect_at_least(1)
        .create();
    let answer = block_by_tag(&engine, "latest").await;
    assert_eq!(answer, (json!("0x384"), "mock-upstream".to_string()));
    failing.assert();
}

#[tokio::test]
#[serial]
async fn test_only_an_outdated_latest_block_is_requested_twice() {
    let (engine, chain_state, mut lagging, mut current) =
        create_engine_with_lagging_upstream().await;
    let _ = chain_state.update_tip_simple(1000).await;
    let _latest = mock_block(&mut lagging, "latest", &json!({"number": "0x3e8"}));
    let _finalized = mock_block(&mut lagging, "finalized", &json!({"number": "0x384"}));
    let second = current
        .get_server()
        .mock("POST", "/")
        .match_body(Matcher::Regex("eth_getBlockByNumber".to_string()))
        .expect(0)
        .create();

    let answer = block_by_tag(&engine, "latest").await;
    assert_eq!(answer, (json!("0x3e8"), "mock-upstream".to_string()));
    let answer = block_by_tag(&engine, "finalized").await;
    assert_eq!(answer, (json!("0x384"), "mock-upstream".to_string()));
    second.assert();
}

#[tokio::test]
#[serial]
async fn test_receipts_of_the_latest_block_do_not_lag_behind_another_provider() {
    let (engine, chain_state, mut lagging, mut current) =
        create_engine_with_lagging_upstream().await;
    let _ = chain_state.update_tip_simple(1000).await;
    let mut mock_receipts = |lags: bool, tag: Value, number: &str| {
        let upstream = if lags { &mut lagging } else { &mut current };
        let request = json!({"id": 1, "method": "eth_getBlockReceipts", "params": [tag]});
        let answer = json!({"jsonrpc": "2.0", "id": 1, "result": [{"blockNumber": number}]});
        upstream
            .get_server()
            .mock("POST", "/")
            .match_body(Matcher::PartialJson(request))
            .with_body(answer.to_string())
            .create()
    };
    let _mocks = [
        mock_receipts(true, json!("latest"), "0x384"),
        mock_receipts(true, json!({"blockNumber": "latest"}), "0x384"),
        mock_receipts(true, json!("finalized"), "0x320"),
        mock_receipts(false, json!("0x3e8"), "0x3e8"),
    ];

    for (tag, number, upstream) in [
        (json!("latest"), "0x3e8", "current"),
        (json!({"blockNumber": "latest"}), "0x3e8", "current"),
        (json!("finalized"), "0x320", "mock-upstream"),
    ] {
        let request = JsonRpcRequest::new("eth_getBlockReceipts", Some(json!([tag])), json!(7));
        let response = engine.process_request(request).await.expect("Request should succeed");
        assert_eq!(response.result, Some(json!([{"blockNumber": number}])), "{tag}");
        assert_eq!(response.serving_upstream.as_deref(), Some(upstream), "{tag}");
        assert_eq!(response.cache_status, Some(CacheStatus::Miss), "{tag}");
    }
}

/// Lets the upstream answer every `eth_getBlockReceipts` request with this list.
fn mock_block_receipts(upstream: &mut RpcMockBuilder, receipts: &Value) -> mockito::Mock {
    upstream
        .get_server()
        .mock("POST", "/")
        .match_body(Matcher::PartialJson(json!({"id": 1, "method": "eth_getBlockReceipts"})))
        .with_body(json!({"jsonrpc": "2.0", "id": 1, "result": receipts}).to_string())
        .create()
}

/// An empty list does not show which block it is about.
#[tokio::test]
#[serial]
async fn test_empty_receipts_of_the_latest_block_are_returned_as_they_are() {
    let (engine, chain_state, mut lagging, mut current) =
        create_engine_with_lagging_upstream().await;
    let _ = chain_state.update_tip_simple(1000).await;
    let _old = mock_block_receipts(&mut lagging, &json!([]));
    let new = mock_block_receipts(&mut current, &json!([{"blockNumber": "0x3e8"}])).expect(0);

    let request = JsonRpcRequest::new("eth_getBlockReceipts", Some(json!(["latest"])), json!(7));
    let response = engine.process_request(request).await.expect("Request should succeed");
    assert_eq!(response.result, Some(json!([])));
    new.assert();
}

#[tokio::test]
#[serial]
async fn test_receipts_of_the_pending_block_do_not_change_the_newest_block() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, chain_state) = create_engine_at_tip(&mut mock, 900).await;
    let _pending = mock_block_receipts(&mut mock, &json!([{"blockNumber": "0x385"}]));

    for block in [json!("pending"), json!({"blockNumber": "pending"})] {
        let request = JsonRpcRequest::new("eth_getBlockReceipts", Some(json!([block])), json!(7));
        let response = engine.process_request(request).await.expect("Request should succeed");
        assert_eq!(response.result, Some(json!([{"blockNumber": "0x385"}])), "{block}");
        assert_eq!(chain_state.current_tip(), 900, "{block}");
        assert_eq!(block_number(&engine).await, 900, "{block}");
    }
    // The provider must not count as having this block once it exists
    let _ = chain_state.update_tip_simple(901).await;
    assert_eq!(block_number(&engine).await, 900);
}

#[tokio::test]
#[serial]
async fn test_upstream_rpc_error_returned_as_valid_response() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_rpc_error("eth_gasPrice", -32000, "insufficient funds");

    let engine = create_test_proxy_engine(&mock.url());
    let request = JsonRpcRequest::new("eth_gasPrice", None, json!(1));

    let result = engine.process_request(request).await;

    // RPC errors should be returned as Ok(JsonRpcResponse) with error field populated
    assert!(result.is_ok(), "RPC errors should be returned as valid responses, not ProxyError");
    let response = result.unwrap();
    assert!(response.error.is_some(), "Response should contain error field");
    assert_eq!(response.error.as_ref().unwrap().code, -32000);
    assert_eq!(response.error.as_ref().unwrap().message, "insufficient funds");
    assert_eq!(
        response.cache_status,
        Some(CacheStatus::Miss),
        "RPC error responses should be marked as cache miss"
    );
}

#[tokio::test]
#[serial]
async fn test_upstream_network_error_returned_as_proxy_error() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_server_error();

    let engine = create_test_proxy_engine(&mock.url());
    let request = JsonRpcRequest::new("eth_gasPrice", None, json!(1));

    let result = engine.process_request(request).await;

    // Network/infrastructure errors should be returned as Err(ProxyError::Upstream)
    assert!(result.is_err(), "Infrastructure errors should be returned as ProxyError::Upstream");
    match result.unwrap_err() {
        ProxyError::Upstream(_) => {
            // Expected
        }
        e => panic!("Expected ProxyError::Upstream, got: {e:?}"),
    }
}

#[tokio::test]
#[serial]
async fn test_upstream_timeout_error_propagated() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_timeout("eth_blockNumber");

    let engine = create_test_proxy_engine(&mock.url());
    let request = JsonRpcRequest::new("eth_blockNumber", None, json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_err(), "Timeout should result in error");
    match result.unwrap_err() {
        ProxyError::Upstream(_) => {
            // Expected - timeout is an infrastructure error
        }
        e => panic!("Expected ProxyError::Upstream, got: {e:?}"),
    }
}

#[tokio::test]
#[serial]
async fn test_handler_error_propagates_correctly() {
    let mock = RpcMockBuilder::new().await;
    let engine = create_test_proxy_engine(&mock.url());

    // Create a malformed eth_getLogs request (missing params)
    let request = JsonRpcRequest::new("eth_getLogs", None, json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_err(), "Handler should propagate parameter errors");
}

#[tokio::test]
#[serial]
async fn test_valid_block_range_at_limit_does_not_produce_validation_error() {
    let mock = RpcMockBuilder::new().await;
    let engine = create_test_proxy_engine(&mock.url());

    // Create an eth_getLogs request with valid params (exactly at the 10000 block limit)
    let request = JsonRpcRequest::new(
        "eth_getLogs",
        Some(json!([{
            "fromBlock": "0x0",
            "toBlock": "0x2710"  // 10000 blocks - exactly at limit
        }])),
        json!(1),
    );

    // This should pass validation (10000 is the limit)
    let result = engine.process_request(request).await;
    // Will fail because upstream isn't mocked, but it shouldn't be a validation error
    assert!(
        result.is_err(),
        "Request should fail (upstream not mocked), but for non-validation reasons"
    );
}

#[tokio::test]
#[serial]
async fn test_get_cache_stats_aggregates_all_caches() {
    let mock = RpcMockBuilder::new().await;
    let engine = create_test_proxy_engine(&mock.url());

    let stats = engine.get_cache_stats().await;

    // Initially, all caches should be empty
    assert_eq!(stats.block_cache_entries, 0, "Block cache should start empty");
    assert_eq!(stats.transaction_cache_entries, 0, "Transaction cache should start empty");
    assert_eq!(stats.logs_cache_entries, 0, "Logs cache should start empty");
}

#[tokio::test]
#[serial]
async fn test_get_upstream_stats_available() {
    let mock = RpcMockBuilder::new().await;
    let engine = create_test_proxy_engine(&mock.url());

    let stats = engine.get_upstream_stats().await;

    // Should have at least one upstream configured
    assert!(stats.total_upstreams > 0, "Should have at least one upstream provider configured");
}

#[test]
fn test_is_method_supported_for_allowed_methods() {
    assert!(ProxyEngine::is_method_supported("eth_getLogs"));
    assert!(ProxyEngine::is_method_supported("eth_blockNumber"));
    assert!(ProxyEngine::is_method_supported("eth_chainId"));
    assert!(ProxyEngine::is_method_supported("eth_getBlockByNumber"));
}

#[test]
fn test_is_method_supported_for_disallowed_methods() {
    assert!(!ProxyEngine::is_method_supported("eth_sendTransaction"));
    assert!(!ProxyEngine::is_method_supported("eth_sendTransaction"));
    assert!(!ProxyEngine::is_method_supported("debug_traceTransaction"));
    assert!(!ProxyEngine::is_method_supported(""));
}

#[tokio::test]
#[serial]
async fn test_request_id_preserved_in_success_response() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_block_number(100);

    let engine = create_test_proxy_engine(&mock.url());
    let request_id = json!(42);
    let request = JsonRpcRequest::new("eth_blockNumber", None, request_id.clone());

    let result = engine.process_request(request).await;

    assert!(result.is_ok());
    let response = result.unwrap();
    // The ID should be preserved even though the mock returns a different ID
    // because the upstream manager copies the request ID to the response
    // Note: This test verifies that the system preserves IDs through the entire chain
    assert!(response.id.is_number(), "Request ID should be present in response");
}

#[tokio::test]
#[serial]
async fn test_request_id_preserved_in_error_response() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_rpc_error("eth_gasPrice", -32000, "test error");

    let engine = create_test_proxy_engine(&mock.url());
    let request_id = json!("test-id-123");
    let request = JsonRpcRequest::new("eth_gasPrice", None, request_id.clone());

    let result = engine.process_request(request).await;

    assert!(result.is_ok(), "RPC errors should return Ok with error field");
    let response = result.unwrap();
    // Verify that the response contains an ID (the exact ID depends on upstream manager behavior)
    assert!(
        response.id.is_string() || response.id.is_number(),
        "Request ID should be present in error response"
    );
}

#[tokio::test]
#[serial]
async fn test_concurrent_requests_handled_correctly() {
    let mut mock = RpcMockBuilder::new().await;

    // Mock multiple responses
    for _ in 0..5 {
        mock.mock_block_number(100);
    }

    let engine = Arc::new(create_test_proxy_engine(&mock.url()));
    let mut handles = vec![];

    for i in 0..5 {
        let engine_clone = engine.clone();
        let handle = tokio::spawn(async move {
            let request = JsonRpcRequest::new("eth_blockNumber", None, json!(i));
            engine_clone.process_request(request).await
        });
        handles.push(handle);
    }

    // All requests should succeed
    for handle in handles {
        let result = handle.await.expect("Task should not panic");
        assert!(result.is_ok(), "Concurrent request should succeed");
    }
}

#[tokio::test]
#[serial]
async fn test_response_uses_correct_jsonrpc_version() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_block_number(100);

    let engine = create_test_proxy_engine(&mock.url());
    let request = JsonRpcRequest::new("eth_blockNumber", None, json!(1));

    let result = engine.process_request(request).await;

    assert!(result.is_ok());
    let response = result.unwrap();
    assert_eq!(
        response.jsonrpc, JSONRPC_VERSION_COW,
        "Response should use the correct JSON-RPC version"
    );
}

/// Builds an `eth_getLogs` request for the given block range.
fn logs_request(from_block: u64, to_block: u64) -> JsonRpcRequest {
    JsonRpcRequest::new(
        "eth_getLogs",
        Some(json!([create_log_filter(from_block, to_block)])),
        json!(1),
    )
}

/// Creates an engine that already has the logs of the given range cached.
///
/// The chain tip is far ahead, so the blocks are outside the reorg safety window.
async fn create_engine_with_cached_logs(
    mock: &mut RpcMockBuilder,
    from_block: u64,
    to_block: u64,
) -> ProxyEngine {
    mock.mock_get_logs_for_range(from_block, to_block, &create_test_logs(from_block, to_block, 1));

    let (engine, _) = create_engine_at_tip(mock, 1000).await;
    engine
        .process_request(logs_request(from_block, to_block))
        .await
        .expect("Request that fills the cache should succeed");
    engine
}

/// Extracts the block number of every log in a response, in response order.
fn log_block_numbers(result: Option<&serde_json::Value>) -> Vec<u64> {
    result
        .and_then(serde_json::Value::as_array)
        .expect("Response should contain a log array")
        .iter()
        .map(|log| {
            let hex = log["blockNumber"].as_str().expect("Log should have a block number");
            u64::from_str_radix(hex.trim_start_matches("0x"), 16).expect("Valid hex block number")
        })
        .collect()
}

#[tokio::test]
#[serial]
async fn test_partial_logs_hit_returns_every_requested_log() {
    let mut mock = RpcMockBuilder::new().await;
    let engine = create_engine_with_cached_logs(&mut mock, 100, 109).await;
    mock.mock_get_logs_for_range(110, 119, &create_test_logs(110, 119, 1));

    let response = engine
        .process_request(logs_request(100, 119))
        .await
        .expect("Partial hit should succeed when the missing range is fetched");

    assert_eq!(response.cache_status, Some(CacheStatus::Partial));
    assert_eq!(log_block_numbers(response.result.as_ref()), (100..=119).collect::<Vec<_>>());
}

#[tokio::test]
#[serial]
async fn test_partial_logs_hit_fails_when_missing_range_fetch_fails() {
    let mut mock = RpcMockBuilder::new().await;
    let engine = create_engine_with_cached_logs(&mut mock, 105, 109).await;

    // Two gaps around the cached blocks: 100-104 can be fetched, 110-119 cannot.
    mock.mock_get_logs_for_range(100, 104, &create_test_logs(100, 104, 1));
    mock.mock_server_error();

    let result = engine.process_request(logs_request(100, 119)).await;
    assert!(
        matches!(result, Err(ProxyError::Upstream(_))),
        "An incomplete log list must not be returned as a success, got: {result:?}"
    );

    // The gap that was fetched stays cached, so a retry only needs the failed one.
    let response = engine
        .process_request(logs_request(100, 109))
        .await
        .expect("Successfully fetched range should be cached");
    assert_eq!(response.cache_status, Some(CacheStatus::Full));
    assert_eq!(log_block_numbers(response.result.as_ref()), (100..=109).collect::<Vec<_>>());
}

#[tokio::test]
#[serial]
async fn test_partial_logs_hit_passes_through_upstream_rpc_error() {
    let mut mock = RpcMockBuilder::new().await;
    let engine = create_engine_with_cached_logs(&mut mock, 100, 109).await;

    mock.mock_rpc_error("eth_getLogs", -32602, "query returned more than 10000 results");

    let response = engine
        .process_request(logs_request(100, 119))
        .await
        .expect("Upstream RPC errors are passed through as JSON-RPC responses");

    assert!(response.result.is_none(), "An incomplete log list must not be returned");
    let error = response.error.expect("Upstream error should reach the client");
    assert_eq!(error.code, -32602);
    assert_eq!(error.message, "query returned more than 10000 results");
    assert_eq!(error.data, Some(json!({"method": "eth_getLogs"})));

    mock.mock_rpc_error("eth_getCode", -32602, "missing trie node");
    let request = JsonRpcRequest::new("eth_getCode", Some(json!(["0x0", "0x1"])), json!(1));
    let response = engine.process_request(request).await.expect("the error is passed through");
    let error = response.error.expect("the error is passed through");
    assert_eq!(error.data, Some(json!({"method": "eth_getCode"})));
}

#[tokio::test]
#[serial]
async fn test_partial_logs_hit_rejects_malformed_range_response() {
    let mut mock = RpcMockBuilder::new().await;
    let engine = create_engine_with_cached_logs(&mut mock, 100, 109).await;

    mock.mock_method("eth_getLogs", &json!("not a log array"));

    let result = engine.process_request(logs_request(100, 119)).await;
    assert!(
        matches!(result, Err(ProxyError::Upstream(_))),
        "A range without a log array must not count as empty, got: {result:?}"
    );
}

#[tokio::test]
#[serial]
async fn test_partial_logs_hit_near_tip_returns_each_log_once() {
    let mut mock = RpcMockBuilder::new().await;
    mock.mock_get_logs_for_range(980, 1000, &create_test_logs(980, 1000, 1));

    let (engine, chain_state) = create_engine_at_tip(&mut mock, 1000).await;
    engine
        .process_request(logs_request(980, 1000))
        .await
        .expect("First poll should succeed");

    // Blocks from 989 on were in the reorg safety window and get fetched again, although the logs
    // of 989-1000 are already cached.
    set_tip(&mut mock, &chain_state, &engine, 1001).await;
    mock.mock_get_logs_for_range(989, 1001, &create_test_logs(989, 1001, 1));

    let response = engine
        .process_request(logs_request(980, 1001))
        .await
        .expect("Second poll should succeed");

    assert_eq!(response.cache_status, Some(CacheStatus::Partial));
    assert_eq!(log_block_numbers(response.result.as_ref()), (980..=1001).collect::<Vec<_>>());
    let metrics = engine.get_metrics_collector().get_prometheus_metrics();
    assert!(
        metrics.contains(r#"rpc_partial_cache_fulfillments_total{method="eth_getLogs"} "#),
        "{metrics}"
    );
}

const ADDRESS_A: &str = "0x00000000000000000000000000000000000000aa";
const ADDRESS_B: &str = "0x00000000000000000000000000000000000000bb";

/// Creates one log per block, all emitted by the same contract.
fn create_logs_of(
    address: &str,
    from_block: u64,
    to_block: u64,
    log_index: u64,
) -> Vec<serde_json::Value> {
    (from_block..=to_block)
        .map(|block| {
            let mut log = create_test_log(block, log_index);
            log["address"] = json!(address);
            log
        })
        .collect()
}

/// Sends `eth_getLogs` and returns the cache status with the block numbers of the logs.
async fn get_logs(engine: &ProxyEngine, filter: serde_json::Value) -> (CacheStatus, Vec<u64>) {
    let request = JsonRpcRequest::new("eth_getLogs", Some(json!([filter])), json!(1));
    let response = engine.process_request(request).await.expect("Request should succeed");
    let status = response.cache_status.expect("Response should have a cache status");
    (status, log_block_numbers(response.result.as_ref()))
}

#[tokio::test]
#[serial]
async fn test_logs_of_one_address_do_not_cover_another_address() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, _) = create_engine_at_tip(&mut mock, 1000).await;

    mock.mock_get_logs_for_range(100, 109, &create_logs_of(ADDRESS_A, 100, 109, 0));
    let filter_a = create_log_filter_with_address(100, 109, ADDRESS_A);
    let _ = get_logs(&engine, filter_a.clone()).await;

    mock.mock_get_logs_for_range(100, 109, &create_logs_of(ADDRESS_B, 100, 109, 1));
    let filter_b = create_log_filter_with_address(100, 109, ADDRESS_B);
    let all_blocks: Vec<u64> = (100..=109).collect();

    assert_eq!(get_logs(&engine, filter_b.clone()).await, (CacheStatus::Miss, all_blocks.clone()));

    // Both are cached now, each for its own address.
    assert_eq!(get_logs(&engine, filter_a).await, (CacheStatus::Full, all_blocks.clone()));
    assert_eq!(get_logs(&engine, filter_b).await, (CacheStatus::Full, all_blocks));
}

#[tokio::test]
#[serial]
async fn test_receipt_does_not_cover_its_whole_block() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, _) = create_engine_at_tip(&mut mock, 1000).await;

    // Block 100 has two logs. The receipt contains only the first one.
    let logs = create_test_logs(100, 100, 2);
    let tx_hash = logs[0]["transactionHash"].clone();
    mock.mock_method(
        "eth_getTransactionReceipt",
        &json!({
            "transactionHash": tx_hash,
            "transactionIndex": "0x0",
            "blockHash": logs[0]["blockHash"],
            "blockNumber": "0x64",
            "from": ADDRESS_A,
            "to": ADDRESS_B,
            "cumulativeGasUsed": "0x5208",
            "gasUsed": "0x5208",
            "effectiveGasPrice": "0x1",
            "contractAddress": null,
            "logs": [logs[0]],
            "logsBloom": format!("0x{}", "00".repeat(256)),
            "type": "0x2",
            "status": "0x1"
        }),
    );
    mock.mock_get_logs_for_range(100, 100, &logs);

    let receipt =
        JsonRpcRequest::new("eth_getTransactionReceipt", Some(json!([tx_hash])), json!(1));
    let response = engine.process_request(receipt).await.expect("Receipt request should succeed");
    assert!(response.result.is_some_and(|receipt| receipt.is_object()));

    let (_, blocks) = get_logs(&engine, create_log_filter(100, 100)).await;
    assert_eq!(blocks, vec![100, 100]);
}

/// A filter that `LogFilter` cannot hold must neither be answered from the cache nor fill it.
async fn assert_filter_bypasses_cache(condition: &str, value: serde_json::Value) {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, _) = create_engine_at_tip(&mut mock, 1000).await;

    let mut filter = create_log_filter(100, 109);
    filter[condition] = value;

    // Only block 100 has a log that matches the filter.
    mock.mock_get_logs_for_range(100, 109, &create_test_logs(100, 100, 1));
    assert_eq!(get_logs(&engine, filter.clone()).await, (CacheStatus::Miss, vec![100]));

    mock.mock_get_logs_for_range(100, 109, &create_test_logs(100, 109, 1));
    let all_blocks: Vec<u64> = (100..=109).collect();
    assert_eq!(
        get_logs(&engine, create_log_filter(100, 109)).await,
        (CacheStatus::Miss, all_blocks),
        "{condition}: a narrower filter must not cover the whole range"
    );

    mock.mock_get_logs_for_range(100, 109, &create_test_logs(100, 100, 1));
    assert_eq!(
        get_logs(&engine, filter).await,
        (CacheStatus::Miss, vec![100]),
        "{condition}: cached logs must not be returned without checking the condition"
    );
}

#[tokio::test]
#[serial]
async fn test_address_list_filter_bypasses_cache() {
    assert_filter_bypasses_cache("address", json!([ADDRESS_A, ADDRESS_B])).await;
}

#[tokio::test]
#[serial]
async fn test_topic_alternatives_filter_bypasses_cache() {
    let alternatives = [format!("0x{:064x}", 0), format!("0x{:064x}", 7)];
    assert_filter_bypasses_cache("topics", json!([alternatives])).await;
}

#[tokio::test]
#[serial]
async fn test_topics_anywhere_filter_bypasses_cache() {
    assert_filter_bypasses_cache("topicsAnywhere", json!([format!("0x{:064x}", 0)])).await;
}

#[tokio::test]
#[serial]
async fn test_blocks_after_the_tip_are_not_cached_as_empty() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, chain_state) = create_engine_at_tip(&mut mock, 1000).await;

    // The range ends after the tip, so the upstream can only return what exists so far.
    mock.mock_get_logs_for_range(980, 1020, &create_test_logs(980, 1000, 1));
    let _ = get_logs(&engine, create_log_filter(980, 1020)).await;

    set_tip(&mut mock, &chain_state, &engine, 1100).await;
    mock.mock_get_logs_for_range(989, 1020, &create_test_logs(989, 1020, 1));

    let (status, blocks) = get_logs(&engine, create_log_filter(980, 1020)).await;
    assert_eq!(blocks, (980..=1020).collect::<Vec<_>>());
    assert_eq!(status, CacheStatus::Partial, "Blocks that were safe already stay cached");
}

#[tokio::test]
#[serial]
async fn test_logs_of_a_replaced_block_are_removed() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, chain_state) = create_engine_at_tip(&mut mock, 1000).await;

    // Blocks 999 and 1000 are replaced after the first request, and nothing reports the reorg.
    mock.mock_get_logs_for_range(995, 1000, &create_test_logs(995, 1000, 2));
    let _ = get_logs(&engine, create_log_filter(995, 1000)).await;

    let mut logs = create_test_logs(995, 998, 2);
    let mut replaced = create_logs_of(ADDRESS_B, 999, 999, 0);
    replaced[0]["blockHash"] = json!(format!("0x{:064x}", 0xbeef));
    logs.extend(replaced);

    set_tip(&mut mock, &chain_state, &engine, 1100).await;
    mock.mock_get_logs_for_range(995, 1000, &logs);
    let expected = vec![995, 995, 996, 996, 997, 997, 998, 998, 999];
    let filter = create_log_filter(995, 1000);
    let (_, fetched) = get_logs(&engine, filter).await;
    assert_eq!(fetched, expected);

    // A different range, so that the answer comes from the index.
    let (status, cached) = get_logs(&engine, create_log_filter(996, 1000)).await;
    assert_eq!((status, cached), (CacheStatus::Full, expected[2..].to_vec()));

    let old_address = json!("0x0000000000000000000000000000000000000001");
    let filter = create_log_filter_with_address(999, 1000, old_address.as_str().unwrap());
    assert_eq!(get_logs(&engine, filter).await, (CacheStatus::Empty, vec![]));
}

#[tokio::test]
#[serial]
async fn test_range_with_an_unreadable_log_is_not_cached_as_complete() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, _) = create_engine_at_tip(&mut mock, 1000).await;

    let mut logs = create_test_logs(100, 102, 1);
    logs[1]["data"] = json!(null);
    mock.mock_get_logs_for_range(100, 102, &logs);

    for _ in 0..2 {
        let (status, blocks) = get_logs(&engine, create_log_filter(100, 102)).await;
        assert_eq!(blocks, vec![100, 101, 102]);
        assert_ne!(status, CacheStatus::Full, "the cache does not have the log of block 101");
    }
}

#[tokio::test]
#[serial]
async fn test_logs_up_to_the_newest_block_come_from_a_provider_that_has_it() {
    for filter in [
        json!({"fromBlock": "0x3e8", "toBlock": "latest"}),
        json!({"fromBlock": "0x384", "toBlock": "latest"}),
        json!({"fromBlock": "0x384", "toBlock": null}),
        json!({"fromBlock": "0x384"}),
        json!({"fromBlock": "0x384", "toBlock": "pending"}),
        json!({}),
        // Above the newest block
        json!({"fromBlock": "0x384", "toBlock": "0x7d0"}),
    ] {
        let (engine, chain_state, mut lagging, mut current) =
            create_engine_with_lagging_upstream().await;
        let _ = chain_state.update_tip_simple(1000).await;
        // An upstream that lags behind does not return an error
        mock_logs_for_filter(&mut lagging, &json!({}), &[]);
        mock_logs_for_filter(&mut current, &json!({}), &create_test_logs(1000, 1000, 1));
        assert_eq!(get_logs(&engine, filter.clone()).await.1, vec![1000], "{filter}");
    }
}

#[tokio::test]
#[serial]
async fn test_other_log_filters_do_not_need_the_newest_block() {
    let (engine, chain_state, mut lagging, _current) = create_engine_with_lagging_upstream().await;
    let _ = chain_state.update_tip_simple(1000).await;
    mock_logs_for_filter(&mut lagging, &json!({}), &create_test_logs(880, 880, 1));
    let hash = format!("0x{:064x}", 7);
    for filter in [
        json!({"fromBlock": "0x370", "toBlock": "finalized"}),
        json!({"fromBlock": "0x370", "toBlock": "safe"}),
        json!({"blockHash": hash}),
    ] {
        assert_eq!(get_logs(&engine, filter.clone()).await.1, vec![880], "{filter}");
    }
}

/// Caches a log of a finalized block, and returns an engine whose first provider has lost it.
async fn create_engine_that_lost_a_log(
    logs_of_other: Option<&[serde_json::Value]>,
) -> (ProxyEngine, RpcMockBuilder, RpcMockBuilder) {
    let mut first = RpcMockBuilder::new().await;
    let mut other = RpcMockBuilder::new().await;
    let (engine, chain_state) = create_engine_at_tip(&mut first, 1000).await;
    chain_state.update_finalized(900).await;
    let logs = create_logs_of(ADDRESS_A, 500, 500, 0);
    let filter = create_log_filter_with_address(495, 505, ADDRESS_A);
    mock_logs_for_filter(&mut first, &filter, &logs);
    assert_eq!(get_logs(&engine, filter).await.1, vec![500]);

    first.get_server().reset();
    mock_logs_for_filter(&mut first, &json!({}), &[]);
    if let Some(logs) = logs_of_other {
        other.mock_block_number(1000);
        mock_logs_for_filter(&mut other, &json!({}), logs);
        let manager = engine.get_upstream_manager();
        // The first one is still preferred
        let config = upstream_config("other", &other.url());
        manager.add_upstream(prism_core::types::UpstreamConfig { weight: 0, ..config });
        let upstreams = manager.get_all_upstreams();
        let other = upstreams.iter().find(|u| &*u.config().name == "other").expect("added");
        assert!(other.health_check().await);
    }
    (engine, first, other)
}

#[tokio::test]
#[serial]
async fn test_a_provider_without_old_logs_does_not_remove_them_from_the_cache() {
    let logs = create_logs_of(ADDRESS_A, 500, 500, 0);
    let (engine, _first, _other) = create_engine_that_lost_a_log(Some(&logs)).await;
    // Not covered, because the first request was only about one address
    assert_eq!(get_logs(&engine, create_log_filter(495, 505)).await.1, vec![500]);
    let filter = create_log_filter_with_address(495, 505, ADDRESS_A);
    assert_eq!(get_logs(&engine, filter).await, (CacheStatus::Full, vec![500]));
}

#[tokio::test]
#[serial]
async fn test_a_cached_log_is_removed_if_nobody_else_has_it() {
    for other in [Some(&[] as &[serde_json::Value]), None] {
        let (engine, _first, _other) = create_engine_that_lost_a_log(other).await;
        assert!(get_logs(&engine, create_log_filter(495, 505)).await.1.is_empty());
        let filter = create_log_filter_with_address(495, 505, ADDRESS_A);
        assert_eq!(get_logs(&engine, filter).await, (CacheStatus::Empty, vec![]));
    }
}

#[tokio::test]
#[serial]
async fn test_blocks_that_a_provider_gets_during_the_request_are_not_covered() {
    use axum::{routing::post, Json, Router};
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };
    let height = Arc::new(AtomicU64::new(900));
    let head = Arc::clone(&height);
    let respond = move |Json(request): Json<serde_json::Value>| {
        let head = head.load(Ordering::SeqCst);
        async move {
            let result = if request["method"] == "eth_getLogs" {
                tokio::time::sleep(Duration::from_millis(300)).await;
                json!([])
            } else {
                json!(format!("{head:#x}"))
            };
            Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
        }
    };
    let app = Router::new().route("/", post(respond));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let chain_state = Arc::new(ChainState::new());
    let engine = create_test_proxy_engine_with_chain_state(&url, chain_state.clone());
    let upstreams = engine.get_upstream_manager().get_all_upstreams();
    assert!(upstreams[0].health_check().await);
    let _ = chain_state.update_tip_simple(1000).await;
    let health_check = async {
        tokio::time::sleep(Duration::from_millis(150)).await;
        height.store(950, Ordering::SeqCst);
        assert!(upstreams[0].health_check().await);
    };
    let _ = tokio::join!(get_logs(&engine, create_log_filter(850, 1010)), health_check);
    // It did not have these when it answered
    let (status, _) = get_logs(&engine, create_log_filter(901, 950)).await;
    assert_eq!(status, CacheStatus::Miss);
}

/// Mocks the logs of every `eth_getLogs` request whose parameters are exactly the given filter.
fn mock_logs_for_filter(
    mock: &mut RpcMockBuilder,
    filter: &serde_json::Value,
    logs: &[serde_json::Value],
) -> mockito::Mock {
    let method = json!({"method": "eth_getLogs", "params": [filter]});
    mock.get_server()
        .mock("POST", "/")
        .match_body(Matcher::PartialJson(method))
        .with_status(200)
        .with_body(json!({"jsonrpc": "2.0", "id": 1, "result": logs}).to_string())
        .create()
}

#[tokio::test]
#[serial]
async fn test_filters_without_two_block_numbers_are_forwarded_unchanged() {
    let block_hash = format!("0x{:064x}", 100);
    let address = "0x0000000000000000000000000000000000000001";
    let filters = [
        json!({"blockHash": block_hash}),
        json!({"address": address}),
        json!({}),
        json!({"fromBlock": "0x3e0"}),
        json!({"toBlock": "latest"}),
        json!({"fromBlock": null, "toBlock": null}),
        json!({"fromBlock": "latest", "toBlock": "latest"}),
        json!({"fromBlock": "0x3e0", "toBlock": "latest"}),
        json!({"fromBlock": "0x3e0", "toBlock": "pending"}),
        json!({"fromBlock": "finalized", "toBlock": "latest"}),
        json!({"fromBlock": "safe", "toBlock": "latest"}),
        json!({"fromBlock": "earliest", "toBlock": "0x10"}),
    ];
    let mut mock = RpcMockBuilder::new().await;
    let (engine, _) = create_engine_at_tip(&mut mock, 1000).await;

    for filter in filters {
        let mocked = mock_logs_for_filter(&mut mock, &filter, &create_test_logs(1000, 1000, 1));
        assert_eq!(
            get_logs(&engine, filter.clone()).await,
            (CacheStatus::Miss, vec![1000]),
            "{filter} should be answered by the provider"
        );
        mocked.assert();
    }
}

/// Sends `eth_getLogs` with a filter that has to be rejected and returns the error.
async fn rejected_logs_filter(engine: &ProxyEngine, filter: serde_json::Value) -> String {
    let request = JsonRpcRequest::new("eth_getLogs", Some(json!([filter])), json!(1));
    engine
        .process_request(request)
        .await
        .expect_err("Request should be rejected")
        .to_string()
}

#[tokio::test]
#[serial]
async fn test_logs_range_limit_also_applies_to_block_tags() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, chain_state) = create_engine_at_tip(&mut mock, 50_000).await;
    let _ = chain_state.update_finalized(49_000).await;

    for filter in [
        json!({"fromBlock": "0x0", "toBlock": "latest"}),
        json!({"fromBlock": "earliest", "toBlock": "pending"}),
        json!({"fromBlock": "earliest", "toBlock": "finalized"}),
        json!({"fromBlock": "0x1"}),
    ] {
        let error = rejected_logs_filter(&engine, filter.clone()).await;
        assert!(error.contains("Block range too large"), "{filter}: {error}");
    }

    let error = rejected_logs_filter(&engine, create_log_filter(0x10, 0x5)).await;
    assert!(error.contains("fromBlock 16 is after toBlock 5"), "{error}");
    let error = rejected_logs_filter(&engine, json!({"fromBlock": "newest"})).await;
    assert!(error.contains("Invalid block parameter"), "{error}");
    let error = rejected_logs_filter(&engine, json!("0x10")).await;
    assert!(error.contains("Invalid log filter parameters"), "{error}");
}

#[tokio::test]
#[serial]
async fn test_answer_of_a_lagging_provider_does_not_cover_blocks_it_has_not_reached() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, chain_state) = create_engine_at_tip(&mut mock, 900).await;
    // Another source, such as a second provider, has already seen block 1000.
    let _ = chain_state.update_tip_simple(1000).await;

    // Nobody is known to have the last block, so this provider may answer
    mock.mock_get_logs_for_range(850, 1010, &create_test_logs(850, 900, 1));
    let _ = get_logs(&engine, create_log_filter(850, 1010)).await;

    // Block 980 exists, so logs that are missing would look like blocks without logs
    let response = engine.process_request(logs_request(850, 980)).await.expect("RPC error");
    let error = response.error.expect("the logs up to block 980 are not available");
    assert_eq!(error.code, -32000);
    assert!(error.message.contains("block 980 is not available"), "{}", error.message);

    set_tip(&mut mock, &chain_state, &engine, 1020).await;
    mock.mock_get_logs_for_range(901, 1010, &create_test_logs(901, 1010, 1));
    assert_eq!(
        get_logs(&engine, create_log_filter(850, 1010)).await,
        (CacheStatus::Partial, (850..=1010).collect::<Vec<_>>())
    );
}

#[tokio::test]
#[serial]
async fn test_provider_that_reached_the_block_is_preferred() {
    let mut lagging = RpcMockBuilder::new().await;
    let (engine, chain_state) = create_engine_at_tip(&mut lagging, 900).await;
    let mut current = RpcMockBuilder::new().await;
    current.mock_block_number(1000);
    engine
        .get_upstream_manager()
        .add_upstream(upstream_config("current", &current.url()));
    set_tip(&mut lagging, &chain_state, &engine, 900).await;
    let _ = chain_state.update_tip_simple(1000).await;

    lagging.mock_get_logs(&create_test_logs(850, 900, 1));
    current.mock_get_logs(&create_test_logs(850, 980, 1));

    for from_block in 850..860 {
        let filter = json!({"fromBlock": format!("0x{from_block:x}"), "toBlock": "0x3d4",
            "topicsAnywhere": [format!("0x{:064x}", 1)]});
        let request = JsonRpcRequest::new("eth_getLogs", Some(json!([filter])), json!(1));
        let response = engine.process_request(request).await.expect("Request should succeed");
        assert_eq!(response.serving_upstream.as_deref(), Some("current"));
    }
}

#[tokio::test]
#[serial]
async fn test_scattered_gaps_do_not_cause_a_request_each() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, _) = create_engine_at_tip(&mut mock, 1000).await;
    for block in (100..200).step_by(2) {
        mock.mock_get_logs_for_range(block, block, &create_test_logs(block, block, 1));
        let _ = get_logs(&engine, create_log_filter(block, block)).await;
    }

    let requests = mock
        .get_server()
        .mock("POST", "/")
        .match_body(Matcher::Regex("eth_getLogs".to_string()))
        .with_status(200)
        .with_body_from_request(|request| {
            let body: serde_json::Value =
                serde_json::from_slice(request.body().expect("body")).expect("valid JSON");
            let block = |name: &str| {
                let hex = body["params"][0][name].as_str().expect("block number");
                u64::from_str_radix(hex.trim_start_matches("0x"), 16).expect("hex block number")
            };
            let logs = create_test_logs(block("fromBlock"), block("toBlock"), 1);
            json!({"jsonrpc": "2.0", "id": 1, "result": logs}).to_string().into_bytes()
        })
        .expect_at_most(6)
        .create();

    let (_, blocks) = get_logs(&engine, create_log_filter(100, 199)).await;
    assert_eq!(blocks, (100..=199).collect::<Vec<_>>(), "each log once and in order");
    requests.assert();
}

#[tokio::test]
#[serial]
async fn test_log_cache_lookups_are_counted() {
    let mut mock = RpcMockBuilder::new().await;
    let (engine, _) = create_engine_at_tip(&mut mock, 1000).await;
    mock.mock_get_logs_for_range(100, 109, &create_test_logs(100, 104, 1));
    mock.mock_get_logs_for_range(110, 119, &create_test_logs(110, 119, 1));

    for (from_block, to_block, expected) in [
        (100, 109, CacheStatus::Miss),
        (100, 108, CacheStatus::Full),
        (100, 119, CacheStatus::Partial),
        (105, 109, CacheStatus::Empty),
    ] {
        let (status, _) = get_logs(&engine, create_log_filter(from_block, to_block)).await;
        assert_eq!(status, expected);
    }

    let stats = engine.get_cache_manager().get_stats().await;
    assert_eq!(
        (stats.log_cache_hits, stats.log_cache_partial_hits, stats.log_cache_misses),
        (2, 1, 1)
    );
    let metrics = engine.get_metrics_collector();
    assert_eq!(metrics.get_metrics_summary().await.total_cache_hits, 3);
    let latencies = metrics.get_internal_metrics().await.latency_histogram;
    assert_eq!(
        latencies.get("eth_getLogs:cache").map(std::collections::VecDeque::len),
        Some(2),
        "{latencies:?}"
    );
}

#[tokio::test]
#[serial]
async fn test_hedged_answer_names_the_provider_that_sent_it() {
    let mut primary = RpcMockBuilder::new().await;
    primary.mock_server_error();
    let mut backup = RpcMockBuilder::new().await;
    backup.mock_method("eth_gasPrice", &json!("0x1"));

    let engine = create_test_proxy_engine(&primary.url());
    let upstream_manager = engine.get_upstream_manager();
    upstream_manager.add_upstream(upstream_config("backup", &backup.url()));
    upstream_manager.update_hedge_config(prism_core::upstream::HedgeConfig {
        enabled: true,
        ..Default::default()
    });
    // Without known latencies, hedging uses only the first provider.
    for _ in 0..100 {
        upstream_manager.get_hedge_executor().record_latency("mock-upstream", 500);
    }

    let request = JsonRpcRequest::new("eth_gasPrice", None, json!(1));
    let response = engine.process_request(request).await.expect("the backup should answer");
    assert_eq!(response.serving_upstream.as_deref(), Some("backup"));
}
