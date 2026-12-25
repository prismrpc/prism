//! Failover and Circuit Breaker Tests
//!
//! Tests for upstream failover behavior when Geth nodes go down or become unresponsive.
//! These tests manipulate Docker containers to simulate node failures.
//!
//! WARNING: These tests modify Docker container state and MUST run serially.
//! All tests in this file are marked with #[serial] to prevent concurrent
//! container manipulation which would affect other tests.
//!
//! Note: The sealer node must NOT be stopped or paused. It produces the blocks, and the RPC
//! nodes lose their connection to it. `docker/devnet/config.test.toml` therefore gives an RPC
//! node the highest weight: it answers the requests, so taking it down needs a real failover.

use super::{
    client::E2eClient,
    config::{containers, E2eConfig},
    fixtures::{metric_sum, metric_value, ContainerGuard, DockerControl, TestFixtures},
};
use serial_test::serial;
use std::time::{Duration, Instant};

const RPC_CONTAINERS: [&str; 3] = [containers::RPC_1, containers::RPC_2, containers::RPC_3];

/// Upstreams in `docker/devnet/config.test.toml`: the sealer and the three RPC nodes
const TOTAL_UPSTREAMS: u64 = 4;

/// Time in which health checks (every 10 s, up to 5 s each) must notice a change, with reserve
const HEALTH_CHANGE_TIMEOUT: Duration = Duration::from_secs(40);

/// Limit for a request that first waits for one hanging node (`timeout_seconds = 5`)
const ONE_TIMEOUT: Duration = Duration::from_secs(8);

/// Limit for a request that no longer waits for a node that is down
const FAST: Duration = Duration::from_secs(2);

/// Waits until all nodes run and Prism considers all of them healthy
async fn setup() -> E2eClient {
    let client = E2eClient::new(E2eConfig::from_env());
    TestFixtures::new(client.clone())
        .wait_for_environment(Duration::from_secs(30))
        .await
        .expect("Environment not ready");

    for container in RPC_CONTAINERS {
        if !DockerControl::is_container_running(container).unwrap_or(false) {
            DockerControl::start_container(container).expect("Failed to start container");
        }
    }
    wait_for_healthy_upstreams(&client, TOTAL_UPSTREAMS).await;
    client
}

/// Name of the upstream in the Prism config that belongs to a container
fn upstream_name(container: &str) -> &str {
    container.strip_prefix("prism-").expect("devnet containers start with prism-")
}

async fn healthy_upstreams(client: &E2eClient) -> u64 {
    let health = client.get_health().await.expect("Health check failed");
    health["upstreams"]["healthy"].as_u64().expect("healthy count is a number")
}

