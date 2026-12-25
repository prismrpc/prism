//! Metrics Endpoint Tests
//!
//! Tests for verifying the Prometheus metrics endpoint functionality
//! and metric accuracy.
//!
//! Other tests use the same server at the same time, so the tests compare values before and
//! after their own requests and expect at least the difference they caused.

use super::{
    client::{format_hex_u64, E2eClient, RpcRequest},
    config::E2eConfig,
    fixtures::{metric_sum, metric_value, TestFixtures},
};
use std::time::Duration;

/// Upstreams in `docker/devnet/config.test.toml`
const UPSTREAMS: [&str; 4] = ["geth-sealer", "geth-rpc-1", "geth-rpc-2", "geth-rpc-3"];

/// Setup function for tests
async fn setup() -> (E2eClient, TestFixtures) {
    let config = E2eConfig::from_env();
    let client = E2eClient::new(config);
    let fixtures = TestFixtures::new(client.clone());

    fixtures
        .wait_for_environment(Duration::from_secs(30))
        .await
        .expect("Environment not ready");

    (client, fixtures)
}

async fn get_metrics(client: &E2eClient) -> String {
    client.get_metrics().await.expect("Failed to get metrics")
}

/// Asserts that a counter grew by at least `expected` between two scrapes
fn assert_increased(before: &str, after: &str, name: &str, labels: &[(&str, &str)], expected: f64) {
    let increase = metric_sum(after, name, labels) - metric_sum(before, name, labels);
    assert!(
        increase >= expected,
        "{name} {labels:?} grew by {increase}, expected at least {expected}"
    );
}

#[tokio::test]
async fn test_metrics_endpoint_available() {
    let (client, _fixtures) = setup().await;
    client.get_block_number().await.expect("Request failed");

    let metrics = get_metrics(&client).await;
    assert!(metrics.contains("# TYPE rpc_requests_total counter"), "no type line in: {metrics}");
}

#[tokio::test]
async fn test_request_metrics_increment() {
    let (client, _fixtures) = setup().await;
    let before = get_metrics(&client).await;

    for _ in 0..5 {
        client.get_block_number().await.expect("Request failed");
    }

    let after = get_metrics(&client).await;
    let labels = [("method", "eth_blockNumber")];
    assert_increased(&before, &after, "rpc_requests_total", &labels, 5.0);
    assert_increased(&before, &after, "rpc_requests_success_total", &labels, 5.0);
}

#[tokio::test]
async fn test_cache_metrics_present() {
    let (client, fixtures) = setup().await;
    let block_num = fixtures.get_finalized_block().await.expect("Failed to get block");
    let block_hex = format_hex_u64(block_num);
    let before = get_metrics(&client).await;

    // The first request may already be a hit because of other tests, the second one must be
    for _ in 0..2 {
        client.get_block_by_number(&block_hex, false).await.expect("Request failed");
    }

    let after = get_metrics(&client).await;
    let labels = [("method", "eth_getBlockByNumber")];
    assert_increased(&before, &after, "rpc_cache_hits_total", &labels, 1.0);

    let lookups = |metrics: &str| {
        metric_sum(metrics, "rpc_cache_hits_total", &labels) +
            metric_sum(metrics, "rpc_cache_misses_total", &labels)
    };
    assert!(lookups(&after) - lookups(&before) >= 2.0, "every lookup is a hit or a miss");
}

#[tokio::test]
async fn test_upstream_metrics_present() {
    let (client, _fixtures) = setup().await;
    let answered = |metrics: &str| -> f64 {
        UPSTREAMS
            .iter()
            .map(|name| metric_sum(metrics, "rpc_requests_success_total", &[("upstream", name)]))
            .sum()
    };
    let before = answered(&get_metrics(&client).await);

    // The block number is never served from the cache
    for _ in 0..3 {
        client.get_block_number().await.expect("Request failed");
    }

    let after = answered(&get_metrics(&client).await);
    assert!(after - before >= 3.0, "answers per upstream: {before} before, {after} after");
}

#[tokio::test]
async fn test_latency_metrics_present() {
    let (client, _fixtures) = setup().await;
    let before = get_metrics(&client).await;

    for _ in 0..5 {
        client.get_block_number().await.expect("Request failed");
    }

    let after = get_metrics(&client).await;
    let labels = [("method", "eth_blockNumber")];
    assert_increased(&before, &after, "rpc_request_duration_seconds_count", &labels, 5.0);
    assert_increased(&before, &after, "rpc_request_duration_seconds_bucket", &labels, 5.0);
    assert!(metric_sum(&after, "rpc_request_duration_seconds_sum", &labels) > 0.0);
}

