//! Integration tests for consensus queries whose upstreams disagree, fail or do not answer.

use crate::failover_tests::{Answer, Provider};
use prism_core::{
    chain::ChainState,
    metrics::MetricsCollector,
    types::JsonRpcRequest,
    upstream::{
        consensus::{
            ConsensusConfig, ConsensusEngine, ConsensusResult, DisputeBehavior, FailureBehavior,
            LowParticipantsBehavior,
        },
        errors::UpstreamError,
        http_client::HttpClient,
        manager::{CreateUpstreamRequest, UpdateUpstreamRequest},
        scoring::{ScoringConfig, ScoringEngine},
        UpstreamEndpoint, UpstreamManagerBuilder,
    },
};
use serde_json::{json, Value};
use std::{
    io::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const TIP: u64 = 10_000;

/// A block hash that would be 255 as a number.
const HASH: &str = "0x00000000000000000000000000000000000000000000000000000000000000ff";

/// Upstreams named `a`, `b`, `c` and so on, and the engines that query them.
struct Setup {
    engine: ConsensusEngine,
    scoring: Arc<ScoringEngine>,
    providers: Vec<Provider>,
    upstreams: Vec<Arc<UpstreamEndpoint>>,
}

impl Setup {
    async fn new(answers: &[Answer], config: ConsensusConfig) -> Self {
        let http_client = Arc::new(HttpClient::new().unwrap());
        let (mut providers, mut upstreams) = (Vec::new(), Vec::new());
        for (answer, name) in answers.iter().zip('a'..) {
            let provider = Provider::start(answer.clone()).await;
            let config = provider.config(&name.to_string());
            upstreams.push(Arc::new(UpstreamEndpoint::new(config, Arc::clone(&http_client))));
            providers.push(provider);
        }
        let scoring = ScoringConfig { min_samples: 1, ..ScoringConfig::default() };
        Self {
            engine: ConsensusEngine::new(config),
            scoring: Arc::new(ScoringEngine::new(scoring, Arc::new(ChainState::new()))),
            providers,
            upstreams,
        }
    }

    /// Same as [`Self::new`], but the newest block is known.
    async fn at_tip(answers: &[Answer], config: ConsensusConfig) -> Self {
        let setup = Self::new(answers, config).await;
        let _ = setup.scoring.chain_state().update_tip_simple(TIP).await;
        setup
    }

    /// Returns how many requests each upstream got.
    fn requests(&self) -> Vec<usize> {
        self.providers.iter().map(Provider::requests).collect()
    }

    async fn query(&self, request: JsonRpcRequest) -> Result<ConsensusResult, UpstreamError> {
        self.engine
            .execute_consensus(Arc::new(request), self.upstreams.clone(), &self.scoring)
            .await
    }

    /// Returns whether the last of three upstreams is penalized if only its answer differs.
    async fn is_penalized(request: &JsonRpcRequest, majority: &Value, minority: &Value) -> bool {
        let answers = answers(&[majority.clone(), majority.clone(), minority.clone()]);
        let setup = Self::at_tip(&answers, config()).await;
        setup.query(request.clone()).await.expect("two upstreams agree");
        setup.error_rate("c") > 0.0
    }

    fn error_rate(&self, name: &str) -> f64 {
        self.scoring.get_metrics(name).map_or(0.0, |(error_rate, ..)| error_rate)
    }
}

/// Four upstreams are asked, and two have to agree.
fn config() -> ConsensusConfig {
    ConsensusConfig {
        enabled: true,
        max_count: 4,
        min_count: 2,
        timeout_seconds: 5,
        ..ConsensusConfig::default()
    }
}

/// Chooses the answer of the upstream with the highest block without a consensus.
fn prefer_leader() -> ConsensusConfig {
    ConsensusConfig { dispute_behavior: DisputeBehavior::PreferBlockHeadLeader, ..config() }
}

fn receipt() -> JsonRpcRequest {
    JsonRpcRequest::new("eth_getTransactionReceipt", Some(json!(["0x12"])), json!(1))
}

/// A request that upstreams have to answer within one second.
fn call() -> JsonRpcRequest {
    JsonRpcRequest::new("eth_call", Some(json!([{}, "latest"])), json!(1))
}

fn answers(results: &[Value]) -> Vec<Answer> {
    results.iter().cloned().map(Answer::Result).collect()
}

#[tokio::test]
async fn an_upstream_that_hangs_does_not_block_the_consensus() {
    let good = Answer::Result(json!("0x1"));
    let setup = Setup::new(&[good.clone(), Answer::Hang, good], config()).await;

    let start = Instant::now();
    let result = setup.query(call()).await.expect("two upstreams agree");
    assert!(start.elapsed() < Duration::from_millis(950), "took {:?}", start.elapsed());
    assert!(result.consensus_achieved);
    assert_eq!(result.agreement_count, 2);
    assert!(result.disagreeing_upstreams.is_empty());

    // The query goes on in the background, so the failure is still noticed
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!((setup.error_rate("b") - 1.0).abs() < f64::EPSILON);
    assert!(setup.error_rate("a").abs() < f64::EPSILON);
}

#[tokio::test]
async fn slow_answers_are_awaited_while_they_can_decide() {
    let good = Answer::Result(json!("0x1"));
    let setup =
        Setup::new(&[good, Answer::Result(json!("0x2")), Answer::Slow(700)], config()).await;

    let result = setup.query(call()).await.expect("two upstreams agree");
    assert!(result.consensus_achieved);
    assert_eq!(result.disagreeing_upstreams, [Arc::from("b")]);
}

#[tokio::test]
async fn it_is_a_timeout_if_nobody_answers() {
    let config = ConsensusConfig { timeout_seconds: 1, ..config() };
    let setup = Setup::new(&[Answer::Hang, Answer::Hang], config).await;
    let block = JsonRpcRequest::new("eth_getBlockByNumber", Some(json!(["0x1", false])), json!(1));
    assert!(matches!(setup.query(block).await, Err(UpstreamError::Timeout)));
}

#[tokio::test]
async fn the_upstream_with_the_highest_block_wins_a_dispute() {
    for [first, second] in [["a", "b"], ["b", "a"]] {
        // `a` has the receipt and `b` does not
        let setup = Setup::new(&answers(&[json!({"status": "0x1"}), Value::Null]), config()).await;
        setup.scoring.record_block_number(first, 100).await;
        setup.scoring.record_block_number(second, 90).await;

        for _ in 0..20 {
            let result = setup.query(receipt()).await.expect("answer of the leader");
            assert!(!result.consensus_achieved);
            assert_eq!(result.metadata.response_groups[0].upstreams, [Arc::from(first)]);
            assert_eq!(result.response.result.is_some_and(|r| r.is_object()), first == "a");
        }
    }
}

#[tokio::test]
async fn data_wins_a_dispute_between_equal_upstreams() {
    let setup = Setup::new(&answers(&[Value::Null, json!({"status": "0x1"})]), config()).await;
    for _ in 0..20 {
        let result = setup.query(receipt()).await.expect("any answer");
        assert_eq!(result.response.result, Some(json!({"status": "0x1"})));
    }
}

#[tokio::test]
async fn the_upstream_with_the_highest_score_wins_a_dispute() {
    let config =
        ConsensusConfig { dispute_behavior: DisputeBehavior::PreferHighestScore, ..config() };
    let setup = Setup::new(&answers(&[json!("0x1"), json!("0x2")]), config).await;
    for name in ["a", "b"] {
        setup.scoring.record_block_number(name, 100).await;
    }
    for _ in 0..50 {
        setup.scoring.record_error("a");
        setup.scoring.record_success("b", 5);
    }
    let result = setup.query(receipt()).await.expect("answer with the highest score");
    assert_eq!(result.response.result, Some(json!("0x2")));
}

#[tokio::test]
async fn two_equal_groups_are_no_consensus() {
    let split = answers(&[json!("0x1"), json!("0x2"), json!("0x1"), json!("0x2")]);

    let setup = Setup::new(&split, prefer_leader()).await;
    setup.scoring.record_block_number("d", 100).await;
    let result = setup.query(receipt()).await.expect("answer of the leader");
    assert!(!result.consensus_achieved);
    assert_eq!(result.agreement_count, 2);
    assert_eq!(result.response.result, Some(json!("0x2")));

    let config = ConsensusConfig { dispute_behavior: DisputeBehavior::ReturnError, ..config() };
    let setup = Setup::new(&split, config).await;
    assert!(matches!(setup.query(receipt()).await, Err(UpstreamError::ConsensusFailure(_))));
}

#[tokio::test]
async fn nobody_is_penalized_without_a_quorum() {
    let config = ConsensusConfig { dispute_threshold: Some(2), ..prefer_leader() };
    let setup = Setup::new(&answers(&[json!("0x1"), json!("0x2")]), config).await;
    for _ in 0..5 {
        let result = setup.query(receipt()).await.expect("any answer");
        // An upstream in sit-out would not be asked
        assert_eq!(result.total_queried, 2);
    }
    assert!(setup.error_rate("a").abs() < f64::EPSILON);
    assert!(setup.error_rate("b").abs() < f64::EPSILON);
}

#[tokio::test]
async fn a_minority_is_penalized() {
    let answers = answers(&[json!("0x1"), json!("0x1"), json!("0x2")]);
    let setup = Setup::new(&answers, config()).await;
    setup.query(receipt()).await.expect("two upstreams agree");
    assert!(setup.error_rate("c") > 0.0);
    assert!(setup.error_rate("a").abs() < f64::EPSILON);

    let without_penalty = ConsensusConfig { disagreement_penalty: 0.0, ..config() };
    let setup = Setup::new(&answers, without_penalty).await;
    setup.query(receipt()).await.expect("two upstreams agree");
    assert!(setup.error_rate("c").abs() < f64::EPSILON);

    // Correct upstreams see a new block at different times
    let latest =
        JsonRpcRequest::new("eth_getBlockByNumber", Some(json!(["latest", false])), json!(1));
    let setup = Setup::new(&answers, config()).await;
    setup.query(latest).await.expect("two upstreams agree");
    assert!(setup.error_rate("c").abs() < f64::EPSILON);
}

/// Correct upstreams get new blocks, transactions and receipts at different times.
#[tokio::test]
async fn nobody_is_penalized_for_not_having_new_data_yet() {
    let block = |number: u64| {
        let params = json!([format!("{number:#x}"), false]);
        let data = json!({"number": format!("{number:#x}"), "hash": "0x1"});
        (JsonRpcRequest::new("eth_getBlockByNumber", Some(params), json!(1)), data)
    };
    let mined = |number: u64| json!({"blockNumber": format!("{number:#x}"), "hash": "0x12"});
    let transaction =
        JsonRpcRequest::new("eth_getTransactionByHash", Some(json!(["0x12"])), json!(1));
    let pending = json!({"blockNumber": null, "hash": "0x12"});

    for (number, penalized) in [(TIP + 1, false), (TIP, false), (TIP - 64, false), (100, true)] {
        let (request, data) = block(number);
        for (request, data) in [(&request, &data), (&receipt(), &mined(number))] {
            // Either most upstreams have it already, or only one
            for (majority, minority) in [(data, &Value::Null), (&Value::Null, data)] {
                assert_eq!(
                    Setup::is_penalized(request, majority, minority).await,
                    penalized,
                    "{} {number}: {majority}, {minority}",
                    request.method
                );
            }
        }
        for (majority, minority) in [(&mined(number), &pending), (&pending, &mined(number))] {
            assert_eq!(
                Setup::is_penalized(&transaction, majority, minority).await,
                penalized,
                "{number}: {majority}, {minority}"
            );
        }
    }
    assert!(!Setup::is_penalized(&transaction, &pending, &Value::Null).await);

    // The hash of a block does not show how old it is, but its receipts do
    let receipts = JsonRpcRequest::new("eth_getBlockReceipts", Some(json!([HASH])), json!(1));
    for (number, penalized) in [(TIP, false), (100, true)] {
        let list = json!([mined(number), mined(number)]);
        assert_eq!(
            Setup::is_penalized(&receipts, &list, &Value::Null).await,
            penalized,
            "receipts of block {number}"
        );
    }

    // Different data is not a matter of time
    let (request, data) = block(TIP - 13);
    let other = json!({"number": data["number"], "hash": "0x2"});
    assert!(Setup::is_penalized(&request, &data, &other).await);
}

#[tokio::test]
async fn nobody_is_penalized_if_the_requested_block_moves() {
    for (method, params, moves) in [
        ("eth_blockNumber", json!([]), true),
        ("eth_getBlockByNumber", json!(["pending", false]), true),
        ("eth_getBlockByNumber", json!(["finalized", false]), true),
        ("eth_getBlockByNumber", json!(["earliest", false]), false),
        ("eth_getBlockByNumber", json!(["0x10", false]), false),
        ("eth_getBalance", json!(["0x1", "latest"]), true),
        ("eth_getBalance", json!(["0x1"]), true),
        ("eth_getBalance", json!(["0x1", "0x10"]), false),
        ("eth_getCode", json!(["0x1", "safe"]), true),
        ("eth_getStorageAt", json!(["0x1", "0x0", "latest"]), true),
        ("eth_getStorageAt", json!(["0x1", "0x0"]), true),
        ("eth_getStorageAt", json!(["0x1", "0x0", "0x10"]), false),
        ("eth_getStorageAt", json!(["0x1", "0x0", {"blockNumber": "latest"}]), true),
        ("eth_getStorageAt", json!(["0x1", "0x0", {"blockNumber": "0x10"}]), false),
        ("eth_getStorageAt", json!(["0x1", "0x0", {"blockHash": HASH}]), false),
        ("eth_getProof", json!(["0x1", ["0x0"], "latest"]), true),
        ("eth_getProof", json!(["0x1", ["0x0"]]), true),
        ("eth_getProof", json!(["0x1", ["0x0"], "0x10"]), false),
        ("eth_getBlockReceipts", json!(["latest"]), true),
        ("eth_getBlockReceipts", json!(["0x10"]), false),
        ("eth_getBlockReceipts", json!([HASH]), false),
        ("eth_getBlockReceipts", json!([{"blockHash": HASH}]), false),
        ("eth_getLogs", json!([{"fromBlock": "0x1", "toBlock": "latest"}]), true),
        ("eth_getLogs", json!([{"fromBlock": "0x1"}]), true),
        ("eth_getLogs", json!([{"fromBlock": "0x1", "toBlock": "0x10"}]), false),
        ("eth_getLogs", json!([{"blockHash": HASH}]), false),
    ] {
        let request = JsonRpcRequest::new(method, Some(params.clone()), json!(1));
        let penalized = Setup::is_penalized(&request, &json!("0x1"), &json!("0x2")).await;
        assert_eq!(penalized, !moves, "{method} {params}");
    }
}

#[tokio::test]
async fn nobody_is_penalized_for_another_estimate() {
    for (method, params) in [
        ("eth_estimateGas", json!([{}, "0x10"])),
        ("eth_gasPrice", json!([])),
        ("eth_maxPriorityFeePerGas", json!([])),
        ("eth_feeHistory", json!(["0x1", "0x10", [50]])),
        ("eth_blobBaseFee", json!([])),
        ("eth_createAccessList", json!([{}, "0x10"])),
        ("eth_simulateV1", json!([{"blockStateCalls": [{}]}, "0x10"])),
    ] {
        let request = JsonRpcRequest::new(method, Some(params), json!(1));
        let penalized = Setup::is_penalized(&request, &json!("0x1"), &json!("0x2")).await;
        assert!(!penalized, "{method}");
    }
}

#[tokio::test]
async fn clients_get_the_original_error_if_the_request_is_rejected() {
    const MESSAGE: &str = "query returned more than 10000 results";
    let logs = JsonRpcRequest::new("eth_getLogs", Some(json!([{}])), json!(1));

    for failure_behavior in [FailureBehavior::AcceptAnyValid, FailureBehavior::ReturnError] {
        let config = ConsensusConfig { failure_behavior, ..config() };
        let answers = [
            Answer::RpcError(200, -32000, "something else"),
            Answer::RpcError(200, -32005, MESSAGE),
            Answer::RpcError(200, -32005, MESSAGE),
        ];
        let setup = Setup::new(&answers, config).await;
        match setup.query(logs.clone()).await {
            Err(UpstreamError::RpcError(-32005, message, _)) => assert_eq!(message, MESSAGE),
            other => panic!("expected the original error, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn failure_behavior_decides_if_failures_matter() {
    let answers = [
        Answer::Result(json!("0x1")),
        Answer::Result(json!("0x2")),
        Answer::Status(401),
        Answer::Status(401),
    ];
    let query = |failure_behavior| {
        let config = ConsensusConfig { failure_behavior, ..prefer_leader() };
        let answers = answers.clone();
        async move {
            let setup = Setup::new(&answers, config).await;
            setup.scoring.record_block_number("a", 100).await;
            setup.scoring.record_block_number("b", 100).await;
            for _ in 0..50 {
                setup.scoring.record_error("a");
                setup.scoring.record_success("b", 5);
            }
            setup.query(receipt()).await.map(|result| result.response.result)
        }
    };

    assert_eq!(query(FailureBehavior::AcceptAnyValid).await.unwrap(), Some(json!("0x1")));
    assert_eq!(query(FailureBehavior::UseHighestScore).await.unwrap(), Some(json!("0x2")));
    assert!(matches!(
        query(FailureBehavior::ReturnError).await,
        Err(UpstreamError::ConsensusFailure(_))
    ));
}

#[tokio::test]
async fn failed_upstreams_are_still_no_answer() {
    let setup = Setup::new(&[Answer::Status(401), Answer::Status(401)], config()).await;
    assert!(matches!(setup.query(receipt()).await, Err(UpstreamError::NoHealthyUpstreams)));
    assert!(setup.error_rate("a") > 0.0);
}

#[tokio::test]
async fn the_response_names_an_upstream_that_gave_it() {
    let manager = UpstreamManagerBuilder::new()
        .chain_state(Arc::new(ChainState::new()))
        .concurrency_limit(100)
        .consensus_config(config())
        .build()
        .unwrap();
    for (result, name) in [json!("0x1"), json!("0x2"), json!("0x2")].into_iter().zip('a'..) {
        let provider = Provider::start(Answer::Result(result)).await;
        manager.add_upstream(provider.config(&name.to_string()));
    }
    let response = manager.send_request_auto(&receipt()).await.expect("two upstreams agree");
    assert_eq!(response.result, Some(json!("0x2")));
    assert_eq!(response.serving_upstream.as_deref(), Some("b"));
}

fn block(number: u64) -> JsonRpcRequest {
    let params = json!([format!("{number:#x}"), false]);
    JsonRpcRequest::new("eth_getBlockByNumber", Some(params), json!(1))
}

fn logs() -> JsonRpcRequest {
    let filter = json!([{"fromBlock": "0x1", "toBlock": "0x10"}]);
    JsonRpcRequest::new("eth_getLogs", Some(filter), json!(1))
}

/// Client software and providers differ in these, although the data is the same.
#[tokio::test]
async fn harmless_differences_are_no_disagreement() {
    let by_hash = |method: &str| JsonRpcRequest::new(method, Some(json!([HASH, true])), json!(1));
    let log = || json!({"address": "0xAbCd", "data": "0x1"});
    let log_with_time = || json!({"address": "0xabcd", "data": "0x1", "blockTimestamp": "0x5"});
    let (transaction, other_transaction) = (
        json!({"v": "0x1", "to": null, "input": "0x"}),
        json!({"v": "0x1", "yParity": "0x1", "blockTimestamp": "0x5", "input": "0x"}),
    );
    for (request, one, other) in [
        (logs(), json!([log()]), json!([log_with_time()])),
        (receipt(), json!({"logs": [log()]}), json!({"logs": [log_with_time()], "root": null})),
        (
            by_hash("eth_getBlockReceipts"),
            json!([{"logs": [log()]}]),
            json!([{"logs": [log_with_time()]}]),
        ),
        (by_hash("eth_getTransactionByHash"), transaction.clone(), other_transaction.clone()),
        (
            block(100),
            json!({"hash": "0xAB", "transactions": [transaction.clone()]}),
            json!({
                "hash": "0xab", "totalDifficulty": "0x1", "transactions": [other_transaction]
            }),
        ),
        (
            by_hash("eth_getBlockByHash"),
            json!({"hash": "0xab", "transactions": [HASH]}),
            json!({"hash": "0xab", "totalDifficulty": "0x1", "transactions": [HASH]}),
        ),
        (
            JsonRpcRequest::new("eth_getProof", Some(json!(["0x1", [], "0x10"])), json!(1)),
            json!({"balance": "0x0"}),
            json!({"balance": "0x0", "codeHash": null}),
        ),
    ] {
        let setup = Setup::at_tip(&answers(&[one.clone(), other.clone(), one]), config()).await;
        let result = setup.query(request.clone()).await.expect("all agree");
        assert_eq!(result.agreement_count, 3, "{} {other}", request.method);
        assert!(setup.error_rate("b").abs() < f64::EPSILON);
    }
}

#[tokio::test]
async fn configured_fields_are_ignored_as_well() {
    let ignore_fields = [("eth_getLogs".to_string(), vec!["*.extra".to_string()])].into();
    let config = ConsensusConfig { ignore_fields, ..config() };
    let one = json!([{"data": "0x1", "extra": 1}]);
    let other = json!([{"data": "0x1", "extra": 2, "blockTimestamp": "0x5"}]);
    let setup = Setup::at_tip(&answers(&[one, other]), config).await;
    let result = setup.query(logs()).await.expect("both agree");
    assert!(result.consensus_achieved);
}

/// A call at a block that does not change.
fn call_at_fixed_block() -> JsonRpcRequest {
    JsonRpcRequest::new("eth_call", Some(json!([{}, "0x10"])), json!(1))
}

fn refusal() -> Answer {
    Answer::RpcError(200, -32000, "missing trie node")
}

fn revert() -> Answer {
    Answer::RpcError(200, 3, "execution reverted: not the owner")
}

#[tokio::test]
async fn upstreams_that_agree_on_a_revert_win_against_a_result() {
    let result = Answer::Result(json!("0x01"));
    let data = json!("0x08c379a0AB");
    let errors = |first: Value, second: Value| [Answer::Error(first), Answer::Error(second)];
    for [first, second] in [
        [revert(), Answer::RpcError(200, -32000, "execution reverted")],
        errors(
            json!({"code": 3, "message": "execution reverted: a", "data": data}),
            json!({"code": -32000, "message": "VM error: revert", "data": "0x08c379a0ab"}),
        ),
        errors(
            json!({"code": 3, "message": "execution reverted", "data": "0x"}),
            json!({"code": 3, "message": "reverted"}),
        ),
    ] {
        for dispute_behavior in [
            DisputeBehavior::default(),
            DisputeBehavior::ReturnError,
            DisputeBehavior::AcceptAnyValid,
        ] {
            let answers = [result.clone(), first.clone(), second.clone()];
            let config = ConsensusConfig { dispute_behavior, ..config() };
            let setup = Setup::at_tip(&answers, config).await;
            match setup.query(call_at_fixed_block()).await {
                Err(UpstreamError::RpcError(_, message, _)) => {
                    assert!(message.contains("revert"), "{message}");
                }
                other => panic!("expected the revert, got {other:?}"),
            }
            assert!(setup.error_rate("a") > 0.0, "the result contradicts two upstreams");
            assert!(setup.error_rate("b").abs() < f64::EPSILON);
        }
    }
}

#[tokio::test]
async fn refusals_are_no_answer() {
    let answers = [refusal(), refusal(), Answer::Result(json!("0x01"))];
    let setup = Setup::at_tip(&answers, config()).await;
    let result = setup.query(call_at_fixed_block()).await.expect("the only answer");
    assert_eq!(result.response.result, Some(json!("0x01")));
    assert_eq!(result.total_queried, 1);
}

#[tokio::test]
async fn upstreams_are_not_penalized_for_their_errors() {
    let result = Answer::Result(json!("0x01"));
    let setup = Setup::at_tip(&[result.clone(), result.clone(), revert()], config()).await;
    let answer = setup.query(call_at_fixed_block()).await.expect("two upstreams agree");
    assert!(answer.consensus_achieved);
    assert!(setup.error_rate("c").abs() < f64::EPSILON);

    // Providers limit the gas of a call in their own way, so the result is not wrong
    let out_of_gas = Answer::RpcError(200, -32000, "out of gas");
    let setup = Setup::at_tip(&[out_of_gas.clone(), out_of_gas, result], config()).await;
    let answer = setup.query(call_at_fixed_block()).await;
    assert!(matches!(answer, Err(UpstreamError::RpcError(-32000, ..))), "{answer:?}");
    assert!(setup.error_rate("c").abs() < f64::EPSILON);
}

#[tokio::test]
async fn an_agreed_revert_does_not_wait_for_the_others() {
    let setup = Setup::at_tip(&[revert(), revert(), Answer::Hang], config()).await;
    let start = Instant::now();
    assert!(matches!(setup.query(call()).await, Err(UpstreamError::RpcError(3, ..))));
    assert!(start.elapsed() < Duration::from_millis(950), "took {:?}", start.elapsed());
}

/// Asks as many upstreams at first as have to agree. The others are only asked if necessary.
fn two_at_first() -> ConsensusConfig {
    ConsensusConfig { max_count: 2, ..config() }
}

#[tokio::test]
async fn upstreams_that_fail_or_refuse_are_replaced() {
    let good = Answer::Result(json!("0x1"));
    for failure in [refusal(), Answer::Status(401), Answer::RpcError(200, -32005, "rate limit")] {
        let answers = [failure.clone(), failure, good.clone(), good.clone(), good.clone()];
        let config = ConsensusConfig { max_count: 3, ..config() };
        let setup = Setup::at_tip(&answers, config).await;
        let result = setup.query(receipt()).await.expect("two upstreams agree");
        assert!(result.consensus_achieved);
        assert_eq!(result.response.result, Some(json!("0x1")));
        assert!(setup.requests()[2..4].iter().all(|requests| *requests == 1));
    }
}

#[tokio::test]
async fn others_are_asked_if_there_is_no_agreement() {
    for (values, asked) in [
        (["0x1", "0x2", "0x1", "0x1"], [1, 1, 1, 0]),
        (["0x1", "0x2", "0x3", "0x3"], [1, 1, 1, 1]),
        (["0x1", "0x1", "0x2", "0x2"], [1, 1, 0, 0]),
    ] {
        let answers = answers(&values.map(|value| json!(value)));
        let setup = Setup::at_tip(&answers, two_at_first()).await;
        let result = setup.query(receipt()).await.expect("two upstreams agree");
        assert!(result.consensus_achieved, "{values:?}");
        assert_eq!(result.agreement_count, 2, "{values:?}");
        assert_eq!(setup.requests(), asked, "{values:?}");
    }

    // As many as are missing are asked at once
    let config = ConsensusConfig { max_count: 3, min_count: 3, ..config() };
    let values = ["0x1", "0x2", "0x3", "0x1", "0x1", "0x1"];
    let setup = Setup::at_tip(&answers(&values.map(|value| json!(value))), config).await;
    let result = setup.query(receipt()).await.expect("three upstreams agree");
    assert_eq!(result.agreement_count, 3);
    assert_eq!(setup.requests(), [1, 1, 1, 1, 1, 0]);
}

#[tokio::test]
async fn others_are_not_asked_if_that_does_not_help() {
    let one = || Answer::Result(json!("0x1"));
    let two = || Answer::Result(json!("0x2"));
    let gas_price = || JsonRpcRequest::new("eth_gasPrice", Some(json!([])), json!(1));
    let invalid = || Answer::RpcError(200, -32602, "invalid argument");
    let strict =
        || ConsensusConfig { failure_behavior: FailureBehavior::ReturnError, ..two_at_first() };
    for (what, request, answers, config, asked) in [
        ("estimates always differ", gas_price(), [one(), two(), one()], two_at_first(), [1, 1, 0]),
        ("a failure is replaced", gas_price(), [one(), refusal(), one()], two_at_first(), [1; 3]),
        ("invalid", receipt(), [invalid(), invalid(), one()], two_at_first(), [1, 1, 0]),
        ("a failure is final", receipt(), [one(), refusal(), one()], strict(), [1, 1, 0]),
        ("strict", receipt(), [one(), two(), one()], strict(), [1, 1, 0]),
    ] {
        let setup = Setup::at_tip(&answers, config).await;
        let _ = setup.query(request).await;
        assert_eq!(setup.requests(), asked, "{what}");
    }
}

#[tokio::test]
async fn upstreams_are_asked_in_the_order_of_their_score() {
    for (enabled, asked) in [(false, [1, 1, 0, 0]), (true, [0, 0, 1, 1])] {
        let setup = Setup::at_tip(&vec![Answer::Result(json!("0x1")); 4], two_at_first()).await;
        // Nothing is known about `d`, which has to be asked to get a score
        for (name, errors) in [("a", 20), ("b", 10), ("c", 0)] {
            setup.scoring.record_block_number(name, TIP).await;
            for _ in 0..errors {
                setup.scoring.record_error(name);
            }
            for _ in errors..50 {
                setup.scoring.record_success(name, 5);
            }
        }
        let scoring = ScoringConfig { enabled, ..setup.scoring.get_config() };
        setup.scoring.update_config(scoring);
        setup.query(receipt()).await.expect("all agree");
        assert_eq!(setup.requests(), asked, "scoring: {enabled}");
    }
}

#[tokio::test]
async fn contradicting_answers_are_rejected() {
    let receipt_in = |number: u64| json!({"blockNumber": format!("{number:#x}")});
    let request = |method: &str, params: Value| JsonRpcRequest::new(method, Some(params), json!(1));
    let recent = receipt_in(TIP);
    for (request, results, is_rejected) in [
        (receipt(), vec![json!({"status": "0x1"}), json!({"status": "0x0"})], true),
        (receipt(), vec![receipt_in(100), Value::Null], true),
        (logs(), vec![json!([{"data": "0x1"}]), json!([])], true),
        (block(100), vec![json!({"hash": "0x1"}), Value::Null], true),
        (block(TIP), vec![json!({"hash": "0x1"}), json!({"hash": "0x2"})], true),
        (request("eth_getBalance", json!(["0x1", "0x10"])), vec![json!("0x1"), json!("0x2")], true),
        // The other two receipts contradict each other, whether the third one is missing or not
        (receipt(), vec![recent.clone(), Value::Null, json!({"status": "0x0"})], true),
        // One of the upstreams may just not have the newest data yet
        (receipt(), vec![recent, Value::Null], false),
        (block(TIP), vec![json!({"hash": "0x1"}), Value::Null], false),
        (block(TIP + 1), vec![json!({"hash": "0x1"}), json!({"hash": "0x2"})], false),
        (
            request("eth_getBalance", json!(["0x1", "latest"])),
            vec![json!("0x1"), json!("0x2")],
            false,
        ),
        // Each upstream calculates these in its own way
        (request("eth_estimateGas", json!([{}, "0x10"])), vec![json!("0x1"), json!("0x2")], false),
        // There is nothing that contradicts a single answer
        (receipt(), vec![json!({"status": "0x1"})], false),
    ] {
        let setup = Setup::at_tip(&answers(&results), config()).await;
        let result = setup.query(request.clone()).await;
        let what = format!("{} {results:?}: {result:?}", request.method);
        if is_rejected {
            assert!(matches!(result, Err(UpstreamError::ConsensusFailure(_))), "{what}");
        } else {
            assert!(!result.expect(&what).consensus_achieved);
        }
        for name in ["a", "b", "c"] {
            assert!(setup.error_rate(name).abs() < f64::EPSILON, "{name} is penalized: {what}");
        }
    }
}

/// A failed upstream does not make a conflict between the others harmless.
#[tokio::test]
async fn contradicting_answers_are_rejected_whatever_applies_to_failures() {
    let answers = [Answer::Result(json!("0x1")), Answer::Result(json!("0x2")), Answer::Status(401)];
    let config = ConsensusConfig { failure_behavior: FailureBehavior::UseHighestScore, ..config() };
    let setup = Setup::at_tip(&answers, config).await;
    assert!(matches!(setup.query(receipt()).await, Err(UpstreamError::ConsensusFailure(_))));
}

#[tokio::test]
async fn all_attempts_share_one_deadline() {
    let answers =
        [Answer::Result(json!("0x1")), Answer::Result(json!("0x2")), Answer::Hang, Answer::Hang];
    let config = ConsensusConfig { timeout_seconds: 1, ..two_at_first() };
    let setup = Setup::at_tip(&answers, config).await;
    let start = Instant::now();
    assert!(matches!(setup.query(receipt()).await, Err(UpstreamError::ConsensusFailure(_))));
    assert!(start.elapsed() < Duration::from_millis(1500), "took {:?}", start.elapsed());
    assert_eq!(setup.requests(), [1, 1, 1, 1]);
}

/// Some requests may take longer than the timeout of consensus, so that they do not fail before.
#[tokio::test]
async fn upstreams_that_hang_are_replaced_before_the_timeout() {
    let good = Answer::Result(json!("0x1"));
    let answers = [good.clone(), Answer::Hang, good.clone(), good];
    let config = ConsensusConfig { timeout_seconds: 2, ..two_at_first() };
    let setup = Setup::at_tip(&answers, config).await;
    let logs = JsonRpcRequest::new(
        "eth_getLogs",
        Some(json!([{"fromBlock": "0x1", "toBlock": "0x1"}])),
        json!(1),
    );
    let start = Instant::now();
    let result = setup.query(logs).await.expect("two upstreams agree");
    assert!(result.consensus_achieved);
    assert!(start.elapsed() < Duration::from_millis(1500), "took {:?}", start.elapsed());
    assert_eq!(setup.requests(), [1, 1, 1, 0], "one for each that hangs");
}

/// A client can send such requests at will.
#[tokio::test]
async fn a_request_that_everyone_refuses_is_not_sent_to_all_upstreams() {
    let setup = Setup::at_tip(&vec![refusal(); 7], two_at_first()).await;
    assert!(matches!(setup.query(receipt()).await, Err(UpstreamError::RpcError(..))));
    assert_eq!(setup.requests(), [1, 1, 1, 1, 0, 0, 0]);
}

#[tokio::test]
async fn different_errors_are_no_agreement() {
    let result = || Answer::Result(json!("0x01"));
    let with_data = |data: &str| {
        Answer::Error(json!({"code": 3, "message": "execution reverted", "data": data}))
    };
    let out_of_gas = || Answer::RpcError(200, -32000, "out of gas");
    for answers in [
        vec![result(), revert()],
        vec![result(), result(), revert(), revert()],
        vec![result(), revert(), out_of_gas()],
        vec![result(), with_data("0x01"), with_data("0x02")],
    ] {
        let setup = Setup::at_tip(&answers, config()).await;
        let outcome = setup.query(call_at_fixed_block()).await;
        assert!(matches!(outcome, Err(UpstreamError::ConsensusFailure(_))), "{outcome:?}");

        // The other strategies choose one of the results
        let dispute_behavior = DisputeBehavior::AcceptAnyValid;
        let setup = Setup::at_tip(&answers, ConsensusConfig { dispute_behavior, ..config() });
        let outcome = setup.await.query(call_at_fixed_block()).await.expect("a result");
        assert_eq!(outcome.response.result, Some(json!("0x01")));
        assert!(!outcome.consensus_achieved);
    }
}

/// Keeps what is logged.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(text)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// Keeps the warnings and errors of this thread until the guard is dropped.
    fn start() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (log, tracing::subscriber::set_default(subscriber))
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// Checks how often there was this outcome for `eth_getBlockByNumber`.
fn assert_outcome(metrics: &MetricsCollector, outcome: &str, count: usize) {
    let metrics = metrics.get_prometheus_metrics();
    let line = format!(
        r#"rpc_consensus_queries_total{{method="eth_getBlockByNumber",outcome="{outcome}"}} {count}"#
    );
    assert!(metrics.contains(&line), "{line} is missing in:\n{metrics}");
}

#[tokio::test]
async fn conflicts_are_logged_and_counted() {
    let metrics = MetricsCollector::new().unwrap();
    let (log, _guard) = Log::start();

    let (one, two) = (json!({"hash": "0x1"}), json!({"hash": "0x2"}));
    for (request, results, outcome) in [
        (block(100), vec![one.clone(), one.clone(), two.clone()], "agreed"),
        (block(TIP), vec![one.clone(), Value::Null], "timing"),
        (block(100), vec![one.clone()], "too_few"),
        (block(100), vec![one, two.clone(), Value::Null], "conflict"),
    ] {
        assert_eq!(log.text(), "", "only conflicts are logged");
        let setup = Setup::at_tip(&answers(&results), config()).await;
        let _ = setup.query(request).await;
        assert_outcome(&metrics, outcome, 1);
    }

    let log = log.text();
    assert!(log.contains("eth_getBlockByNumber"), "{log}");
    assert!(log.contains(r#"[["a"], ["b"], ["c"]]"#), "{log}");
    assert!(!log.contains("0x64") && !log.contains("127.0.0.1"), "{log}");
    assert_eq!(log.lines().count(), 1, "{log}");
}

/// Only the endpoint knows the new block, for example from a WebSocket connection.
#[tokio::test]
async fn the_newest_known_height_decides_a_dispute() {
    let mined = json!({"number": "0x64", "blockNumber": "0x64"});
    let setup = Setup::new(&answers(&[Value::Null, mined.clone()]), config()).await;
    setup.scoring.record_block_number("a", 90).await;
    setup.scoring.record_block_number("b", 80).await;
    let latest =
        JsonRpcRequest::new("eth_getBlockByNumber", Some(json!(["latest", false])), json!(1));
    setup.upstreams[1].send_request(&latest).await.unwrap();

    let result = setup.query(receipt()).await.expect("answer of the leader");
    assert_eq!(result.response.result, Some(mined.clone()));

    let config = ConsensusConfig {
        max_count: 3,
        min_count: 3,
        low_participants_behavior: LowParticipantsBehavior::OnlyBlockHeadLeader,
        ..config()
    };
    setup.engine.update_config(config).await;
    let result = setup.query(receipt()).await.expect("answer of the leader");
    assert_eq!(result.response.result, Some(mined));
}

#[tokio::test]
async fn empty_answers_that_are_certain_do_not_wait_with_prefer_non_empty() {
    let missing = || Answer::Result(Value::Null);
    let config = ConsensusConfig { prefer_non_empty: true, max_count: 3, ..config() };
    let setup = Setup::new(&[missing(), missing(), Answer::Hang], config.clone()).await;
    let start = Instant::now();
    let result = setup.query(receipt()).await.expect("two upstreams agree");
    assert_eq!((result.agreement_count, result.response.result), (2, None));
    assert!(start.elapsed() < Duration::from_secs(1), "took {:?}", start.elapsed());

    // One more vote can still decide for the data, or data from one upstream is enough
    let always = ConsensusConfig { prefer_non_empty_always: true, ..config.clone() };
    let config = ConsensusConfig { max_count: 4, ..config };
    let data = || Answer::Result(json!("0x1"));
    for (config, answers) in [
        (config, vec![missing(), missing(), data(), Answer::Slow(700)]),
        (always, vec![missing(), missing(), Answer::Slow(700)]),
    ] {
        let setup = Setup::new(&answers, config).await;
        let result = setup.query(receipt()).await.expect("data");
        assert_eq!(result.response.result, Some(json!("0x1")));
    }
}

#[tokio::test]
async fn a_changed_upstream_does_not_sit_out_for_the_old_one() {
    let chain_state = Arc::new(ChainState::new());
    let _ = chain_state.update_tip_simple(TIP).await;
    let config = ConsensusConfig {
        dispute_threshold: Some(1),
        sit_out_penalty_seconds: 3600,
        methods: vec!["eth_getBalance".to_string()],
        ..config()
    };
    let manager = UpstreamManagerBuilder::new()
        .chain_state(chain_state)
        .consensus_config(config)
        .build();
    let manager = manager.unwrap();
    for name in ["a", "b"] {
        manager.add_upstream(Provider::start(Answer::Result(json!("0x1"))).await.config(name));
    }
    let wrong = Provider::start(Answer::Result(json!("0x2"))).await;
    let added = manager
        .add_dynamic_upstream(CreateUpstreamRequest {
            name: "c".to_string(),
            url: wrong.config("c").url,
            ws_url: None,
            weight: 1,
            chain_id: 1,
            timeout_seconds: 1,
        })
        .unwrap();
    // Without a block, so that nothing has to be known about the height of the providers
    let balance =
        JsonRpcRequest::new("eth_getBalance", Some(json!(["0x1", {"blockHash": HASH}])), json!(1));
    for _ in 0..3 {
        manager.send_request_auto(&balance).await.expect("two upstreams agree");
    }
    assert_eq!(wrong.requests(), 1);

    let correct = Provider::start(Answer::Result(json!("0x1"))).await;
    let update = UpdateUpstreamRequest { url: Some(correct.config("c").url), ..Default::default() };
    manager.update_dynamic_upstream(&added.id, &update).unwrap();
    manager.send_request_auto(&balance).await.expect("all agree");
    assert_eq!(correct.requests(), 1);
}

#[tokio::test]
async fn an_upstream_is_left_out_after_repeated_disputes() {
    let config = ConsensusConfig { dispute_threshold: Some(2), ..config() };
    for (request, asked) in [(block(100), 2), (block(TIP + 1), 3)] {
        let answers = answers(&[json!("0x1"), json!("0x1"), json!("0x2")]);
        let setup = Setup::at_tip(&answers, config.clone()).await;
        for _ in 0..2 {
            let result = setup.query(request.clone()).await.expect("two upstreams agree");
            assert_eq!(result.total_queried, 3);
        }
        let result = setup.query(request.clone()).await.expect("two upstreams agree");
        assert_eq!(result.total_queried, asked, "{:?}", request.params);
        assert_eq!(setup.requests(), [3, 3, asked]);
    }
}

/// The client gets an error because of the failure, but the other answers can still be compared.
#[tokio::test]
async fn the_outcome_is_counted_if_a_failure_is_an_error() {
    let metrics = MetricsCollector::new().unwrap();
    let (log, _guard) = Log::start();
    let config = ConsensusConfig { failure_behavior: FailureBehavior::ReturnError, ..config() };
    let (one, two) = (|| Answer::Result(json!("0x1")), || Answer::Result(json!("0x2")));
    for (answers, outcome) in [
        (vec![one(), one(), Answer::Status(401)], "agreed"),
        (vec![one(), Answer::Status(401)], "too_few"),
        (vec![one(), two(), Answer::Status(401)], "conflict"),
    ] {
        assert!(!log.text().contains("contradict"), "{}", log.text());
        let setup = Setup::at_tip(&answers, config.clone()).await;
        let result = setup.query(block(100)).await;
        assert!(matches!(result, Err(UpstreamError::ConsensusFailure(_))), "{result:?}");
        assert_outcome(&metrics, outcome, 1);
        assert!(setup.error_rate("b") < 1.0 || outcome == "too_few");
    }
    assert!(log.text().contains(r#"[["a"], ["b"]]"#), "{}", log.text());
}

#[tokio::test]
async fn an_agreed_revert_wins_against_other_errors() {
    let with_text = |code: i32, message: &str| {
        Answer::Error(json!({"code": code, "message": message, "data": "0x08c379a0"}))
    };
    let (one, two) = (with_text(3, "execution reverted: a"), with_text(-32000, "Reverted"));
    let out_of_gas = || Answer::RpcError(200, -32000, "out of gas");
    let strict = ConsensusConfig { failure_behavior: FailureBehavior::ReturnError, ..config() };
    for (answers, config, expected) in [
        (vec![refusal(), one.clone(), two.clone()], config(), "execution reverted: a"),
        (vec![one.clone(), refusal(), two.clone()], config(), "execution reverted: a"),
        (vec![refusal(), refusal(), two.clone(), one.clone()], config(), "Reverted"),
        (vec![refusal(), one.clone(), two.clone()], strict.clone(), "execution reverted: a"),
        // Without an agreement, it is the most common error
        (vec![refusal(), refusal(), one.clone()], config(), "missing trie node"),
        (vec![out_of_gas(), out_of_gas(), one.clone(), two.clone()], config(), "out of gas"),
        // A failure comes first if it is an error
        (vec![Answer::Status(401), one, two], strict, "1 of 3 upstreams failed"),
    ] {
        let setup = Setup::at_tip(&answers, config).await;
        let message = match setup.query(call_at_fixed_block()).await {
            Err(
                UpstreamError::RpcError(_, message, _) | UpstreamError::ConsensusFailure(message),
            ) => message,
            other => panic!("expected an error, got {other:?}"),
        };
        assert_eq!(message, expected);
    }
}

/// Two correct upstreams can have different blocks for a moment.
#[tokio::test]
async fn nobody_is_penalized_for_another_fork_at_the_tip() {
    let request = |method: &str, params: Value| JsonRpcRequest::new(method, Some(params), json!(1));
    let block = |number: u64, hash: &str| json!({"number": format!("{number:#x}"), "hash": hash});
    let mined = |number: u64, hash: &str| json!({"hash": "0x12", "blockNumber": format!("{number:#x}"), "blockHash": hash});
    let range = json!([{"fromBlock": "0x1", "toBlock": format!("{TIP:#x}")}]);
    for (number, penalized) in [(TIP, false), (TIP - 12, false), (TIP - 13, true)] {
        let by_number = json!([format!("{number:#x}"), false]);
        for (request, one, other) in [
            (
                request("eth_getBlockByNumber", by_number.clone()),
                block(number, "0xa"),
                block(number, "0xb"),
            ),
            (
                request("eth_getTransactionByHash", json!(["0x12"])),
                mined(number, "0xa"),
                mined(number, "0xb"),
            ),
            (receipt(), mined(number, "0xa"), mined(number - 1, "0xb")),
            (
                request("eth_getBlockReceipts", by_number),
                json!([mined(number, "0xa"), mined(number, "0xa")]),
                json!([mined(number, "0xb")]),
            ),
            (
                request("eth_getLogs", range.clone()),
                json!([mined(1, "0x1"), mined(number, "0xa")]),
                json!([mined(1, "0x1"), mined(number, "0xb")]),
            ),
        ] {
            let penalized =
                penalized || (number == TIP - 12 && request.method == "eth_getTransactionReceipt");
            assert_eq!(
                Setup::is_penalized(&request, &one, &other).await,
                penalized,
                "{} {number}",
                request.method
            );
        }
    }

    // These are no forks
    let by_hash = json!([HASH, false]);
    for (request, one, other) in [
        (
            request("eth_getBlockByNumber", json!([format!("{TIP:#x}"), false])),
            json!({"number": format!("{TIP:#x}"), "hash": "0xa", "size": "0x1"}),
            json!({"number": format!("{TIP:#x}"), "hash": "0xA", "size": "0x2"}),
        ),
        (request("eth_getBlockByHash", by_hash.clone()), block(TIP, "0xa"), block(TIP, "0xb")),
        (
            request("eth_getBlockReceipts", json!([HASH])),
            json!([mined(TIP, "0xa")]),
            json!([mined(TIP, "0xb")]),
        ),
        (
            request("eth_getLogs", json!([{"blockHash": HASH}])),
            json!([mined(TIP, "0xa")]),
            json!([mined(TIP, "0xb")]),
        ),
        // A log of an old block is missing
        (
            request("eth_getLogs", range),
            json!([mined(1, "0x1"), mined(TIP, "0xa")]),
            json!([mined(TIP, "0xa")]),
        ),
    ] {
        assert!(Setup::is_penalized(&request, &one, &other).await, "{} {one}", request.method);
    }
}

#[tokio::test]
async fn another_fork_at_the_tip_is_still_a_conflict() {
    let metrics = MetricsCollector::new().unwrap();
    let block_with = |hash: &str| json!({"number": format!("{TIP:#x}"), "hash": hash});
    let config = ConsensusConfig { dispute_threshold: Some(1), ..config() };
    let one = block_with("0xa");
    let setup = Setup::at_tip(&answers(&[one.clone(), block_with("0xb")]), config.clone()).await;
    let result = setup.query(block(TIP)).await;
    assert!(matches!(result, Err(UpstreamError::ConsensusFailure(_))), "{result:?}");
    assert_outcome(&metrics, "conflict", 1);

    let setup = Setup::at_tip(&answers(&[one.clone(), one, block_with("0xb")]), config).await;
    for _ in 0..2 {
        // It would not be asked anymore if this was a dispute
        assert_eq!(setup.query(block(TIP)).await.expect("two agree").total_queried, 3);
    }
}
