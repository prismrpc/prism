//! Integration tests for sending transactions, counting them, calling contracts, and for fees,
//! storage, proofs and receipts of blocks.

use axum::{http::StatusCode, routing::post, Json, Router};
use prism_core::{
    chain::ChainState,
    types::{JsonRpcRequest, UpstreamConfig},
    upstream::{
        errors::UpstreamError, hedging::HedgeConfig, UpstreamManager, UpstreamManagerBuilder,
    },
};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// The signed example transaction of EIP-155, and its hash.
const TRANSACTION: &str =
    "0xf86c098504a817c800825208943535353535353535353535353535353535353535880de0b6b3a764000080\
     25a028ef61340bd939bc2195fe537567866003e1a15d3c71ff63e1590620aa636276a067cbe9d8997f761aec\
     b703304b3800ccf555c9f3dc64214b297fb1966a3b6d83";
const HASH: &str = "0x33469b22e9f636356c4160a87eb19df52b7412e8eac32a4a55ffe88ea8350788";

/// What a [`Node`] answers to one method.
#[derive(Clone)]
enum Answer {
    Result(Value),
    /// A JSON-RPC error with this code, message and data.
    Error(i32, &'static str, Value),
    /// HTTP 500, which does not tell if the request was processed.
    Broken,
    /// A result after this many milliseconds.
    Slow(u64, Value),
}

/// A provider with a fixed answer for each method. Everything else is unknown (`null`).
struct Node {
    url: String,
    /// The methods of the requests it got.
    requests: Arc<Mutex<Vec<String>>>,
}

impl Node {
    async fn start(answers: &[(&'static str, Answer)]) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (log, answers) = (Arc::clone(&requests), answers.to_vec());
        let app = Router::new().route(
            "/",
            post(move |Json(request): Json<Value>| {
                let method = request["method"].as_str().unwrap().to_string();
                let answer = answers.iter().find(|(name, _)| *name == method);
                let answer = answer.map_or(Answer::Result(Value::Null), |(_, a)| a.clone());
                log.lock().unwrap().push(method);
                async move {
                    let mut body = json!({"jsonrpc": "2.0", "id": request["id"]});
                    match answer {
                        Answer::Result(result) => body["result"] = result,
                        Answer::Slow(ms, result) => {
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                            body["result"] = result;
                        }
                        Answer::Error(code, message, data) => {
                            body["error"] = json!({"code": code, "message": message, "data": data});
                        }
                        Answer::Broken => return (StatusCode::INTERNAL_SERVER_ERROR, Json(body)),
                    }
                    (StatusCode::OK, Json(body))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, requests }
    }

    /// A provider that only answers `eth_sendRawTransaction`.
    async fn sending(answer: Answer) -> Self {
        Self::start(&[("eth_sendRawTransaction", answer)]).await
    }

    /// Returns how often the provider got this method.
    fn count(&self, method: &str) -> usize {
        self.requests.lock().unwrap().iter().filter(|name| *name == method).count()
    }
}

fn refused(message: &'static str) -> Answer {
    Answer::Error(-32000, message, Value::Null)
}

/// Creates a manager with these providers. The first one is preferred.
fn manager(nodes: &[&Node]) -> UpstreamManager {
    manager_with(nodes, UpstreamManagerBuilder::new())
}

fn manager_with(nodes: &[&Node], builder: UpstreamManagerBuilder) -> UpstreamManager {
    let manager = builder
        .chain_state(Arc::new(ChainState::new()))
        .concurrency_limit(100)
        .build()
        .unwrap();
    for (node, name) in nodes.iter().zip('a'..) {
        manager.add_upstream(UpstreamConfig {
            url: node.url.clone(),
            name: Arc::from(name.to_string()),
            chain_id: 1,
            weight: 1,
            timeout_seconds: 5,
            supports_websocket: false,
            ws_url: None,
            circuit_breaker_threshold: 10,
            circuit_breaker_timeout_seconds: 60,
        });
    }
    manager
}

/// Sends the transaction, and returns the hash or the message of the error.
async fn send(manager: &UpstreamManager) -> Result<Value, String> {
    let request =
        JsonRpcRequest::new("eth_sendRawTransaction", Some(json!([TRANSACTION])), json!("id-1"));
    match manager.send_request_auto(&request).await {
        Ok(response) => {
            assert_eq!(*response.id, json!("id-1"));
            Ok(response.result.unwrap())
        }
        Err(UpstreamError::RpcError(_, message, _)) => Err(message),
        Err(e) => Err(e.to_string()),
    }
}

async fn transaction_count(manager: &UpstreamManager, block: &str) -> Value {
    let params = json!(["0x9d8a62f656a8d1615c1294fd71e9cfb3e4855a4f", block]);
    let request = JsonRpcRequest::new("eth_getTransactionCount", Some(params), json!(1));
    manager.send_request_auto(&request).await.unwrap().result.unwrap()
}

#[tokio::test]
async fn transaction_is_sent_to_one_provider_even_with_hedging() {
    let slow = Answer::Slow(400, json!(HASH));
    let (a, b) = (Node::sending(slow.clone()).await, Node::sending(slow).await);
    let hedging =
        HedgeConfig { enabled: true, min_delay_ms: 1, max_delay_ms: 5, ..HedgeConfig::default() };
    let manager = manager_with(&[&a, &b], UpstreamManagerBuilder::new().hedge_config(hedging));

    for _ in 0..3 {
        // Hedging needs to know how fast the providers are
        for name in ["a", "b"] {
            manager.get_hedge_executor().record_latency(name, 1);
        }
        assert_eq!(send(&manager).await, Ok(json!(HASH)));
    }
    assert_eq!(a.count("eth_sendRawTransaction") + b.count("eth_sendRawTransaction"), 3);
}

#[tokio::test]
async fn known_transaction_is_a_success() {
    for message in
        ["already known", "AlreadyKnown", "Known transaction", "ALREADY_EXISTS: already known"]
    {
        let (a, b) = (Node::sending(refused(message)).await, Node::sending(Answer::Broken).await);
        assert_eq!(send(&manager(&[&a, &b])).await, Ok(json!(HASH)), "{message}");
        assert_eq!(b.requests.lock().unwrap().len(), 0);
    }
}

#[tokio::test]
async fn transaction_whose_answer_was_lost_is_a_success() {
    let a = Node::sending(Answer::Broken).await;
    let b = Node::sending(refused("already known")).await;
    assert_eq!(send(&manager(&[&a, &b])).await, Ok(json!(HASH)));
    assert_eq!(b.count("eth_sendRawTransaction"), 1);
}

#[tokio::test]
async fn used_nonce_is_a_success_only_for_the_same_transaction() {
    let too_low = || ("eth_sendRawTransaction", refused("nonce too low: next nonce 10"));
    let a = Node::start(&[too_low()]).await;
    let without = Node::start(&[]).await;
    let found = ("eth_getTransactionByHash", Answer::Result(json!({"hash": HASH})));
    let with = Node::start(&[found]).await;

    // Another transaction used the nonce
    let result = send(&manager(&[&a, &without])).await;
    assert_eq!(result, Err("nonce too low: next nonce 10".to_string()));
    assert_eq!(without.count("eth_getTransactionByHash"), 1);

    // This transaction is in a block already, which only one of the providers knows
    assert_eq!(send(&manager(&[&a, &without, &with])).await, Ok(json!(HASH)));
    assert_eq!(with.count("eth_sendRawTransaction"), 0);
}

#[tokio::test]
async fn accepted_transaction_is_found_if_all_providers_fail() {
    let found = ("eth_getTransactionByHash", Answer::Result(json!({"hash": HASH})));
    let a = Node::start(&[("eth_sendRawTransaction", Answer::Broken), found]).await;
    let b = Node::sending(Answer::Broken).await;
    assert_eq!(send(&manager(&[&a, &b])).await, Ok(json!(HASH)));

    let c = Node::sending(Answer::Broken).await;
    assert!(send(&manager(&[&b, &c])).await.unwrap_err().starts_with("HTTP error"));
}

#[tokio::test]
async fn accepted_transaction_is_found_if_the_answer_is_too_large() {
    let large = ("eth_sendRawTransaction", Answer::Result(json!("x".repeat(1000))));
    let found = ("eth_getTransactionByHash", Answer::Result(json!({"hash": HASH})));
    let limited = || UpstreamManagerBuilder::new().max_response_size(1000);

    let a = Node::start(&[large.clone(), found]).await;
    assert_eq!(send(&manager_with(&[&a], limited())).await, Ok(json!(HASH)));

    let b = Node::start(&[large]).await;
    let error = send(&manager_with(&[&b], limited())).await.unwrap_err();
    assert!(error.starts_with("Response size exceeded"), "{error}");

    // Another provider gets the transaction as well
    let c = Node::sending(Answer::Result(json!(HASH))).await;
    assert_eq!(send(&manager_with(&[&b, &c], limited())).await, Ok(json!(HASH)));
    assert_eq!(c.count("eth_sendRawTransaction"), 1);
}

#[tokio::test]
async fn rejected_transaction_is_not_sent_again() {
    for message in
        ["insufficient funds for gas * price + value", "replacement transaction underpriced"]
    {
        let (a, b) = (Node::sending(refused(message)).await, Node::start(&[]).await);
        assert_eq!(send(&manager(&[&a, &b])).await, Err(message.to_string()));
        assert!(b.requests.lock().unwrap().is_empty(), "{message}");
    }
}

#[tokio::test]
async fn pending_count_is_the_highest_of_all_providers() {
    let count = |answer| [("eth_getTransactionCount", answer)];
    let a = Node::start(&count(Answer::Result(json!("0x9")))).await;
    let b = Node::start(&count(Answer::Slow(100, json!("0x10")))).await;
    let c = Node::start(&count(Answer::Broken)).await;
    let d = Node::start(&count(Answer::Slow(4_000, json!("0xff")))).await;
    let manager = manager(&[&a, &b, &c, &d]);

    let start = Instant::now();
    assert_eq!(transaction_count(&manager, "pending").await, json!("0x10"));
    assert!(start.elapsed() < Duration::from_secs(3), "waited for a slow provider");

    // Other blocks do not depend on pending transactions
    let count_all = || -> usize {
        [&a, &b, &c, &d].iter().map(|node| node.count("eth_getTransactionCount")).sum()
    };
    let before = count_all();
    assert_eq!(transaction_count(&manager, "latest").await, json!("0x9"));
    assert_eq!(count_all(), before + 1);
}

#[tokio::test]
async fn reverts_reach_the_client_with_their_data() {
    for method in ["eth_call", "eth_estimateGas", "eth_createAccessList", "eth_simulateV1"] {
        let data = json!("0x08c379a0");
        let revert = Answer::Error(3, "execution reverted: rate limit", data.clone());
        let (a, b) = (Node::start(&[(method, revert)]).await, Node::start(&[]).await);
        let request = JsonRpcRequest::new(method, Some(json!([{}, "latest"])), json!(1));
        match manager(&[&a, &b]).send_request_auto(&request).await {
            Err(UpstreamError::RpcError(3, message, returned)) => {
                assert_eq!(message, "execution reverted: rate limit");
                assert_eq!(returned, Some(data));
            }
            other => panic!("expected the revert, got {other:?}"),
        }
        assert!(b.requests.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn reverts_inside_of_a_result_are_no_error() {
    let simulated = json!([{
        "number": "0x11",
        "calls": [
            {"status": "0x1", "returnData": "0x", "gasUsed": "0x5208", "logs": []},
            {
                "status": "0x0", "returnData": "0x08c379a0", "gasUsed": "0x5300", "logs": [],
                "error": {"code": 3, "message": "execution reverted", "data": "0x08c379a0"}
            }
        ]
    }]);
    let list = json!({"accessList": [], "error": "execution reverted", "gasUsed": "0x5300"});
    for (method, result) in [("eth_simulateV1", simulated), ("eth_createAccessList", list)] {
        let a = Node::start(&[(method, Answer::Result(result.clone()))]).await;
        let b = Node::start(&[]).await;
        let request = JsonRpcRequest::new(method, Some(json!([{}, "latest"])), json!(1));
        let response = manager(&[&a, &b]).send_request_auto(&request).await.unwrap();
        assert!(response.error.is_none(), "{method}");
        assert_eq!(response.result, Some(result), "{method}");
        assert!(b.requests.lock().unwrap().is_empty(), "{method}");
    }
}

#[tokio::test]
async fn simulations_that_are_not_valid_do_not_count_against_the_provider() {
    let request = JsonRpcRequest::new("eth_simulateV1", Some(json!([{}, "latest"])), json!(1));
    for (code, message) in [
        (-38014, "insufficient funds for gas * price + value: address 0x12"),
        (-38020, "block numbers must be in order: 5 <= 6"),
        (-32603, "max fee per blob gas less than block blob gas fee: address 0x12"),
    ] {
        let invalid = Answer::Error(code, message, Value::Null);
        let a = Node::start(&[("eth_simulateV1", invalid)]).await;
        let b = Node::start(&[]).await;
        let manager = manager(&[&a, &b]);
        match manager.send_request_auto(&request).await {
            Err(UpstreamError::RpcError(returned, text, _)) => {
                assert_eq!((returned, text.as_str()), (code, message));
            }
            other => panic!("expected the original error, got {other:?}"),
        }
        assert!(b.requests.lock().unwrap().is_empty(), "{message}");
        let failures = manager.get_all_upstreams()[0].get_circuit_breaker_failure_count().await;
        assert_eq!(failures, 0, "{message}");
    }
}

#[tokio::test]
async fn next_provider_is_asked_if_one_has_no_answer_about_fees_or_state() {
    let too_old =
        Answer::Error(-32602, "distance to target block exceeds maximum proof window", json!({}));
    let beyond = Answer::Error(-32602, "request beyond head block: requested 5, head 4", json!({}));
    for (method, params, error) in [
        ("eth_maxPriorityFeePerGas", json!([]), Answer::Error(-32601, "not offered", Value::Null)),
        ("eth_feeHistory", json!(["0x1", "latest", [50]]), beyond),
        ("eth_getStorageAt", json!([HASH, "0x0", "latest"]), refused("missing trie node")),
        ("eth_getProof", json!([HASH, [], "0x1"]), too_old),
        ("eth_blobBaseFee", json!([]), Answer::Error(-32601, "not offered", Value::Null)),
        ("eth_createAccessList", json!([{}, "0x1"]), refused("header not found")),
        ("eth_simulateV1", json!([{}]), Answer::Error(-38026, "too many blocks", Value::Null)),
        ("eth_getBlockReceipts", json!([HASH]), refused("pruned history unavailable")),
    ] {
        let a = Node::start(&[(method, error)]).await;
        let b = Node::start(&[(method, Answer::Result(json!("0x1")))]).await;
        let request = JsonRpcRequest::new(method, Some(params), json!(1));
        let response = manager(&[&a, &b]).send_request_auto(&request).await.unwrap();
        assert_eq!(response.result, Some(json!("0x1")), "{method}");
        assert_eq!((a.count(method), b.count(method)), (1, 1), "{method}");
    }
}
