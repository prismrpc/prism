//! Integration tests for failover between providers.
//!
//! They check that a request reaches another provider when the first one fails, that a failing
//! provider is taken out of rotation, and that errors caused by the request itself do not count
//! against the provider.

use crate::manager_builder;
use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use prism_core::{
    chain::ChainState,
    metrics::MetricsCollector,
    types::{JsonRpcRequest, JsonRpcResponse, UpstreamConfig},
    upstream::{
        circuit_breaker::CircuitBreakerState,
        consensus::ConsensusConfig,
        errors::UpstreamError,
        hedging::{HedgeConfig, HedgeExecutor},
        http_client::{HttpClient, HttpClientConfig},
        scoring::ScoringConfig,
        UpstreamEndpoint, UpstreamManager, UpstreamManagerBuilder,
    },
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// How a [`Provider`] answers.
#[derive(Clone)]
pub(crate) enum Answer {
    /// A successful JSON-RPC response.
    Result(Value),
    /// A JSON-RPC error with this HTTP status.
    RpcError(u16, i32, &'static str),
    /// A JSON-RPC error with these members.
    Error(Value),
    /// Only an HTTP status, without a JSON-RPC body.
    Status(u16),
    /// A body that is said to be compressed with gzip, but is not.
    BrokenGzip,
    /// Never answers.
    Hang,
    /// Answers everything but `eth_call`.
    HangOnCalls,
    /// A successful JSON-RPC response after this many milliseconds.
    Slow(u64),
}

/// A provider that always answers in the same way, and counts the requests it gets.
pub(crate) struct Provider {
    url: String,
    requests: Arc<AtomicUsize>,
}

impl Provider {
    pub(crate) async fn start(answer: Answer) -> Self {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let app = Router::new().route(
            "/",
            post(move |Json(request): Json<Value>| {
                counter.fetch_add(1, Ordering::SeqCst);
                let answer = answer.clone();
                async move {
                    let id = request["id"].clone();
                    let (status, body) = match answer {
                        Answer::Result(result) => {
                            (200, json!({"jsonrpc": "2.0", "id": id, "result": result}))
                        }
                        Answer::RpcError(status, code, message) => (
                            status,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {"code": code, "message": message}
                            }),
                        ),
                        Answer::Error(error) => {
                            (200, json!({"jsonrpc": "2.0", "id": id, "error": error}))
                        }
                        Answer::Status(status) => (status, json!("no JSON-RPC response")),
                        Answer::BrokenGzip => {
                            return ([("content-encoding", "gzip")], "not gzip").into_response();
                        }
                        Answer::HangOnCalls if request["method"] != "eth_call" => {
                            (200, json!({"jsonrpc": "2.0", "id": id, "result": "0x1"}))
                        }
                        Answer::Slow(ms) => {
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                            (200, json!({"jsonrpc": "2.0", "id": id, "result": "0x1"}))
                        }
                        Answer::Hang | Answer::HangOnCalls => std::future::pending().await,
                    };
                    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, requests }
    }

    pub(crate) fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub(crate) fn config(&self, name: &str) -> UpstreamConfig {
        UpstreamConfig {
            url: self.url.clone(),
            name: Arc::from(name),
            chain_id: 1,
            weight: 1,
            timeout_seconds: 1,
            supports_websocket: false,
            ws_url: None,
            circuit_breaker_threshold: 2,
            circuit_breaker_timeout_seconds: 60,
        }
    }

    fn endpoint(&self) -> UpstreamEndpoint {
        UpstreamEndpoint::new(self.config("provider"), Arc::new(HttpClient::new().unwrap()))
    }
}

/// Creates a manager with these providers, named `a`, `b`, `c` and so on. As long as nothing is
/// known about their speed, the first one is preferred.
fn manager(providers: &[&Provider]) -> UpstreamManager {
    let manager = manager_builder()
        .chain_state(Arc::new(ChainState::new()))
        .concurrency_limit(100)
        .build()
        .unwrap();
    for (provider, name) in providers.iter().zip('a'..) {
        manager.add_upstream(provider.config(&name.to_string()));
    }
    manager
}

/// A request that uses the timeout from the provider's configuration (1 second in these tests).
fn call() -> JsonRpcRequest {
    JsonRpcRequest::new(
        "eth_call",
        Some(json!([{"to": "0x0000000000000000000000000000000000000001"}, "latest"])),
        json!(7),
    )
}

fn served_by(result: &Result<JsonRpcResponse, UpstreamError>) -> &str {
    match result {
        Ok(response) => response.serving_upstream.as_deref().expect("serving provider"),
        Err(e) => panic!("the request should have been answered by another provider: {e}"),
    }
}

async fn breaker_state(manager: &UpstreamManager, name: &str) -> CircuitBreakerState {
    let upstreams = manager.get_all_upstreams();
    let upstream = upstreams.iter().find(|u| &*u.config().name == name).unwrap();
    upstream.get_circuit_breaker_state().await
}

fn ok() -> Answer {
    Answer::Result(json!("0x1"))
}

#[tokio::test]
async fn failed_request_goes_to_the_next_provider() {
    for failure in [
        Answer::Status(503),
        Answer::Status(401),
        Answer::Status(404),
        Answer::RpcError(200, -32603, "Internal error"),
        Answer::BrokenGzip,
    ] {
        let (a, b) = (Provider::start(failure).await, Provider::start(ok()).await);
        let manager = manager(&[&a, &b]);

        assert_eq!(served_by(&manager.send_request_auto(&call()).await), "b");
        assert!(a.requests() > 0, "the first provider should have been tried first");
    }
}

#[tokio::test]
async fn unreachable_provider_is_replaced() {
    let mut a = Provider::start(ok()).await;
    let closed_port = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    a.url = format!("http://{}/", closed_port.local_addr().unwrap());
    drop(closed_port);
    let b = Provider::start(ok()).await;

    assert_eq!(served_by(&manager(&[&a, &b]).send_request_auto(&call()).await), "b");
}

#[tokio::test]
async fn failed_request_goes_to_the_next_provider_with_scoring() {
    let (a, b) = (Provider::start(Answer::Status(503)).await, Provider::start(ok()).await);
    let manager = manager(&[&a, &b]);
    manager.update_scoring_config(ScoringConfig { enabled: true, ..ScoringConfig::default() });

    assert_eq!(served_by(&manager.send_request_auto(&call()).await), "b");
    assert_eq!(a.requests(), 3, "the first provider should have been tried first");
}

#[tokio::test]
async fn at_most_three_providers_are_tried() {
    let mut failing = Vec::new();
    for _ in 0..4 {
        failing.push(Provider::start(Answer::RpcError(200, -32603, "Internal error")).await);
    }
    let last = Provider::start(ok()).await;
    let manager = manager(&[&failing[0], &failing[1], &failing[2], &failing[3], &last]);

    let result = manager.send_request_auto(&call()).await;

    assert!(matches!(result, Err(UpstreamError::RpcError(-32603, ..))), "{result:?}");
    let tried: usize = failing.iter().map(Provider::requests).sum();
    assert_eq!((tried, last.requests()), (3, 0));
}

#[tokio::test]
async fn hanging_provider_is_replaced_and_taken_out_of_rotation() {
    let (a, b) = (Provider::start(Answer::Hang).await, Provider::start(ok()).await);
    let manager = manager(&[&a, &b]);

    // The first provider gets the configured second, and only once
    let start = Instant::now();
    assert_eq!(served_by(&manager.send_request_auto(&call()).await), "b");
    assert!(start.elapsed() < Duration::from_millis(1900), "took {:?}", start.elapsed());

    // It is avoided until the health check, which was started by the timeout, has finished
    let start = Instant::now();
    assert_eq!(served_by(&manager.send_request_auto(&call()).await), "b");
    assert!(start.elapsed() < Duration::from_millis(500), "took {:?}", start.elapsed());

    // Both this health check and the next one time out
    assert!(!manager.get_all_upstreams()[0].health_check().await);
    assert!(!manager.get_all_upstreams()[0].health_check().await);
    assert_eq!(breaker_state(&manager, "a").await, CircuitBreakerState::Open);
    assert_eq!(a.requests(), 3, "one call and two health checks");
}

#[tokio::test]
async fn expensive_requests_do_not_block_providers() {
    let (a, b) =
        (Provider::start(Answer::HangOnCalls).await, Provider::start(Answer::HangOnCalls).await);
    let manager = manager(&[&a, &b]);

    for _ in 0..3 {
        let result = manager.send_request_auto(&call()).await;
        assert!(matches!(result, Err(UpstreamError::Timeout)), "{result:?}");
    }

    for name in ["a", "b"] {
        assert_eq!(breaker_state(&manager, name).await, CircuitBreakerState::Closed);
    }
    let cheap = JsonRpcRequest::new("eth_blockNumber", None, json!(1));
    assert!(manager.send_request_auto(&cheap).await.is_ok());
}

#[tokio::test]
async fn timeouts_of_cheap_requests_open_the_breaker() {
    let a = Provider::start(Answer::Status(504)).await;
    let endpoint = a.endpoint();
    let cheap = JsonRpcRequest::new("eth_chainId", None, json!(1));

    for _ in 0..2 {
        assert!(endpoint.send_request(&cheap).await.is_err());
    }

    assert_eq!(endpoint.get_circuit_breaker_state().await, CircuitBreakerState::Open);
}

#[tokio::test]
async fn errors_caused_by_the_request_do_not_count_against_the_provider() {
    for (status, code, message) in [
        (200, -32000, "header not found"),
        (200, -32000, "missing trie node 0f1c (path ) state 0x0f1c is not available"),
        (200, -32000, "World state unavailable"),
        (403, -32000, "Archive requests need a paid plan"),
        (403, -32600, "historical state is only for archive plans"),
        (200, -32000, "invalid opcode: INVALID"),
        (200, -32000, "execution aborted (timeout = 5s)"),
        (200, -32005, "query returned more than 10000 results"),
        (200, -32603, "execution reverted: internal server error"),
        (200, 3, "execution reverted: not the owner"),
        (400, -32602, "invalid argument 0: hex string without 0x prefix"),
        (400, -32000, "block range is too large"),
        (500, -32000, "execution reverted"),
    ] {
        let a = Provider::start(Answer::RpcError(status, code, message)).await;
        let manager = manager(&[&a]);

        for _ in 0..3 {
            match manager.send_request_auto(&call()).await {
                Err(UpstreamError::RpcError(got_code, got_message, _)) => {
                    assert_eq!((got_code, got_message.as_str()), (code, message));
                }
                other => panic!("{message}: the client should get this error, got {other:?}"),
            }
        }
        assert_eq!(breaker_state(&manager, "a").await, CircuitBreakerState::Closed, "{message}");
        assert_eq!(a.requests(), 3, "{message}");

        // Reverts and invalid parameters are the same everywhere, other limits are not
        let b = Provider::start(ok()).await;
        let result = self::manager(&[&a, &b]).send_request_auto(&call()).await;
        let is_same_everywhere = message.contains("reverted") || code == -32602;
        assert_eq!(b.requests(), usize::from(!is_same_everywhere), "{message}: {result:?}");
    }
}

#[tokio::test]
async fn refused_methods_do_not_count_against_the_provider() {
    let request = JsonRpcRequest::new("eth_simulateV1", Some(json!([{}, "latest"])), json!(7));
    for (status, code, message) in [
        (403, -32601, "rpc method is not whitelisted"),
        (403, -32000, "eth_simulateV1 is not available on the Free tier"),
        (403, -32600, "Unsupported method: eth_simulateV1"),
        (404, -32601, "the method eth_simulateV1 does not exist"),
    ] {
        let a = Provider::start(Answer::RpcError(status, code, message)).await;
        let only_a = manager(&[&a]);
        for _ in 0..3 {
            let result = only_a.send_request_auto(&request).await;
            let Err(UpstreamError::RpcError(got_code, got_message, _)) = result else {
                panic!("{message}: the client should get this error, got {result:?}");
            };
            assert_eq!((got_code, got_message.as_str()), (code, message));
        }
        let upstream = Arc::clone(&only_a.get_all_upstreams()[0]);
        assert_eq!(upstream.get_circuit_breaker_failure_count().await, 0, "{message}");
        assert_eq!(upstream.failed_requests(), 0, "{message}");

        let b = Provider::start(ok()).await;
        assert_eq!(served_by(&manager(&[&a, &b]).send_request_auto(&request).await), "b");

        // A provider that refuses every method is still noticed
        upstream.health_check().await;
        assert!(!upstream.health_check().await, "{message}");
        upstream.invalidate_health_cache();
        assert!(!upstream.is_healthy().await, "{message}");
    }
}

#[tokio::test]
async fn errors_of_the_provider_open_its_breaker() {
    for failure in [
        Answer::Status(503),
        Answer::Status(401),
        Answer::Status(403),
        Answer::Status(404),
        // A wrong API key, whatever the code is
        Answer::RpcError(401, -32601, "method not found"),
        Answer::RpcError(403, -32000, "invalid API key"),
        Answer::RpcError(403, -32600, "Must be authenticated!"),
        Answer::RpcError(404, -32000, "project not found"),
        Answer::RpcError(200, -32603, "Internal error"),
        Answer::RpcError(200, -32000, "internal server error"),
        Answer::BrokenGzip,
    ] {
        let a = Provider::start(failure).await;
        let endpoint = a.endpoint();
        for _ in 0..2 {
            assert!(endpoint.send_request(&call()).await.is_err());
        }
        assert_eq!(endpoint.get_circuit_breaker_state().await, CircuitBreakerState::Open);
        assert!(!endpoint.is_healthy().await, "an open breaker should apply immediately");
    }
}

/// With `eth_call`, the answer of another provider would be just as large.
#[tokio::test]
async fn answers_that_are_too_large_do_not_count_against_the_provider() {
    let builder = || {
        manager_builder()
            .chain_state(Arc::new(ChainState::new()))
            .max_response_size(1000)
    };
    let consensus = ConsensusConfig {
        enabled: true,
        methods: vec!["eth_call".to_string()],
        ..ConsensusConfig::default()
    };
    for (builder, providers_per_request) in [
        (builder(), 1),
        (builder().enable_scoring(), 1),
        (builder().enable_hedging(), 1),
        (builder().consensus_config(consensus), 2),
    ] {
        let large = Answer::Result(json!("x".repeat(1000)));
        let (a, b) = (Provider::start(large.clone()).await, Provider::start(large).await);
        let manager = builder.build().unwrap();
        manager.add_upstream(a.config("a"));
        manager.add_upstream(b.config("b"));

        for _ in 0..3 {
            let result = manager.send_request_auto(&call()).await;
            assert!(matches!(result, Err(UpstreamError::ResponseTooLarge)), "{result:?}");
        }

        assert_eq!(a.requests() + b.requests(), 3 * providers_per_request);
        for upstream in manager.get_all_upstreams().iter() {
            assert_eq!(upstream.get_circuit_breaker_failure_count().await, 0);
            assert_eq!(upstream.failed_requests(), 0);
            assert!(upstream.is_healthy().await && !upstream.should_be_avoided());
        }
    }
}

/// The result of `eth_getBalance` is always small, so another provider can answer.
#[tokio::test]
async fn small_result_is_requested_elsewhere_if_the_answer_is_too_large() {
    let builder = || {
        manager_builder()
            .chain_state(Arc::new(ChainState::new()))
            .max_response_size(1000)
    };
    let balance = JsonRpcRequest::new(
        "eth_getBalance",
        Some(json!(["0x0000000000000000000000000000000000000001", "latest"])),
        json!(7),
    );
    for builder in [builder(), builder().enable_scoring(), builder().enable_hedging()] {
        let a = Provider::start(Answer::Result(json!("x".repeat(1000)))).await;
        let b = Provider::start(ok()).await;
        let manager = builder.build().unwrap();
        manager.add_upstream(a.config("a"));
        manager.add_upstream(b.config("b"));

        assert_eq!(served_by(&manager.send_request_auto(&balance).await), "b");
        assert_eq!(a.requests(), 1, "the first provider should have been tried first");
        assert_eq!(breaker_state(&manager, "a").await, CircuitBreakerState::Closed);
        assert_eq!(manager.get_all_upstreams()[0].failed_requests(), 0);
    }
}

#[tokio::test]
async fn rate_limited_provider_is_avoided_while_there_are_others() {
    for limit in [
        Answer::Status(429),
        Answer::RpcError(429, -32005, "rate limit exceeded"),
        Answer::RpcError(200, -32005, "daily request count exceeded, request rate limited"),
        Answer::RpcError(200, 429, "Your app has exceeded its compute units per second capacity"),
    ] {
        let (a, b) = (Provider::start(limit).await, Provider::start(ok()).await);
        let manager = manager(&[&a, &b]);
        for _ in 0..3 {
            assert_eq!(served_by(&manager.send_request_auto(&call()).await), "b");
        }
        assert_eq!(a.requests(), 1, "a rate-limited provider should get a pause");
        assert_eq!(breaker_state(&manager, "a").await, CircuitBreakerState::Closed);
    }
}

#[tokio::test]
async fn rate_limited_provider_is_used_if_it_is_the_only_one() {
    let a = Provider::start(Answer::Status(429)).await;
    let manager = manager(&[&a]);
    let upstream = Arc::clone(&manager.get_all_upstreams()[0]);

    for _ in 0..3 {
        upstream.health_check().await;
        let result = manager.send_request_auto(&call()).await;
        assert!(matches!(result, Err(UpstreamError::HttpError(429, _))), "{result:?}");
    }
}

#[tokio::test]
async fn cancelled_health_check_does_not_block_the_next_one() {
    let a = Provider::start(Answer::Hang).await;
    let endpoint = a.endpoint();

    let cancelled = tokio::time::timeout(Duration::from_millis(100), endpoint.health_check()).await;
    assert!(cancelled.is_err());

    let next = tokio::time::timeout(Duration::from_secs(8), endpoint.health_check()).await;
    assert_eq!(next, Ok(false), "the next health check should run and report the timeout");
}

#[tokio::test]
async fn simultaneous_health_checks_share_one_request() {
    let a = Provider::start(ok()).await;
    let endpoint = a.endpoint();

    let results = futures::future::join_all((0..10).map(|_| endpoint.health_check())).await;

    assert!(results.into_iter().all(|healthy| healthy));
    assert_eq!(a.requests(), 2, "one for the latest and one for the finalized block");
}

#[tokio::test]
async fn own_connection_limit_does_not_count_against_the_provider() {
    let a = Provider::start(Answer::Hang).await;
    let client = Arc::new(
        HttpClient::with_config(HttpClientConfig {
            concurrent_limit: 1,
            permit_timeout_ms: 20,
            permit_timeout_scarce_ms: 20,
            scarce_permit_threshold: 0,
            ..HttpClientConfig::default()
        })
        .unwrap(),
    );
    let endpoint = Arc::new(UpstreamEndpoint::new(a.config("a"), client));
    let holding = tokio::spawn({
        let endpoint = Arc::clone(&endpoint);
        async move { endpoint.send_request(&call()).await }
    });
    while a.requests() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    for _ in 0..3 {
        let result = endpoint.send_request(&call()).await;
        assert!(matches!(result, Err(UpstreamError::ConcurrencyLimit(_))), "{result:?}");
        assert!(endpoint.health_check().await, "the health is not known to have changed");
    }
    assert_eq!(endpoint.get_circuit_breaker_state().await, CircuitBreakerState::Closed);
    assert!(endpoint.is_healthy().await);
    holding.abort();
}

#[tokio::test]
async fn missing_data_is_looked_up_at_one_other_provider() {
    let hash = json!([format!("0x{}", "ab".repeat(32))]);
    let lookups = [
        ("eth_getTransactionReceipt", hash.clone()),
        ("eth_getTransactionByHash", hash.clone()),
        ("eth_getBlockReceipts", json!([{"blockHash": hash[0]}])),
        ("eth_getBlockReceipts", hash.clone()),
        ("eth_getBlockByHash", hash),
        ("eth_getBlockByNumber", json!(["0x64", false])),
        ("eth_getBlockReceipts", json!(["0x64"])),
    ];
    for hedging in [false, true] {
        for (method, params) in &lookups {
            let a = Provider::start(Answer::Result(Value::Null)).await;
            let b = Provider::start(Answer::Result(json!({"number": "0x64"}))).await;
            let manager = manager(&[&a, &b]);
            manager.update_hedge_config(HedgeConfig { enabled: hedging, ..HedgeConfig::default() });
            manager.record_block_number("b", 100).await;
            let request = JsonRpcRequest::new(*method, Some(params.clone()), json!(7));

            let result = manager.send_request_auto(&request).await;

            assert_eq!(served_by(&result), "b", "{method}, hedging: {hedging}");
            let requests = (a.requests(), b.requests());
            if params[0] == "0x64" {
                // Their heights are not known, so both are asked for it before. After that, the
                // faster one comes first
                assert!(matches!(requests, (1 | 2, 2)), "{requests:?}, hedging: {hedging}");
            } else {
                assert_eq!(requests, (1, 1), "{method}, hedging: {hedging}");
            }
        }
    }
}

#[tokio::test]
async fn first_answer_is_awaited_if_there_is_no_connection_for_a_hedge() {
    let (a, b) = (Provider::start(Answer::Slow(900)).await, Provider::start(ok()).await);
    // The request to the first provider takes the only connection
    let client = Arc::new(HttpClient::with_concurrency_limit(1).unwrap());
    let upstreams = [(&a, "a"), (&b, "b")]
        .map(|(provider, name)| {
            Arc::new(UpstreamEndpoint::new(provider.config(name), Arc::clone(&client)))
        })
        .to_vec();
    let executor = HedgeExecutor::new(HedgeConfig { enabled: true, ..HedgeConfig::default() });
    for _ in 0..20 {
        executor.record_latency("a", 60);
    }

    let result = executor.execute_hedged(Arc::new(call()), upstreams).await;

    assert_eq!(served_by(&result), "a");
    assert_eq!(b.requests(), 0);
}

#[tokio::test]
async fn backup_is_asked_after_the_longest_delay_if_no_latency_is_known() {
    let (a, b) = (Provider::start(Answer::Hang).await, Provider::start(ok()).await);
    let client = Arc::new(HttpClient::with_concurrency_limit(10).unwrap());
    let upstreams = [(&a, "a"), (&b, "b")]
        .map(|(provider, name)| {
            Arc::new(UpstreamEndpoint::new(provider.config(name), Arc::clone(&client)))
        })
        .to_vec();
    let config = HedgeConfig { max_delay_ms: 200, ..HedgeConfig::default() };
    let executor = HedgeExecutor::new(config);
    let start = Instant::now();

    let result = executor.execute_hedged(Arc::new(call()), upstreams).await;

    assert_eq!(served_by(&result), "b");
    assert_eq!((a.requests(), b.requests()), (1, 1));
    let elapsed = start.elapsed();
    assert!((200..2000).contains(&elapsed.as_millis()), "{elapsed:?}");
}

#[tokio::test]
async fn backup_is_also_asked_with_scoring() {
    for scoring in [false, true] {
        let (a, b) = (Provider::start(Answer::Hang).await, Provider::start(ok()).await);
        let manager = manager(&[&a, &b]);
        manager.update_scoring_config(ScoringConfig { enabled: scoring, ..Default::default() });
        manager.update_hedge_config(HedgeConfig { max_delay_ms: 200, ..HedgeConfig::default() });
        // The first one has the best score and the best response time
        for (name, latency) in [("a", 1), ("b", 9000)] {
            (0..20).for_each(|_| manager.record_scoring_success(name, latency));
        }
        manager.update_scoring_config(ScoringConfig {
            enabled: scoring,
            top_n: 1,
            ..Default::default()
        });

        assert_eq!(served_by(&manager.send_request_auto(&call()).await), "b");
        assert_eq!((a.requests(), b.requests()), (1, 1), "scoring: {scoring}");
    }
}

#[tokio::test]
async fn provider_that_hangs_is_avoided_if_the_client_gives_up() {
    for (patience, expected) in [(300, "a"), (3200, "b")] {
        let (a, b) = (Provider::start(Answer::Hang).await, Provider::start(ok()).await);
        let manager = manager(&[&a, &b]);
        // Prism waits 30 seconds for logs, much longer than this client
        let request = JsonRpcRequest::new("eth_getLogs", Some(json!([{}])), json!(7));
        let patience = Duration::from_millis(patience);

        let first = tokio::time::timeout(patience, manager.send_request_auto(&request)).await;
        assert!(first.is_err(), "the first provider should have been asked, and not answer");
        let _ = tokio::time::timeout(patience, manager.send_request_auto(&request)).await;

        let failed = manager.get_all_upstreams()[0].failed_requests();
        if expected == "a" {
            // Every client may give up quickly. This says nothing about the provider
            assert_eq!((a.requests(), b.requests(), failed), (2, 0, 0));
        } else {
            assert_eq!((a.requests(), b.requests(), failed), (1, 1, 1));
        }
    }
}

#[tokio::test]
async fn missing_data_stays_missing_if_no_other_provider_has_it() {
    let request = JsonRpcRequest::new(
        "eth_getTransactionReceipt",
        Some(json!([format!("0x{}", "ab".repeat(32))])),
        json!(7),
    );
    for other in [Answer::Result(Value::Null), Answer::Status(503), Answer::Hang] {
        let a = Provider::start(Answer::Result(Value::Null)).await;
        let (b, c) = (Provider::start(other).await, Provider::start(ok()).await);
        let manager = manager(&[&a, &b, &c]);

        let response = manager.send_request_auto(&request).await.unwrap();

        assert!(response.error.is_none() && response.result.is_none_or(|r| r.is_null()));
        assert_eq!(response.serving_upstream.as_deref(), Some("a"));
        assert_eq!(c.requests(), 0, "only one other provider should be asked");
    }
}

#[tokio::test]
async fn blocks_above_the_tip_are_not_looked_up_twice() {
    let a = Provider::start(Answer::Result(Value::Null)).await;
    let b = Provider::start(Answer::Result(json!({"number": "0x65"}))).await;
    let manager = manager(&[&a, &b]);
    manager.record_block_number("a", 100).await;
    manager.record_block_number("b", 100).await;
    for method in ["eth_getBlockByNumber", "eth_getBlockReceipts"] {
        let request = JsonRpcRequest::new(method, Some(json!(["0x65", false])), json!(7));

        assert_eq!(served_by(&manager.send_request_auto(&request).await), "a");
        assert_eq!(b.requests(), 0, "{method}");
    }
}

/// Runs a request with hedging. A backup is asked if the first provider needs more than 100 ms.
async fn hedged(
    providers: &[&Provider],
    max_parallel: usize,
) -> (HedgeExecutor, Result<JsonRpcResponse, UpstreamError>) {
    let hedger = HedgeExecutor::new(HedgeConfig {
        enabled: true,
        min_delay_ms: 100,
        max_delay_ms: 100,
        max_parallel,
        ..HedgeConfig::default()
    });
    hedger.record_latency("a", 100);
    let upstreams = manager(providers).get_all_upstreams().to_vec();
    let result = hedger.execute_hedged(Arc::new(call()), upstreams).await;
    (hedger, result)
}

#[tokio::test]
async fn hedging_does_not_repeat_the_request_to_the_first_provider() {
    let (a, b) = (Provider::start(Answer::Slow(400)).await, Provider::start(Answer::Hang).await);

    for max_parallel in [1, 2] {
        let start = Instant::now();
        let (_, result) = hedged(&[&a, &b], max_parallel).await;
        assert_eq!(served_by(&result), "a");
        assert!(start.elapsed() < Duration::from_millis(490), "took {:?}", start.elapsed());
    }
    assert_eq!((a.requests(), b.requests()), (2, 1), "two calls, one of them with a backup");
}

#[tokio::test]
async fn hedging_returns_errors_caused_by_the_request() {
    let error = Answer::RpcError(200, -32602, "invalid argument 0");
    let (a, b) = (Provider::start(error).await, Provider::start(ok()).await);

    let (_, result) = hedged(&[&a, &b], 2).await;
    assert!(matches!(result, Err(UpstreamError::RpcError(-32602, ..))), "{result:?}");
    assert_eq!(b.requests(), 0, "the error is the same everywhere");
}

#[tokio::test]
async fn another_provider_is_asked_if_one_reports_its_limits_as_invalid_request() {
    for (status, code, message) in [
        (200, -32602, "query returned more than 10000 results"),
        (200, -32602, "Log response size exceeded"),
        (400, -32600, "eth_getLogs is limited to a 10 block range"),
        (200, -32601, "the method eth_call does not exist/is not available"),
    ] {
        let a = Provider::start(Answer::RpcError(status, code, message)).await;
        let b = Provider::start(ok()).await;
        let manager = manager(&[&a, &b]);

        for _ in 0..3 {
            assert_eq!(served_by(&manager.send_request_auto(&call()).await), "b", "{message}");
        }
        assert_eq!(breaker_state(&manager, "a").await, CircuitBreakerState::Closed, "{message}");
        let (_, result) = hedged(&[&a, &b], 2).await;
        assert_eq!(served_by(&result), "b", "{message}");
    }
}

#[tokio::test]
async fn another_provider_is_asked_if_one_does_not_serve_the_request() {
    let refusal = Answer::RpcError(200, -32701, "Please specify an address in your request");
    let a = Provider::start(refusal).await;
    let b = Provider::start(ok()).await;
    let down = Provider::start(Answer::Status(503)).await;

    assert_eq!(served_by(&manager(&[&a, &b]).send_request_auto(&call()).await), "b");
    let (_, result) = hedged(&[&a, &b], 2).await;
    assert_eq!(served_by(&result), "b");
    assert_eq!(a.requests(), 2);

    // The client can do something about the refusal, but not about the other error
    for providers in [[&a, &down], [&down, &a]] {
        let result = manager(&providers).send_request_auto(&call()).await;
        assert!(matches!(result, Err(UpstreamError::RpcError(-32701, ..))), "{result:?}");
        let (_, result) = hedged(&providers, 2).await;
        assert!(matches!(result, Err(UpstreamError::RpcError(-32701, ..))), "{result:?}");
    }
}

#[tokio::test]
async fn hedging_returns_the_last_error_if_all_providers_fail() {
    let limited = || Provider::start(Answer::RpcError(429, -32005, "rate limit exceeded"));
    let (a, b, c) = (limited().await, limited().await, limited().await);

    for max_parallel in [1, 2] {
        let (_, result) = hedged(&[&a, &b, &c], max_parallel).await;
        assert!(result.as_ref().is_err_and(UpstreamError::is_rate_limit), "{result:?}");
    }
    assert_eq!([a.requests(), b.requests(), c.requests()], [2, 2, 2]);
}

#[tokio::test]
async fn failures_of_a_slow_provider_count_if_a_backup_answers() {
    let (a, b) = (Provider::start(Answer::Slow(300)).await, Provider::start(ok()).await);
    let (hedger, result) = hedged(&[&a, &b], 2).await;
    assert_eq!(served_by(&result), "b");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (_, _, _, average) = hedger.get_latency_stats("a").unwrap();
    assert!(average >= 200, "the slow answer was not recorded");

    // This provider hangs, and the timeout is 1 second
    let hanging = Provider::start(Answer::Hang).await;
    let (_, result) = hedged(&[&hanging, &b], 2).await;
    assert_eq!(served_by(&result), "b");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(hanging.requests() > 1, "the timeout should have started a health check");
}

#[tokio::test]
async fn hedging_asks_the_fastest_provider_first_and_replaces_failed_ones() {
    let (a, b) = (Provider::start(Answer::Slow(80)).await, Provider::start(Answer::Slow(5)).await);
    let manager_ab = manager(&[&a, &b]);
    manager_ab.update_hedge_config(HedgeConfig { enabled: true, ..HedgeConfig::default() });
    for upstream in &*manager_ab.get_all_upstreams() {
        assert!(upstream.health_check().await);
    }
    let before = a.requests();
    assert_eq!(served_by(&manager_ab.send_request_auto(&call()).await), "b");
    assert_eq!(a.requests(), before, "the slower provider should not have been asked");

    // Nothing is known about the latency yet
    let (a, b) = (Provider::start(Answer::Status(503)).await, Provider::start(ok()).await);
    let manager_ab = manager(&[&a, &b]);
    manager_ab.update_hedge_config(HedgeConfig { enabled: true, ..HedgeConfig::default() });
    assert_eq!(served_by(&manager_ab.send_request_auto(&call()).await), "b");
}

/// Checks that the metrics of this process contain this line.
fn assert_metric(line: &str) {
    let output = MetricsCollector::new().unwrap().get_prometheus_metrics();
    assert!(output.lines().any(|l| l == line), "{line} is missing in:\n{output}");
}

#[tokio::test]
async fn errors_are_counted_for_the_provider_that_caused_them() {
    let _metrics = MetricsCollector::new().unwrap();
    let revert = Answer::RpcError(200, 3, "execution reverted");
    let (a, b) = (Provider::start(Answer::Status(503)).await, Provider::start(revert).await);
    let manager = manager(&[&a, &b]);

    let result = manager.send_request_auto(&call()).await;
    assert!(matches!(result, Err(UpstreamError::RpcError(3, ..))), "{result:?}");
    let upstreams = manager.get_all_upstreams();
    // The revert is an error of the request
    assert_eq!([upstreams[0].failed_requests(), upstreams[1].failed_requests()], [1, 0]);
    let count = |upstream, error| {
        format!(
            r#"rpc_upstream_errors_by_type_total{{upstream="{upstream}",error_type="{error}"}} 1"#
        )
    };
    assert_metric(&count("a", "http_error"));
    assert_metric(&count("b", "rpc_execution_error"));

    // Health checks are no requests of clients
    assert!(!upstreams[0].health_check().await);
    assert_eq!(upstreams[0].failed_requests(), 1);
}

#[tokio::test]
async fn hedged_requests_are_counted() {
    let _metrics = MetricsCollector::new().unwrap();
    let (a, b) = (Provider::start(Answer::Slow(400)).await, Provider::start(ok()).await);

    let (_, result) = hedged(&[&a, &b], 2).await;
    assert_eq!(served_by(&result), "b");
    assert_metric(r#"rpc_hedged_requests_total{primary="a",hedged="b"} 1"#);
    assert_metric(r#"rpc_hedge_wins_total{upstream="b",type="hedged"} 1"#);
    assert_metric(r#"rpc_hedge_delay_seconds_count{upstream="a"} 1"#);

    let (_, result) = hedged(&[&a], 2).await;
    assert_eq!(served_by(&result), "a");
    assert_metric(r#"rpc_hedge_skipped_total{reason="single_upstream"} 1"#);
}

#[tokio::test]
async fn weights_decide_between_providers_of_similar_speed() {
    let providers = [Provider::start(ok()).await, Provider::start(ok()).await];
    let manager = manager(&[&providers[0], &providers[1]]);

    for (preferred, other) in [("a", "b"), ("b", "a")] {
        assert_eq!(manager.set_weight(preferred, 1000), Some(1));
        for upstream in manager.get_all_upstreams().iter() {
            assert!(upstream.health_check().await);
        }
        for _ in 0..5 {
            let result = manager.send_request_auto(&call()).await;
            assert_eq!(served_by(&result), preferred, "and not {other}");
        }
        manager.set_weight(preferred, 1);
    }
}

/// A provider that only has blocks up to `height`. It counts the requests for logs.
struct Node {
    provider: Provider,
    height: Arc<AtomicUsize>,
    logs_fail: Arc<AtomicUsize>,
}

impl Node {
    async fn start(height: usize, delay_ms: u64) -> Self {
        let height = Arc::new(AtomicUsize::new(height));
        let logs_fail = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let (head, fail, counter) = (height.clone(), logs_fail.clone(), requests.clone());
        let app = Router::new().route(
            "/",
            post(move |Json(request): Json<Value>| {
                let head = head.load(Ordering::SeqCst);
                let fail = fail.load(Ordering::SeqCst) > 0;
                let counter = Arc::clone(&counter);
                async move {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    let id = request["id"].clone();
                    if request["method"] != "eth_getLogs" {
                        return Json(
                            json!({"jsonrpc": "2.0", "id": id, "result": format!("{head:#x}")}),
                        );
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    if fail {
                        let error = json!({"code": -32603, "message": "Internal error"});
                        return Json(json!({"jsonrpc": "2.0", "id": id, "error": error}));
                    }
                    let block = request["params"][0]["toBlock"].as_str().unwrap();
                    let block = usize::from_str_radix(&block[2..], 16).unwrap();
                    let logs = if block <= head {
                        json!(["a log"])
                    } else {
                        json!([])
                    };
                    Json(json!({"jsonrpc": "2.0", "id": id, "result": logs}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { provider: Provider { url, requests }, height, logs_fail }
    }
}

fn logs_of(block: u64) -> JsonRpcRequest {
    let block = format!("{block:#x}");
    JsonRpcRequest::new(
        "eth_getLogs",
        Some(json!([{"fromBlock": block, "toBlock": block}])),
        json!(7),
    )
}

async fn checked_manager(nodes: &[&Node], hedging: bool) -> UpstreamManager {
    let hedging = HedgeConfig { enabled: hedging, ..HedgeConfig::default() };
    checked_manager_with(nodes, manager_builder().hedge_config(hedging)).await
}

async fn checked_manager_with(nodes: &[&Node], builder: UpstreamManagerBuilder) -> UpstreamManager {
    let manager = builder.chain_state(Arc::new(ChainState::new())).build().unwrap();
    for (node, name) in nodes.iter().zip('a'..) {
        manager.add_upstream(node.provider.config(&name.to_string()));
    }
    for upstream in manager.get_all_upstreams().iter() {
        assert!(upstream.health_check().await);
    }
    manager
}

/// The newest block is above the heights of the last health checks. The fast provider does not
/// have it and would answer with an empty list.
#[tokio::test]
async fn logs_of_the_newest_block_come_from_a_provider_that_has_it() {
    for hedging in [false, true] {
        let (behind, current) = (Node::start(1000, 0).await, Node::start(1000, 30).await);
        let manager = checked_manager(&[&behind, &current], hedging).await;
        current.height.store(1005, Ordering::SeqCst);

        for block in [1005, 1003] {
            let result = manager.send_request_auto(&logs_of(block)).await;
            assert_eq!(served_by(&result), "b");
            assert_eq!(result.unwrap().result, Some(json!(["a log"])));
        }
        assert_eq!(behind.provider.requests(), 0);
    }
}

/// `b` got the block after its last health check, and `c` does not have it yet.
#[tokio::test]
async fn failover_finds_providers_that_have_the_block_by_now() {
    for hedging in [false, true] {
        let (a, b, c) =
            (Node::start(1000, 0).await, Node::start(999, 0).await, Node::start(999, 0).await);
        let manager = checked_manager(&[&a, &b, &c], hedging).await;
        b.height.store(1000, Ordering::SeqCst);
        a.logs_fail.store(1, Ordering::SeqCst);

        assert_eq!(served_by(&manager.send_request_auto(&logs_of(1000)).await), "b");
        assert_eq!((a.provider.requests(), c.provider.requests()), (1, 0));
    }
}

/// The only provider that has the block fails. The others would answer with an empty list, which
/// looks like a block without logs.
#[tokio::test]
async fn logs_of_a_block_that_no_working_provider_has_are_an_error() {
    let consensus = ConsensusConfig {
        enabled: true,
        min_count: 1,
        methods: vec!["eth_getLogs".to_string()],
        ..ConsensusConfig::default()
    };
    let hedging = HedgeConfig { enabled: true, ..HedgeConfig::default() };
    for builder in [
        manager_builder(),
        manager_builder().hedge_config(hedging),
        manager_builder().consensus_config(consensus),
    ] {
        let (ahead, behind) = (Node::start(1005, 0).await, Node::start(1000, 0).await);
        let manager = checked_manager_with(&[&ahead, &behind], builder).await;
        manager.get_scoring_engine().record_block_number("a", 1005).await;

        ahead.logs_fail.store(1, Ordering::SeqCst);
        for _ in 0..2 {
            let result = manager.get_all_upstreams()[0].send_request(&logs_of(1005)).await;
            assert!(result.is_err());
        }
        assert_eq!(breaker_state(&manager, "a").await, CircuitBreakerState::Open);

        match manager.send_request_auto(&logs_of(1005)).await {
            Err(UpstreamError::RpcError(-32000, message, _)) => {
                assert!(message.contains("block 1005 is not available"), "{message}");
            }
            other => panic!("expected an error instead of an empty list, got {other:?}"),
        }
        assert_eq!(behind.provider.requests(), 0);

        // The health checks do this if no working provider has the newest block for a while
        manager.get_scoring_engine().chain_state().force_update_tip_simple(1000).await;
        let result = manager.send_request_auto(&logs_of(1005)).await;
        assert!(matches!(result, Err(UpstreamError::RpcError(-32000, ..))), "{result:?}");
        assert_eq!(behind.provider.requests(), 0);

        // Nobody can have logs of a block that does not exist yet
        let result = manager.send_request_auto(&logs_of(1006)).await.unwrap();
        assert_eq!(result.result, Some(json!([])));

        // The other provider gets the block while the client waits
        let height = Arc::clone(&behind.height);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            height.store(1005, Ordering::SeqCst);
        });
        let result = manager.send_request_auto(&logs_of(1005)).await;
        assert_eq!(served_by(&result), "b");
        assert_eq!(result.unwrap().result, Some(json!(["a log"])));
    }
}

#[tokio::test]
async fn hedging_records_the_outcome_for_the_provider_that_caused_it() {
    let hedging = |manager: &UpstreamManager, delay_ms: u64| {
        manager.update_hedge_config(HedgeConfig {
            enabled: true,
            min_delay_ms: delay_ms,
            max_delay_ms: delay_ms,
            ..HedgeConfig::default()
        });
    };
    let metrics = |manager: &UpstreamManager, name: &str| {
        let metrics = manager.get_scoring_engine().get_metrics(name);
        metrics.unwrap_or_else(|| panic!("nothing was recorded for {name}"))
    };

    // The first one fails, and the backup does not
    let (a, b) = (Provider::start(Answer::Status(503)).await, Provider::start(ok()).await);
    let failing = manager(&[&a, &b]);
    // Longer than the retries, so that the backup is asked because of the failure
    hedging(&failing, 10_000);
    assert_eq!(served_by(&failing.send_request_auto(&call()).await), "b");
    let (error_rate, _, requests, ..) = metrics(&failing, "a");
    assert!(error_rate > 0.99, "{error_rate}");
    assert_eq!(requests, 1);
    let (error_rate, _, requests, ..) = metrics(&failing, "b");
    assert!(error_rate < 0.01, "{error_rate}");
    assert_eq!(requests, 1);

    // The first one is slow, which must not count for the backup
    let (a, b) = (Provider::start(Answer::Slow(700)).await, Provider::start(ok()).await);
    let slow = manager(&[&a, &b]);
    hedging(&slow, 300);
    slow.get_hedge_executor().record_latency("a", 1);
    assert_eq!(served_by(&slow.send_request_auto(&call()).await), "b");
    let latency = metrics(&slow, "b").4.expect("a latency");
    assert!(latency < 250, "{latency} ms include the wait for the first provider");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let latency = metrics(&slow, "a").4.expect("a latency");
    assert!(latency >= 700, "{latency}");
}

#[tokio::test]
async fn scoring_also_uses_providers_without_a_score() {
    let (a, b) = (Provider::start(ok()).await, Provider::start(ok()).await);
    let manager = manager(&[&a, &b]);
    manager.update_scoring_config(ScoringConfig { enabled: true, ..ScoringConfig::default() });
    for _ in 0..10 {
        manager.record_scoring_success("a", 1);
    }
    manager.record_block_number("a", 100).await;
    for _ in 0..50 {
        manager.send_request_auto(&call()).await.unwrap();
    }
    assert!(b.requests() >= 10, "the second provider only got {} requests", b.requests());

    // One that only fails gets no share
    let failing = Provider::start(Answer::Status(503)).await;
    manager.add_upstream(failing.config("failing"));
    manager.record_scoring_error("failing");
    manager.send_request_auto(&call()).await.unwrap();
    assert_eq!(failing.requests(), 0);
}

#[tokio::test]
async fn scoring_prefers_the_fastest_provider_if_none_has_a_score() {
    let (a, b) = (Provider::start(Answer::Slow(100)).await, Provider::start(ok()).await);
    let manager = manager(&[&a, &b]);
    manager.update_scoring_config(ScoringConfig { enabled: true, ..ScoringConfig::default() });
    for upstream in manager.get_all_upstreams().iter() {
        assert!(upstream.health_check().await);
    }
    assert_eq!(served_by(&manager.send_request_auto(&call()).await), "b");
}