async fn wait_for_healthy_upstreams(client: &E2eClient, expected: u64) {
    let start = Instant::now();
    loop {
        let healthy = healthy_upstreams(client).await;
        if healthy == expected {
            return;
        }
        assert!(
            start.elapsed() < HEALTH_CHANGE_TIMEOUT,
            "{healthy} instead of {expected} upstreams are healthy after {HEALTH_CHANGE_TIMEOUT:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Waits until a gauge of an upstream has the expected value
async fn wait_for_upstream_gauge(client: &E2eClient, gauge: &str, container: &str, expected: f64) {
    let upstream = upstream_name(container);
    let start = Instant::now();
    loop {
        let metrics = client.get_metrics().await.expect("Failed to get metrics");
        let value = metric_value(&metrics, gauge, &[("upstream", upstream)]);
        if value.is_some_and(|value| (value - expected).abs() < f64::EPSILON) {
            return;
        }
        assert!(
            start.elapsed() < HEALTH_CHANGE_TIMEOUT,
            "{gauge} of {upstream} is {value:?} instead of {expected}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Number of requests an upstream has answered
async fn answered_by(client: &E2eClient, container: &str) -> f64 {
    let metrics = client.get_metrics().await.expect("Failed to get metrics");
    metric_sum(&metrics, "rpc_requests_success_total", &[("upstream", upstream_name(container))])
}

/// Sends requests one after another, each must succeed within the limit
async fn assert_requests_succeed(client: &E2eClient, count: usize, limit: Duration, context: &str) {
    for i in 1..=count {
        let start = Instant::now();
        let result = client.get_block_number().await;
        let duration = start.elapsed();

        assert!(result.is_ok(), "{context}: request {i} failed: {:?}", result.err());
        assert!(duration < limit, "{context}: request {i} took {duration:?}, limit {limit:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Container of the RPC node that currently answers the requests
///
/// The score of an upstream drops with its error rate and when it is a block behind, so after
/// the outages of earlier tests the sealer may take over for a moment.
async fn answering_container(client: &E2eClient) -> &'static str {
    let start = Instant::now();
    while start.elapsed() < HEALTH_CHANGE_TIMEOUT {
        let mut before = Vec::new();
        for container in RPC_CONTAINERS {
            before.push(answered_by(client, container).await);
        }
        assert_requests_succeed(client, 5, FAST, "before the failure").await;

        for (container, before) in RPC_CONTAINERS.into_iter().zip(before) {
            if answered_by(client, container).await >= before + 5.0 {
                return container;
            }
        }
    }
    panic!("no RPC node answers the requests, is the server running with config.test.toml?");
}

#[tokio::test]
#[serial]
async fn test_basic_failover_one_node_down() {
    let client = setup().await;
    let container = answering_container(&client).await;

    let _guard = ContainerGuard::stop_with_restore(container).expect("Failed to stop node");
    let answered_before = answered_by(&client, container).await;

    // From the first request on, before any health check has noticed the failure
    assert_requests_succeed(&client, 10, FAST, "answering node stopped").await;
    assert!(
        (answered_by(&client, container).await - answered_before).abs() < f64::EPSILON,
        "a stopped node cannot answer requests"
    );
}

#[tokio::test]
#[serial]
async fn test_failover_multiple_nodes_down() {
    let client = setup().await;

    let _guard1 =
        ContainerGuard::stop_with_restore(containers::RPC_1).expect("Failed to stop RPC node 1");
    let _guard2 =
        ContainerGuard::stop_with_restore(containers::RPC_2).expect("Failed to stop RPC node 2");

    // Two nodes that refuse the connection still leave a third attempt
    assert_requests_succeed(&client, 10, ONE_TIMEOUT, "RPC nodes 1 and 2 stopped").await;
}

#[tokio::test]
#[serial]
async fn test_failover_all_rpc_nodes_down() {
    let client = setup().await;

    let mut guards = Vec::new();
    for container in RPC_CONTAINERS {
        guards.push(ContainerGuard::stop_with_restore(container).expect("Failed to stop node"));
    }

    // A request tries three nodes at most, so the sealer is only reached for certain once the
    // stopped nodes are known to be down
    wait_for_healthy_upstreams(&client, 1).await;
    assert_requests_succeed(&client, 10, FAST, "only the sealer is left").await;
}

#[tokio::test]
#[serial]
async fn test_node_recovery() {
    let client = setup().await;
    let container = answering_container(&client).await;

    {
        let _guard = ContainerGuard::stop_with_restore(container).expect("Failed to stop node");
        wait_for_upstream_gauge(&client, "rpc_upstream_health", container, 0.0).await;
        assert_requests_succeed(&client, 3, FAST, "node is down").await;
    }

    wait_for_upstream_gauge(&client, "rpc_upstream_health", container, 1.0).await;
    wait_for_healthy_upstreams(&client, TOTAL_UPSTREAMS).await;
    assert_requests_succeed(&client, 3, FAST, "node is back").await;
}

#[tokio::test]
#[serial]
async fn test_circuit_breaker_trigger() {
    let client = setup().await;
    let container = answering_container(&client).await;

    {
        let _guard = ContainerGuard::stop_with_restore(container).expect("Failed to stop node");

        // More failures than circuit_breaker_threshold (3), none of which reaches the client
        assert_requests_succeed(&client, 10, FAST, "node fails").await;
        wait_for_upstream_gauge(&client, "rpc_circuit_breaker_state", container, 1.0).await;
        assert_requests_succeed(&client, 10, FAST, "circuit breaker open").await;
    }

    wait_for_upstream_gauge(&client, "rpc_circuit_breaker_state", container, 0.0).await;
}

#[tokio::test]
#[serial]
async fn test_paused_node_simulation() {
    let client = setup().await;
    let container = answering_container(&client).await;

    // A paused node accepts connections but never answers
    let _guard = ContainerGuard::pause_with_restore(container).expect("Failed to pause node");

    // The first requests wait for the node, but must get their answer from another one
    assert_requests_succeed(&client, 3, ONE_TIMEOUT, "answering node hangs").await;

    // Afterwards the node is known to be down and no longer costs any time
    wait_for_upstream_gauge(&client, "rpc_upstream_health", container, 0.0).await;
    assert_requests_succeed(&client, 10, FAST, "hanging node detected").await;
}

#[tokio::test]
#[serial]
async fn test_rolling_restart() {
    let client = setup().await;

    for container in RPC_CONTAINERS {
        DockerControl::restart_container(container).expect("Failed to restart");
        assert_requests_succeed(&client, 10, ONE_TIMEOUT, container).await;
        wait_for_healthy_upstreams(&client, TOTAL_UPSTREAMS).await;
    }
}

#[tokio::test]
#[serial]
async fn test_health_check_during_failure() {
    let client = setup().await;

    {
        let _guard = ContainerGuard::stop_with_restore(containers::RPC_1)
            .expect("Failed to stop RPC node 1");
        wait_for_healthy_upstreams(&client, TOTAL_UPSTREAMS - 1).await;
        assert!(client.is_proxy_healthy().await, "three healthy nodes are enough");
    }

    wait_for_healthy_upstreams(&client, TOTAL_UPSTREAMS).await;
}

#[tokio::test]
#[serial]
async fn test_continuous_requests_during_failover() {
    let client = setup().await;
    let container = answering_container(&client).await;

    let request_client = client.clone();
    let requests = tokio::spawn(async move {
        assert_requests_succeed(&request_client, 60, ONE_TIMEOUT, "node stops and returns").await;
    });

    // While requests are running, stop the answering node and start it again
    tokio::time::sleep(Duration::from_secs(1)).await;
    let guard = tokio::task::spawn_blocking(move || {
        ContainerGuard::stop_with_restore(container).expect("Failed to stop node")
    })
    .await
    .expect("Stop task panicked");
    tokio::time::sleep(Duration::from_secs(2)).await;
    tokio::task::spawn_blocking(move || drop(guard))
        .await
        .expect("Start task panicked");

    requests.await.expect("a request failed during the failover");
}

#[tokio::test]
#[serial]
async fn test_upstream_selection_after_failure() {
    let client = setup().await;
    let first = answering_container(&client).await;

    let _guard = ContainerGuard::stop_with_restore(first).expect("Failed to stop node");
    wait_for_upstream_gauge(&client, "rpc_upstream_health", first, 0.0).await;

    let second = answering_container(&client).await;
    assert_ne!(first, second, "another node must take over");
}

#[tokio::test]
#[serial]
async fn test_graceful_degradation() {
    let client = setup().await;

    // Verify service remains available as RPC nodes are progressively removed
    let mut guards = Vec::new();
    for (container, healthy) in RPC_CONTAINERS.into_iter().zip([3, 2, 1]) {
        guards.push(ContainerGuard::stop_with_restore(container).expect("Failed to stop node"));
        wait_for_healthy_upstreams(&client, healthy).await;
        assert_requests_succeed(&client, 5, FAST, &format!("{healthy} nodes left")).await;
    }
}