#[tokio::test]
async fn test_health_metrics_present() {
    let (client, _fixtures) = setup().await;
    let block_number = client.get_block_number().await.expect("Request failed");
    let metrics = get_metrics(&client).await;

    let healthy = metric_value(&metrics, "rpc_healthy_upstreams", &[]);
    assert!(healthy.is_some_and(|count| count >= 1.0), "healthy upstreams: {healthy:?}");

    for upstream in UPSTREAMS {
        let labels = [("upstream", upstream)];
        assert!(
            metric_value(&metrics, "rpc_upstream_health", &labels).is_some(),
            "no health of {upstream}"
        );
        assert!(
            metric_sum(&metrics, "rpc_health_check_success_total", &labels) >= 1.0,
            "no successful health check of {upstream}"
        );
    }

    #[allow(clippy::cast_precision_loss)]
    let expected_tip = block_number as f64 - 2.0;
    let tip = metric_value(&metrics, "rpc_chain_tip_block", &[]);
    assert!(tip.is_some_and(|tip| tip >= expected_tip), "tip {tip:?}, block {block_number}");
}

#[tokio::test]
async fn test_error_metrics_increment_on_invalid_request() {
    let (client, _fixtures) = setup().await;
    let before = get_metrics(&client).await;

    let result = client
        .proxy_request::<serde_json::Value>("eth_unsupportedMethod", serde_json::json!([]))
        .await;
    assert!(result.is_err(), "unsupported method was accepted");

    let after = get_metrics(&client).await;
    assert_increased(
        &before,
        &after,
        "rpc_validation_errors_by_type_total",
        &[("error_type", "method_not_allowed")],
        1.0,
    );
}

#[tokio::test]
async fn test_metrics_method_labels() {
    let (client, _fixtures) = setup().await;
    let before = get_metrics(&client).await;

    client.get_block_number().await.expect("Request failed");
    client.get_chain_id().await.expect("Request failed");
    client.get_balance(&client.config().test_account).await.expect("Request failed");

    let after = get_metrics(&client).await;
    for method in ["eth_blockNumber", "eth_chainId", "eth_getBalance"] {
        assert_increased(&before, &after, "rpc_requests_total", &[("method", method)], 1.0);
    }
}

#[tokio::test]
async fn test_batch_metrics_increment() {
    let (client, _fixtures) = setup().await;
    let before = get_metrics(&client).await;

    let requests = vec![
        RpcRequest::with_id("eth_blockNumber", serde_json::json!([]), 1),
        RpcRequest::with_id("eth_chainId", serde_json::json!([]), 2),
    ];
    client.proxy_batch_request(requests).await.expect("Batch request failed");

    let after = get_metrics(&client).await;
    assert_increased(&before, &after, "rpc_batch_requests_total", &[], 1.0);
}

#[tokio::test]
async fn test_metrics_concurrent_requests() {
    let (client, _fixtures) = setup().await;
    let before = get_metrics(&client).await;

    let handles: Vec<_> = (0..20)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.get_block_number().await })
        })
        .collect();
    for handle in handles {
        handle.await.expect("Request task panicked").expect("Request failed");
    }

    // No request may get lost in the counters
    let after = get_metrics(&client).await;
    let labels = [("method", "eth_blockNumber")];
    assert_increased(&before, &after, "rpc_requests_total", &labels, 20.0);
}

#[tokio::test]
async fn test_metrics_format_valid() {
    let (client, _fixtures) = setup().await;
    client.get_block_number().await.expect("Request failed");

    let metrics = get_metrics(&client).await;
    let mut metric_count = 0;
    for line in metrics.lines().filter(|line| !line.is_empty() && !line.starts_with('#')) {
        // metric_name{labels} value, or metric_name value
        let (name, value) = line.rsplit_once(' ').expect("metric line without a value");
        assert!(value.parse::<f64>().is_ok(), "Invalid metric value: {line}");
        assert_eq!(name.contains('{'), name.ends_with('}'), "Invalid labels: {line}");
        metric_count += 1;
    }
    assert!(metric_count > 0, "Metrics should not be empty");
}
