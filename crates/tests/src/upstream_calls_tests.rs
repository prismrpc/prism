//! Tests that every request that reaches a provider is counted, and why it was sent.

use mockito::{Mock, Server, ServerGuard};
use prism_core::{
    chain::ChainState,
    metrics::MetricsCollector,
    types::{JsonRpcRequest, UpstreamConfig},
    upstream::{
        CallTotals, ConsensusConfig, ConsensusEngine, HedgeConfig, HedgeExecutor, HttpClient,
        ScoringConfig, ScoringEngine, UpstreamEndpoint,
    },
};
use serde_json::json;
use std::{sync::Arc, time::Duration};

/// Starts a provider that answers after this time.
async fn start_provider(delay: Duration) -> (ServerGuard, Mock) {
    let mut server = Server::new_async().await;
    let mock = server
        .mock("POST", "/")
        .with_chunked_body(move |writer| {
            std::thread::sleep(delay);
            writer.write_all(br#"{"jsonrpc":"2.0","id":1,"result":"0x64"}"#)
        })
        .expect_at_least(1)
        .create_async()
        .await;
    (server, mock)
}

fn endpoint(name: &str, url: &str, client: &Arc<HttpClient>) -> Arc<UpstreamEndpoint> {
    let config =
        UpstreamConfig { name: Arc::from(name), url: url.to_string(), ..UpstreamConfig::default() };
    Arc::new(UpstreamEndpoint::new(config, Arc::clone(client)))
}

fn request(method: &str) -> JsonRpcRequest {
    JsonRpcRequest::new(method, Some(json!([])), json!(1))
}

fn calls(client: u64, internal: u64) -> CallTotals {
    CallTotals { client, internal }
}

#[tokio::test]
async fn test_both_calls_of_a_hedged_request_are_counted() {
    let client = Arc::new(HttpClient::new().unwrap());
    let (slow, _slow_mock) = start_provider(Duration::from_secs(2)).await;
    let (fast, _fast_mock) = start_provider(Duration::ZERO).await;
    let upstreams =
        vec![endpoint("slow", &slow.url(), &client), endpoint("fast", &fast.url(), &client)];
    let executor = HedgeExecutor::new(HedgeConfig {
        enabled: true,
        min_delay_ms: 10,
        max_delay_ms: 50,
        ..HedgeConfig::default()
    });
    for _ in 0..20 {
        executor.record_latency("slow", 10);
    }

    let request = Arc::new(request("eth_chainId"));
    let response = executor.execute_hedged(request, upstreams).await.unwrap();
    assert_eq!(response.result, Some(json!("0x64")));

    assert_eq!(client.calls().of_upstream("slow"), calls(1, 0));
    assert_eq!(client.calls().of_upstream("fast"), calls(1, 0));
}

#[tokio::test]
async fn test_every_call_for_consensus_is_counted() {
    let client = Arc::new(HttpClient::new().unwrap());
    let mut servers = Vec::new();
    let mut upstreams = Vec::new();
    for name in ["a", "b", "c"] {
        let (server, mock) = start_provider(Duration::ZERO).await;
        upstreams.push(endpoint(name, &server.url(), &client));
        servers.push((server, mock));
    }
    let engine = ConsensusEngine::new(ConsensusConfig {
        enabled: true,
        max_count: 3,
        min_count: 3,
        ..ConsensusConfig::default()
    });
    let scoring =
        Arc::new(ScoringEngine::new(ScoringConfig::default(), Arc::new(ChainState::new())));

    let request = Arc::new(request("eth_getBalance"));
    engine.execute_consensus(request, upstreams, &scoring).await.unwrap();

    for name in ["a", "b", "c"] {
        assert_eq!(client.calls().of_upstream(name), calls(1, 0), "{name}");
    }
    assert_eq!(client.calls().all(), calls(3, 0));
}

#[tokio::test]
async fn test_health_checks_are_calls_of_prism_itself() {
    let metrics = MetricsCollector::new().unwrap();
    let client = Arc::new(HttpClient::new().unwrap());
    let (server, mock) = start_provider(Duration::ZERO).await;
    let upstream = endpoint("checked", &server.url(), &client);

    // Asks for the latest and for the finalized block
    assert!(upstream.health_check().await);
    mock.expect(2).assert_async().await;
    assert_eq!(client.calls().of_upstream("checked"), calls(0, 2));

    upstream.send_request(&request("eth_chainId")).await.unwrap();
    assert!(upstream.send_request(&request("custom_method")).await.is_ok());
    assert_eq!(client.calls().of_upstream("checked"), calls(2, 2));

    let output = metrics.get_prometheus_metrics();
    for (method, reason) in [
        ("eth_blockNumber", "internal"),
        ("eth_getBlockByNumber", "internal"),
        ("eth_chainId", "client"),
        ("unsupported", "client"),
    ] {
        let line = format!(
            r#"rpc_upstream_calls_total{{upstream="checked",method="{method}",reason="{reason}"}} 1"#
        );
        assert!(output.contains(&line), "{line} is missing in:\n{output}");
    }
    assert!(!output.contains("custom_method"));
}

#[tokio::test]
async fn test_duration_of_failed_calls_is_recorded() {
    let metrics = MetricsCollector::new().unwrap();
    let client = Arc::new(HttpClient::new().unwrap());
    let mut server = Server::new_async().await;
    let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":3,"message":"execution reverted"}}"#;
    server.mock("POST", "/").with_body(body).create_async().await;
    let upstream = endpoint("reverting", &server.url(), &client);

    upstream.send_request(&request("eth_call")).await.unwrap_err();
    assert!(!upstream.health_check().await, "only the calls for clients are recorded");

    let output = metrics.get_prometheus_metrics();
    let line = r#"rpc_upstream_call_duration_seconds_count{upstream="reverting"} 1"#;
    assert!(output.contains(line), "{line} is missing in:\n{output}");
}

#[tokio::test]
async fn test_unsent_requests_are_not_counted_while_the_circuit_breaker_is_open() {
    let client = Arc::new(HttpClient::new().unwrap());
    let upstream = endpoint("broken", "http://127.0.0.1:9", &client);
    for _ in 0..10 {
        upstream.circuit_breaker().on_failure().await;
    }

    assert!(upstream.send_request(&request("eth_chainId")).await.is_err());
    assert!(!upstream.health_check().await);
    assert_eq!(client.calls().all(), CallTotals::default());
}
