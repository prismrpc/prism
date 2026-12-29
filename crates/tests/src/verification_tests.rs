//! Integration tests for answers that do not match their hash.
//!
//! The providers have a chain of blocks that are made from a real one. Some of them change the
//! answers, and some of these chains calculate their hashes in another way than Ethereum.

use crate::manager_builder;
use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use futures_util::{SinkExt, StreamExt};
use prism_core::{
    alerts::AlertManager,
    cache::{
        reorg_manager::{ReorgManager, ReorgManagerConfig},
        types::LogFilter,
        CacheManager, CacheManagerConfig,
    },
    chain::ChainState,
    config::{AppConfig, UpstreamProvider, UpstreamsConfig},
    metrics::MetricsCollector,
    proxy::ProxyEngine,
    runtime::PrismRuntimeBuilder,
    types::{CacheStatus, JsonRpcRequest, JsonRpcResponse, UpstreamConfig},
    upstream::{
        health::HealthChecker, CircuitBreakerState, ConsensusConfig, DisputeBehavior,
        FailureBehavior, HedgeConfig, ScoringConfig, UpstreamEndpoint, UpstreamManager,
        UpstreamManagerBuilder,
    },
    utils::hex_buffer::{format_hash32, parse_hex_array},
    verification::{block_hash, Outcome, Requested, VerificationConfig, Verifier},
};
use serde_json::{json, Value};
use std::{
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio_tungstenite::tungstenite::Message;

const MISS: Option<&CacheStatus> = Some(&CacheStatus::Miss);
const FULL: Option<&CacheStatus> = Some(&CacheStatus::Full);

const BY_NUMBER: &str = "eth_getBlockByNumber";
const BY_HASH: &str = "eth_getBlockByHash";
const RECEIPTS: &str = "eth_getBlockReceipts";
const TRANSACTION: &str = "eth_getTransactionByHash";

/// The newest block.
const TIP: u64 = 1000;

const FINALIZED: u64 = TIP - 50;

/// From this block on, the chains with other rules follow those of Ethereum.
const HARD_FORK: u64 = 900;

static TEMPLATE: LazyLock<Value> = LazyLock::new(|| {
    let json = include_str!("../../prism-core/src/verification/test_data/hoodi-1049850.json");
    serde_json::from_str(json).unwrap()
});

/// Its receipts have a hash of the state instead of the status.
static OLD_TEMPLATE: LazyLock<Value> = LazyLock::new(|| {
    let json = include_str!("../../prism-core/src/verification/test_data/mainnet-1000000.json");
    serde_json::from_str(json).unwrap()
});

fn hex(number: u64) -> String {
    format!("{number:#x}")
}

fn hash(byte: u8) -> String {
    format!("0x{}", format!("{byte:02x}").repeat(32))
}

/// How a chain calculates its hashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chain {
    Ethereum,
    /// Stores something else in the root of the withdrawals
    OpStack,
    /// Calculates the root of the receipts in another way
    OtherReceipts,
    /// Calculates the hash of a block in another way
    OtherHeader,
    /// Ethereum before the Byzantium hard fork
    BeforeByzantium,
}

/// A block with its receipts.
#[derive(Clone)]
struct Data {
    block: Value,
    receipts: Value,
}

impl Data {
    /// Sets the hash everywhere.
    fn seal(&mut self, block_hash: &str) {
        let number = self.block["number"].clone();
        let set = |item: &mut Value| {
            item["blockHash"] = json!(block_hash);
            item["blockNumber"] = number.clone();
        };
        self.block["hash"] = json!(block_hash);
        self.block["transactions"].as_array_mut().unwrap().iter_mut().for_each(set);
        for receipt in self.receipts.as_array_mut().unwrap() {
            set(receipt);
            receipt["logs"].as_array_mut().unwrap().iter_mut().for_each(set);
        }
    }

    fn seal_as_ethereum(&mut self) {
        self.seal(&format_hash32(&block_hash(&self.block).unwrap()));
    }
}

impl Chain {
    fn data(self, number: u64) -> Data {
        let template = match self {
            Self::BeforeByzantium => &OLD_TEMPLATE,
            _ => &TEMPLATE,
        };
        let (block, receipts) = (template["block"].clone(), template["receipts"].clone());
        let mut data = Data { block, receipts };
        data.block["number"] = json!(hex(number));
        let is_other = number < HARD_FORK;
        match self {
            Self::OpStack => {
                data.block["withdrawalsRoot"] = json!(hash(7));
                data.block["withdrawals"] = json!([]);
            }
            Self::OtherReceipts if is_other => data.block["receiptsRoot"] = json!(hash(7)),
            _ => {}
        }
        data.seal_as_ethereum();
        if self == Self::OtherHeader && is_other {
            let other = data.block["hash"].as_str().unwrap().replace(['0', '1'], "2");
            data.seal(&format!("0x{}", &other[2..]).replacen("2x", "0x", 1));
        }
        data
    }

    fn id(self) -> u64 {
        if self == Self::OpStack {
            10
        } else {
            1
        }
    }

    fn block(self, number: u64) -> Value {
        self.data(number).block
    }

    fn receipts(self, number: u64) -> Value {
        self.data(number).receipts
    }

    fn transaction() -> Value {
        Self::Ethereum.block(TIP)["transactions"][3].clone()
    }
}

/// Changes the result of a method.
type Change = fn(&str, &mut Value);

/// How a provider answers requests for blocks, transactions and receipts.
#[derive(Clone, Copy)]
enum Behavior {
    Honest,
    Changes(Change),
    /// Returns made up blocks that match their hash
    Invents,
    /// Does this only for receipts
    OnlyReceipts(&'static Behavior),
    /// Does not have the newest block yet
    Lags(&'static Behavior),
    /// Needs this many milliseconds
    Slow(u64, &'static Behavior),
    Null,
    Error(i32, &'static str),
    Status(u16),
}

use Behavior::{Changes, Error, Honest, Invents, Lags, Null, OnlyReceipts, Slow, Status};

/// Changes a value in each kind of answer. The changes are different for each `digit`.
fn change_value(method: &str, result: &mut Value, digit: char) {
    let value = json!(format!("0x{digit}{digit}"));
    if method == RECEIPTS {
        let mut receipts = result.as_array_mut().unwrap().iter_mut();
        let logs = receipts.find_map(|receipt| receipt["logs"].as_array_mut()?.first_mut());
        logs.unwrap()["data"] = value;
    } else if method == TRANSACTION {
        result["value"] = value;
    } else if result["transactions"][0].is_object() {
        result["transactions"].as_array_mut().unwrap().last_mut().unwrap()["value"] = value;
    } else {
        result["gasUsed"] = value;
    }
}

fn wrong(method: &str, result: &mut Value) {
    change_value(method, result, '1');
}

/// Changes the same values in another way.
fn wrong_as_well(method: &str, result: &mut Value) {
    change_value(method, result, '2');
}

/// Adds a field that Prism does not know, so that the changed answer cannot be checked.
fn evading(method: &str, result: &mut Value) {
    change_value(method, result, '3');
    let object = if method == RECEIPTS {
        &mut result[0]
    } else {
        result
    };
    object["fieldOfANewFork"] = json!("0x1");
}

/// Client software returns old receipts in two forms. This one does not match the hash.
fn with_status(method: &str, result: &mut Value) {
    for receipt in result.as_array_mut().filter(|_| method == RECEIPTS).into_iter().flatten() {
        receipt.as_object_mut().unwrap().remove("root").unwrap();
        receipt["status"] = json!("0x1");
    }
}

fn changed(method: &str, mut answer: Value, change: Change) -> Value {
    change(method, &mut answer);
    answer
}

/// Returns the data that a request asks for, from the view of this provider.
fn data(chain: Chain, behavior: Behavior, number: u64) -> Data {
    let mut data = chain.data(number);
    if matches!(behavior, Invents) {
        if chain == Chain::OpStack {
            data = Chain::Ethereum.data(number);
        }
        data.block["extraData"] = json!("0x1234");
        data.seal_as_ethereum();
    }
    data
}

fn answer(chain: Chain, behavior: Behavior, tip: u64, request: &Value) -> Value {
    let method = request["method"].as_str().unwrap();
    let param = &request["params"][0];
    let param = param.get("blockHash").or_else(|| param.get("blockNumber")).unwrap_or(param);
    let text = param.as_str().unwrap_or_default();
    if method == "eth_blockNumber" {
        return json!(hex(tip));
    }
    if method == TRANSACTION {
        let mut block = data(chain, behavior, TIP).block;
        let all = block["transactions"].as_array_mut().unwrap();
        return all.iter().find(|transaction| transaction["hash"] == text).cloned().into();
    }
    let number = match text.strip_prefix("0x") {
        Some(digits) if digits.len() == 64 => {
            let has_hash = |number: &u64| data(chain, behavior, *number).block["hash"] == text;
            let found =
                (1..=20).chain(HARD_FORK..=HARD_FORK + 5).chain([TIP - 1, TIP]).find(has_hash);
            let Some(number) = found else { return Value::Null };
            number
        }
        Some(digits) => u64::from_str_radix(digits, 16).unwrap(),
        None if text == "finalized" => FINALIZED,
        None => tip,
    };
    if number > tip {
        return Value::Null;
    }
    let data = data(chain, behavior, number);
    match method {
        RECEIPTS => data.receipts,
        BY_NUMBER | BY_HASH => {
            let mut block = data.block;
            if request["params"][1] != true {
                for transaction in block["transactions"].as_array_mut().unwrap() {
                    *transaction = transaction["hash"].take();
                }
            }
            block
        }
        _ => Value::Null,
    }
}

/// What a provider sends.
enum Reply {
    Result(Value),
    Error(i32, &'static str),
    Status(u16),
}

/// Returns what a provider that behaves like this sends, and after how many milliseconds.
fn reply(chain: Chain, mut behavior: Behavior, request: &Value) -> (Reply, u64) {
    let method = request["method"].as_str().unwrap();
    let (mut tip, mut delay) = (TIP, 0);
    if let Lags(other) = behavior {
        (behavior, tip) = (*other, TIP - 1);
    }
    if let Slow(ms, other) = behavior {
        (behavior, delay) = (*other, if method == "eth_blockNumber" { 0 } else { ms });
    }
    if let OnlyReceipts(other) = behavior {
        behavior = if method == RECEIPTS { *other } else { Honest };
    }
    if method == "eth_blockNumber" {
        behavior = Honest;
    }
    let mut result = answer(chain, behavior, tip, request);
    match behavior {
        Status(status) => return (Reply::Status(status), delay),
        Error(code, message) => return (Reply::Error(code, message), delay),
        Changes(change) if !result.is_null() => change(method, &mut result),
        Null => result = Value::Null,
        _ => {}
    }
    (Reply::Result(result), delay)
}

struct Provider {
    url: String,
    behavior: Arc<Mutex<Behavior>>,
    /// The methods of all requests
    requests: Arc<Mutex<Vec<String>>>,
}

impl Provider {
    async fn start(chain: Chain, behavior: Behavior) -> Self {
        let requests = Arc::<Mutex<Vec<String>>>::default();
        let behavior = Arc::new(Mutex::new(behavior));
        let (methods, current) = (Arc::clone(&requests), Arc::clone(&behavior));
        let respond = move |Json(request): Json<Value>| {
            let mut method = request["method"].as_str().unwrap().to_string();
            if request["params"][1] == false {
                method += " with hashes";
            }
            methods.lock().unwrap().push(method);
            let (reply, delay) = reply(chain, *current.lock().unwrap(), &request);
            let id = request["id"].clone();
            let response = match reply {
                Reply::Result(result) => {
                    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
                }
                Reply::Error(code, message) => Json(json!({
                    "jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}
                }))
                .into_response(),
                Reply::Status(status) => {
                    let status = StatusCode::from_u16(status).unwrap();
                    (status, "no JSON-RPC response").into_response()
                }
            };
            async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                response
            }
        };
        let app = Router::new().route("/", post(respond));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, behavior, requests }
    }

    fn set(&self, behavior: Behavior) {
        *self.behavior.lock().unwrap() = behavior;
    }

    /// Returns how many requests there were since the last call.
    fn take_requests(&self) -> usize {
        std::mem::take(&mut *self.requests.lock().unwrap()).len()
    }
}

struct Setup {
    engine: ProxyEngine,
    upstreams: Arc<UpstreamManager>,
    cache: Arc<CacheManager>,
    state: Arc<ChainState>,
    chain: Chain,
    providers: Vec<Provider>,
}

impl Setup {
    /// Creates providers for this chain. The first ones are preferred.
    async fn new(chain: Chain, behaviors: &[Behavior], builder: UpstreamManagerBuilder) -> Self {
        let state = Arc::new(ChainState::new());
        let _ = state.update_tip_simple(TIP).await;
        let cache = CacheManager::new(&CacheManagerConfig::default(), state.clone()).unwrap();
        let cache = Arc::new(cache);
        let upstreams = Arc::new(builder.chain_state(state.clone()).build().unwrap());
        let engine = ProxyEngine::new(
            cache.clone(),
            upstreams.clone(),
            Arc::new(MetricsCollector::new().unwrap()),
            Arc::new(AlertManager::new()),
        );
        let mut setup = Self { engine, upstreams, cache, state, chain, providers: Vec::new() };
        for behavior in behaviors {
            setup.add(*behavior).await;
        }
        setup
    }

    async fn add(&mut self, behavior: Behavior) {
        let provider = Provider::start(self.chain, behavior).await;
        let index = self.providers.len();
        self.upstreams.add_upstream(self.config(index, &provider));
        self.providers.push(provider);
        self.upstream(index).health_check().await;
        self.take_requests();
    }

    fn config(&self, index: usize, provider: &Provider) -> UpstreamConfig {
        // The first ones win although they all take about the same time
        let weight = 1_000_000 / 1000_u32.pow(u32::try_from(index).unwrap().min(2));
        UpstreamConfig {
            name: format!("provider-{index}").into(),
            url: provider.url.clone(),
            chain_id: self.chain.id(),
            weight,
            timeout_seconds: 10,
            circuit_breaker_threshold: 2,
            circuit_breaker_timeout_seconds: 60,
            ..UpstreamConfig::default()
        }
    }

    /// Lets a provider answer nothing anymore.
    async fn stop(&self, index: usize) {
        for _ in 0..2 {
            self.upstream(index).circuit_breaker().on_failure().await;
        }
        self.upstream(index).invalidate_health_cache();
    }

    fn upstream(&self, index: usize) -> Arc<UpstreamEndpoint> {
        Arc::clone(&self.upstreams.get_all_upstreams()[index])
    }

    async fn try_call(&self, method: &str, params: Value) -> Result<JsonRpcResponse, String> {
        let request = JsonRpcRequest::new(method, Some(params), json!(1));
        self.engine.process_request(request).await.map_err(|error| error.to_string())
    }

    async fn call(&self, method: &str, params: Value) -> (Value, Option<CacheStatus>) {
        let response = self.try_call(method, params).await.unwrap();
        assert!(response.error.is_none(), "{:?}", response.error);
        (response.result.unwrap_or_default(), response.cache_status)
    }

    async fn block(&self, number: u64) -> (Value, Option<CacheStatus>) {
        self.call(BY_NUMBER, json!([hex(number), true])).await
    }

    async fn receipts(&self, number: u64) -> (Value, Option<CacheStatus>) {
        self.call(RECEIPTS, json!([hex(number)])).await
    }

    fn take_requests(&self) -> Vec<usize> {
        self.providers.iter().map(Provider::take_requests).collect()
    }

    fn assert_not_blamed(&self, count: usize) {
        for index in 0..count {
            let upstream = self.upstream(index);
            assert!(!upstream.should_be_avoided(), "provider {index}");
        }
    }

    /// Checks that no provider was taken out of service, and which ones have been proven wrong.
    async fn assert_penalized(&self, expected: &[bool]) {
        for (index, expected) in expected.iter().enumerate() {
            let upstream = self.upstream(index);
            assert_eq!(upstream.get_circuit_breaker_failure_count().await, 0, "{index}");
            assert_eq!(upstream.get_circuit_breaker_state().await, CircuitBreakerState::Closed);
            assert!(upstream.is_healthy().await);
            assert_eq!(upstream.should_be_avoided(), *expected, "provider {index}");
            assert_eq!(upstream.failed_requests() > 0, *expected, "provider {index}");
        }
    }
}

/// Compares an answer without printing whole blocks.
#[track_caller]
fn assert_answer(
    (found, status): (Value, Option<CacheStatus>),
    expected: &Value,
    expected_status: Option<&CacheStatus>,
) {
    if let (Value::Object(found), Value::Object(expected)) = (&found, expected) {
        for (field, value) in found {
            assert!(expected.get(field) == Some(value), "{field} is different");
        }
    }
    assert!(found == *expected, "the answers are different");
    assert_eq!(status.as_ref(), expected_status);
}

fn builder() -> UpstreamManagerBuilder {
    manager_builder()
}

fn with_consensus() -> UpstreamManagerBuilder {
    builder().consensus_config(ConsensusConfig { enabled: true, ..ConsensusConfig::default() })
}

/// The providers only have to agree on the hash of a block.
fn with_hashes() -> UpstreamManagerBuilder {
    let config =
        ConsensusConfig { enabled: true, compare_hashes: true, ..ConsensusConfig::default() };
    builder().consensus_config(config)
}

fn strict() -> UpstreamManagerBuilder {
    let config = VerificationConfig { strict: true, ..VerificationConfig::default() };
    builder().verification_config(config)
}

/// Asks a second provider if the first one is slow, after the default delay.
fn with_hedging() -> UpstreamManagerBuilder {
    builder().hedge_config(HedgeConfig { enabled: true, ..HedgeConfig::default() })
}

/// The three ways to select a provider without consensus.
///
/// Tests count the requests, so a slow machine must not cause a hedged one.
fn strategies() -> [UpstreamManagerBuilder; 3] {
    let (enabled, min_delay_ms, max_delay_ms) = (true, 5000, 5000);
    let hedging = HedgeConfig { enabled, min_delay_ms, max_delay_ms, ..HedgeConfig::default() };
    [
        builder(),
        builder().scoring_config(ScoringConfig { enabled: true, ..ScoringConfig::default() }),
        builder().hedge_config(hedging),
    ]
}

#[tokio::test]
async fn test_a_provider_that_lies_from_the_first_request_on() {
    let [first, scoring, hedging] = strategies();
    for builder in [first, scoring, hedging, with_consensus()] {
        let setup = Setup::new(Chain::Ethereum, &[Changes(wrong), Honest, Honest], builder).await;
        let chain = setup.chain;

        let transaction = Chain::transaction();
        for status in [MISS, FULL] {
            let answer = setup.call(TRANSACTION, json!([transaction["hash"]])).await;
            assert_answer(answer, &transaction, status);
        }
        for status in [MISS, FULL] {
            assert_answer(setup.block(5).await, &chain.block(5), status);
        }
        let receipts = chain.receipts(5);
        for status in [MISS, FULL] {
            assert_answer(setup.receipts(5).await, &receipts, status);
        }
        // They came with the receipts of the block
        let hash = &receipts[7]["transactionHash"];
        let answer = setup.call("eth_getTransactionReceipt", json!([hash])).await;
        assert_answer(answer, &receipts[7], FULL);

        let hash = chain.block(6)["hash"].clone();
        let answer = setup.call(BY_HASH, json!([hash, true])).await;
        assert_answer(answer, &chain.block(6), MISS);
        for tag in ["latest", "finalized"] {
            let (block, _) = setup.call(BY_NUMBER, json!([tag, false])).await;
            assert_eq!(block["gasUsed"], chain.block(TIP)["gasUsed"], "{tag}");
        }
        setup.assert_penalized(&[true, false, false]).await;
    }
}

#[tokio::test]
async fn test_a_provider_that_was_wrong_is_asked_last() {
    let setup = Setup::new(Chain::Ethereum, &[Changes(wrong), Honest, Honest], builder()).await;
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
    assert_eq!(setup.take_requests(), [1, 1, 0]);
    assert_answer(setup.block(2).await, &setup.chain.block(2), MISS);
    assert_eq!(setup.take_requests(), [0, 1, 0]);

    // It is still used if there is no other
    setup.providers[1].set(Status(500));
    setup.providers[2].set(Status(500));
    let expected = changed(BY_NUMBER, setup.chain.block(3), wrong);
    assert_answer(setup.block(3).await, &expected, MISS);
}

/// The content matches the hash, but it is not the requested block.
#[tokio::test]
async fn test_another_block_than_the_requested_one() {
    fn other_block(method: &str, result: &mut Value) {
        let data = Chain::Ethereum.data(9);
        *result = if method == RECEIPTS {
            data.receipts
        } else {
            data.block
        };
    }
    let behaviors = [Changes(other_block), Honest];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    assert_answer(setup.block(9).await, &setup.chain.block(9), MISS);
    assert_answer(setup.block(5).await, &setup.chain.block(5), MISS);
    assert_answer(setup.receipts(5).await, &setup.chain.receipts(5), MISS);
    // Nothing is wrong with the content itself
    setup.assert_penalized(&[false, false]).await;
}

#[tokio::test]
async fn test_a_provider_that_invents_blocks_cannot_harm_the_others() {
    /// The header of the real block still matches.
    fn without_withdrawals(_: &str, result: &mut Value) {
        result.as_object_mut().unwrap().remove("withdrawals");
    }
    let [first, scoring, hedging] = strategies();
    for builder in [first, scoring, hedging] {
        let setup = Setup::new(Chain::OpStack, &[Honest, Honest, Invents], builder).await;
        for number in 1..=10 {
            let request =
                JsonRpcRequest::new(BY_NUMBER, Some(json!([hex(number), true])), json!(1));
            for behavior in [Invents, Changes(without_withdrawals)] {
                setup.providers[2].set(behavior);
                setup.upstream(2).send_request(&request).await.unwrap();
            }
            setup.take_requests();
            assert_answer(setup.block(number).await, &setup.chain.block(number), MISS);
            assert_eq!(setup.take_requests().iter().sum::<usize>(), 1);
            assert_answer(setup.block(number).await, &setup.chain.block(number), FULL);
        }
        setup.assert_penalized(&[false, false, false]).await;
    }
}

/// On a chain with another calculation, only made up blocks match.
#[tokio::test]
async fn test_two_providers_that_agree_win_against_an_invented_block() {
    for behaviors in [[Honest, Invents, Honest], [Honest, Honest, Invents]] {
        let setup = Setup::new(Chain::OtherHeader, &behaviors, builder()).await;
        for number in 1..=5 {
            let (block, _) = setup.block(number).await;
            assert_eq!(block["hash"], setup.chain.block(number)["hash"], "block {number}");
            assert!(block == setup.chain.block(number), "block {number}");
        }
        setup.assert_penalized(&[false; 3]).await;
    }
}

/// The hash belongs to no block, so the two honest providers seem to have another one.
#[tokio::test]
async fn test_a_made_up_hash_does_not_win_against_two_providers() {
    fn wrong_hash(_: &str, result: &mut Value) {
        result["hash"] = json!(hash(9));
    }
    let behaviors = [Changes(wrong_hash), Honest, Honest];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    for status in [MISS, FULL] {
        assert_answer(setup.block(1).await, &setup.chain.block(1), status);
    }
}

#[tokio::test]
async fn test_a_chain_with_another_receipts_root() {
    let [first, scoring, hedging] = strategies();
    for builder in [first, scoring, hedging] {
        let setup = Setup::new(Chain::OtherReceipts, &[Honest; 3], builder).await;
        let receipts = |number| setup.chain.receipts(number);
        for number in 1..=8 {
            assert_answer(setup.block(number).await, &setup.chain.block(number), MISS);
            setup.take_requests();

            assert_answer(setup.receipts(number).await, &receipts(number), MISS);
            let is_suspended = number > 3;
            let calls = setup.take_requests().iter().sum::<usize>();
            assert_eq!(calls, if is_suspended { 1 } else { 3 }, "block {number}");
            let status = if is_suspended { FULL } else { MISS };
            assert_answer(setup.receipts(number).await, &receipts(number), status);
        }

        // After a hard fork, the receipts match
        for number in [HARD_FORK, HARD_FORK + 1] {
            setup.block(number).await;
            assert_answer(setup.receipts(number).await, &receipts(number), MISS);
        }
        setup.block(9).await;
        setup.take_requests();
        assert_answer(setup.receipts(9).await, &receipts(9), MISS);
        assert_eq!(setup.take_requests().iter().sum::<usize>(), 3);
        setup.assert_penalized(&[false; 3]).await;
    }
}

#[tokio::test]
async fn test_a_single_provider() {
    let setup = Setup::new(Chain::OtherReceipts, &[Honest], builder()).await;
    for number in 1..=12 {
        setup.block(number).await;
        assert_answer(setup.receipts(number).await, &setup.chain.receipts(number), MISS);
        // The tenth block shows that the chain has other rules
        let status = if number > 10 { FULL } else { MISS };
        assert_answer(setup.receipts(number).await, &setup.chain.receipts(number), status);
    }
    setup.assert_penalized(&[false]).await;

    let setup = Setup::new(Chain::Ethereum, &[Changes(wrong)], builder()).await;
    let expected = changed(BY_NUMBER, setup.chain.block(1), wrong);
    for _ in 0..3 {
        assert_answer(setup.block(1).await, &expected, MISS);
    }
    assert!(setup.cache.get_header_by_number(1).is_none());

    let setup = Setup::new(Chain::Ethereum, &[Changes(wrong)], strict()).await;
    for _ in 0..3 {
        let error = setup.try_call(BY_NUMBER, json!([hex(1), true])).await.unwrap_err();
        assert!(error.contains("does not match"), "{error}");
    }
    setup.assert_penalized(&[false]).await;
    setup.providers[0].set(Honest);
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
}

/// One name can stand for several servers. The right answer of one of them proves nothing.
#[tokio::test]
async fn test_a_provider_does_not_prove_itself_wrong() {
    let setup = Setup::new(Chain::Ethereum, &[Honest], builder()).await;
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
    setup.cache.clear_cache().await;
    setup.providers[0].set(Changes(wrong));
    let expected = changed(BY_NUMBER, setup.chain.block(1), wrong);
    for _ in 0..5 {
        assert_answer(setup.block(1).await, &expected, MISS);
    }
    setup.assert_penalized(&[false]).await;
}

#[tokio::test]
async fn test_the_other_provider_cannot_answer() {
    static NOTHING: Behavior = Null;
    static UNSUPPORTED: Behavior = Error(-32601, "the method does not exist");
    static RATE_LIMIT: Behavior = Error(-32005, "rate limit exceeded");
    static HTTP_RATE_LIMIT: Behavior = Status(429);
    static FAILURE: Behavior = Status(500);
    for other in [&NOTHING, &UNSUPPORTED, &RATE_LIMIT, &HTTP_RATE_LIMIT, &FAILURE] {
        let [first, scoring, hedging] = strategies();
        // The other one is asked first or second
        for (builder, is_first) in
            [(first, false), (scoring, false), (hedging, false), (self::builder(), true)]
        {
            let behaviors = if is_first {
                [OnlyReceipts(other), Honest]
            } else {
                [Honest, OnlyReceipts(other)]
            };
            let setup = Setup::new(Chain::OtherReceipts, &behaviors, builder).await;
            assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
            for _ in 0..2 {
                let answer = setup.receipts(1).await;
                assert_answer(answer, &setup.chain.receipts(1), MISS);
            }
        }

        let behaviors = [Honest, OnlyReceipts(other)];
        let setup = Setup::new(Chain::OtherReceipts, &behaviors, strict()).await;
        setup.block(1).await;
        let error = setup.try_call(RECEIPTS, json!([hex(1)])).await.unwrap_err();
        assert!(error.contains("does not match"), "{error}");
    }
}

/// The right content was seen before, so this one is certainly wrong.
#[tokio::test]
async fn test_content_that_is_known_to_be_wrong_is_not_used() {
    let behaviors = [Honest, Changes(wrong), Changes(wrong)];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
    setup.cache.clear_cache().await;
    setup.stop(0).await;
    let error = setup.try_call(BY_NUMBER, json!([hex(1), true])).await.unwrap_err();
    assert!(error.contains("does not match"), "{error}");
}

/// A provider that leaves out a new field is wrong, but if all do so, their answers are used.
#[tokio::test]
async fn test_providers_that_leave_out_a_new_field() {
    fn without_new_field(method: &str, result: &mut Value) {
        if method == BY_NUMBER {
            result.as_object_mut().unwrap().remove("requestsHash").unwrap();
        }
    }
    let lossy = Changes(without_new_field);
    let setup = Setup::new(Chain::Ethereum, &[lossy, Honest], builder()).await;
    assert_answer(setup.block(HARD_FORK).await, &setup.chain.block(HARD_FORK), MISS);

    let setup = Setup::new(Chain::Ethereum, &[lossy, lossy], builder()).await;
    for number in 1..=5 {
        let expected = changed(BY_NUMBER, setup.chain.block(number), without_new_field);
        assert_answer(setup.block(number).await, &expected, MISS);
        let status = if number > 3 { FULL } else { MISS };
        assert_answer(setup.block(number).await, &expected, status);
    }
    setup.assert_penalized(&[false, false]).await;
}

#[tokio::test]
async fn test_unknown_content_is_returned_and_cached_as_before() {
    fn unknown_field(method: &str, result: &mut Value) {
        wrong(method, result);
        result["fieldOfANewFork"] = json!("0x1");
    }
    let behaviors = [Changes(unknown_field), Honest];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    let expected = changed(BY_NUMBER, setup.chain.block(1), unknown_field);
    assert_answer(setup.block(1).await, &expected, MISS);
    assert_answer(setup.block(1).await, &expected, FULL);
    assert_eq!(setup.take_requests(), [1, 0]);
}

/// Prism's own requests for the newest and the finalized block have to work on every chain.
#[tokio::test]
async fn test_reorgs_and_the_finalized_block_are_noticed_without_a_match() {
    fn other_header(_: &str, result: &mut Value) {
        if result.is_object() {
            result["hash"] = json!(hash(9));
        }
    }
    let setup = Setup::new(Chain::Ethereum, &[Honest], strict()).await;
    setup.block(1).await;
    setup.providers[0].set(Changes(other_header));
    let upstream = setup.upstream(0);
    upstream.health_check().await;
    assert_eq!(upstream.get_health().await.finalized_block, Some(FINALIZED));

    let reorg_manager = Arc::new(ReorgManager::new(
        ReorgManagerConfig::default(),
        Arc::clone(&setup.state),
        Arc::clone(&setup.cache),
    ));
    let checker = HealthChecker::new(
        Arc::clone(&setup.upstreams),
        Arc::new(MetricsCollector::new().unwrap()),
        Duration::from_millis(20),
    )
    .with_reorg_manager(Arc::clone(&reorg_manager));
    let (shutdown, receiver) = tokio::sync::broadcast::channel(1);
    let checks = Arc::new(checker).start_with_shutdown(receiver);
    tokio::time::sleep(Duration::from_millis(300)).await;
    shutdown.send(()).unwrap();
    checks.await.unwrap();
    assert_eq!(reorg_manager.latest_known_block(), Some(TIP));
    assert_eq!(reorg_manager.get_current_head_hash(), [9; 32]);
}

#[tokio::test]
async fn test_wrong_answers_are_no_votes_in_consensus() {
    // The first two would have a majority
    let behaviors = [Changes(wrong), Changes(wrong), Honest, Honest];
    let setup = Setup::new(Chain::Ethereum, &behaviors, with_consensus()).await;
    for status in [MISS, FULL] {
        assert_answer(setup.block(1).await, &setup.chain.block(1), status);
    }
    for status in [MISS, FULL] {
        assert_answer(setup.receipts(1).await, &setup.chain.receipts(1), status);
    }
    setup.assert_penalized(&[true, true, false, false]).await;
}

/// One provider sends the content, and another one only the header.
#[tokio::test]
async fn test_providers_only_agree_on_the_hash() {
    let setup = Setup::new(Chain::Ethereum, &[Honest; 3], with_hashes()).await;
    let methods = || {
        let take = |provider: &Provider| std::mem::take(&mut *provider.requests.lock().unwrap());
        setup.providers.iter().map(take).collect::<Vec<_>>()
    };
    let none = Vec::<String>::new();
    let header = vec![format!("{BY_NUMBER} with hashes")];
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
    assert_eq!(methods(), [vec![BY_NUMBER.to_string()], header.clone(), none.clone()]);

    // The hash of this block is known now
    assert_answer(setup.receipts(1).await, &setup.chain.receipts(1), MISS);
    assert_eq!(methods(), [vec![RECEIPTS.to_string()], none.clone(), none.clone()]);
    // Both are cached
    assert_answer(setup.block(1).await, &setup.chain.block(1), FULL);
    assert_answer(setup.receipts(1).await, &setup.chain.receipts(1), FULL);
    assert_eq!(methods(), [none.clone(), none.clone(), none.clone()]);

    // The client knows the hash
    let block = setup.chain.block(2);
    let answer = setup.call(BY_HASH, json!([block["hash"], true])).await;
    assert_answer(answer, &block, MISS);
    assert_eq!(methods(), [vec![BY_HASH.to_string()], none.clone(), none.clone()]);

    // A reorg can still replace this one, so it is confirmed each time
    assert_answer(setup.block(TIP).await, &setup.chain.block(TIP), MISS);
    assert_eq!(methods(), [vec![BY_NUMBER.to_string()], header.clone(), none.clone()]);
    assert_answer(setup.receipts(TIP).await, &setup.chain.receipts(TIP), MISS);
    assert_eq!(methods(), [vec![RECEIPTS.to_string()], header, none]);
}

fn without_contract_address(_: &str, result: &mut Value) {
    let receipts = result.as_array_mut().unwrap();
    let mut created = receipts.iter_mut().filter(|receipt| receipt["contractAddress"].is_string());
    created.next().unwrap()["contractAddress"] = Value::Null;
}

fn without_gas(_: &str, result: &mut Value) {
    result[0].as_object_mut().unwrap().remove("gasUsed").unwrap();
}

/// Then whole answers are compared, so the result is the same as without the setting.
#[tokio::test]
async fn test_without_agreement_on_the_hash_whole_answers_are_compared() {
    for behaviors in [
        [Changes(wrong), Honest, Honest],
        [Honest, Changes(wrong), Honest],
        [Invents, Honest, Honest],
        [Honest, Invents, Honest],
        [Changes(evading), Honest, Honest],
        [Null, Honest, Honest],
        [Honest, Null, Honest],
        [Error(-32000, "server error"), Honest, Honest],
        [Honest, Status(500), Honest],
        [OnlyReceipts(&Changes(wrong)), Honest, Honest],
        [OnlyReceipts(&Changes(evading)), Honest, Honest],
        [OnlyReceipts(&Changes(without_contract_address)), Honest, Honest],
        [OnlyReceipts(&Changes(without_gas)), Honest, Honest],
    ] {
        let setup = Setup::new(Chain::Ethereum, &behaviors, with_hashes()).await;
        for number in 1..=3 {
            assert_eq!(setup.block(number).await.0, setup.chain.block(number));
            assert_eq!(setup.receipts(number).await.0, setup.chain.receipts(number));
        }
    }

    let setup = Setup::new(Chain::Ethereum, &[Invents, Honest], with_hashes()).await;
    let error = setup.try_call(BY_NUMBER, json!([hex(1), true])).await.unwrap_err();
    assert!(error.contains("onsensus"), "{error}");

    // Their hashes cannot be checked
    for chain in [Chain::OtherHeader, Chain::OtherReceipts, Chain::OpStack] {
        let setup = Setup::new(chain, &[Honest; 3], with_hashes()).await;
        for number in 1..=5 {
            assert!(setup.block(number).await.0 == chain.block(number), "{chain:?}");
            assert!(setup.receipts(number).await.0 == chain.receipts(number), "{chain:?}");
        }
    }
}

#[tokio::test]
async fn test_consensus_on_a_chain_with_other_rules() {
    let setup = Setup::new(Chain::OtherReceipts, &[Honest; 3], with_consensus()).await;
    for number in 1..=5 {
        assert_answer(setup.block(number).await, &setup.chain.block(number), MISS);
        assert_answer(setup.receipts(number).await, &setup.chain.receipts(number), MISS);
        let status = if number > 3 { FULL } else { MISS };
        assert_answer(setup.receipts(number).await, &setup.chain.receipts(number), status);
    }
    setup.assert_penalized(&[false; 3]).await;

    // They contradict each other, and nobody knows who is right
    let behaviors = [Changes(wrong), Changes(wrong_as_well)];
    let setup = Setup::new(Chain::Ethereum, &behaviors, with_consensus()).await;
    let error = setup.try_call(BY_NUMBER, json!([hex(1), true])).await.unwrap_err();
    assert!(error.contains("onsensus"), "{error}");
    setup.assert_penalized(&[false; 2]).await;

    let config = VerificationConfig { strict: true, ..VerificationConfig::default() };
    let builder = with_consensus().verification_config(config);
    let setup = Setup::new(Chain::Ethereum, &[Changes(wrong); 3], builder).await;
    let error = setup.try_call(BY_NUMBER, json!([hex(1), true])).await.unwrap_err();
    assert!(error.contains("does not match"), "{error}");
}

#[tokio::test]
async fn test_checks_can_be_changed_at_runtime() {
    let config =
        |enabled, strict| VerificationConfig { enabled, strict, ..VerificationConfig::default() };
    let builder = builder().verification_config(config(false, false));
    let setup = Setup::new(Chain::Ethereum, &[Changes(wrong)], builder).await;
    let expected = changed(BY_NUMBER, setup.chain.block(1), wrong);
    assert_answer(setup.block(1).await, &expected, MISS);
    assert_answer(setup.block(1).await, &expected, FULL);

    setup.cache.clear_cache().await;
    setup.upstreams.update_verification_config(&config(true, false));
    assert_eq!(setup.upstreams.get_verification_config(), config(true, false));
    assert_answer(setup.block(1).await, &expected, MISS);
    assert_answer(setup.block(1).await, &expected, MISS);
    setup.upstreams.update_verification_config(&config(true, true));
    assert!(setup.try_call(BY_NUMBER, json!([hex(1), true])).await.is_err());
    setup.upstreams.update_verification_config(&config(false, true));
    assert_answer(setup.block(1).await, &expected, MISS);
}

/// A majority wins, whatever a third provider sends.
#[tokio::test]
async fn test_a_majority_wins_in_consensus_on_a_chain_with_other_rules() {
    fn nothing(_: &str, result: &mut Value) {
        *result = json!([]);
    }
    static NOTHING: Behavior = Changes(nothing);
    static EVADES: Behavior = Changes(evading);
    static WRONG: Behavior = Changes(wrong);
    for other in [Invents, Changes(evading), Changes(wrong), Null, Status(500)] {
        let behaviors = [Honest, Honest, other];
        let setup = Setup::new(Chain::OtherHeader, &behaviors, with_consensus()).await;
        for number in 1..=2 {
            assert_answer(setup.block(number).await, &setup.chain.block(number), MISS);
            assert_answer(setup.block(number).await, &setup.chain.block(number), MISS);
        }
    }
    for other in [&NOTHING, &EVADES, &WRONG] {
        for chain in [Chain::OtherReceipts, Chain::Ethereum] {
            let behaviors = [OnlyReceipts(other), Honest, Honest];
            let setup = Setup::new(chain, &behaviors, with_consensus()).await;
            for number in 1..=2 {
                assert_answer(setup.block(number).await, &chain.block(number), MISS);
                assert_answer(setup.receipts(number).await, &chain.receipts(number), MISS);
                let status = if chain == Chain::Ethereum { FULL } else { MISS };
                assert_answer(setup.receipts(number).await, &chain.receipts(number), status);
            }
        }
    }
}

#[tokio::test]
async fn test_a_wrong_answer_is_no_failure_in_consensus() {
    let config = ConsensusConfig {
        enabled: true,
        failure_behavior: FailureBehavior::ReturnError,
        ..ConsensusConfig::default()
    };
    let behaviors = [Changes(wrong), Honest, Honest];
    let builder = builder().consensus_config(config);
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder).await;
    for status in [MISS, FULL] {
        assert_answer(setup.block(1).await, &setup.chain.block(1), status);
    }
    setup.providers[1].set(Status(500));
    setup.providers[2].set(Status(500));
    assert!(setup.try_call(BY_NUMBER, json!([hex(2), true])).await.is_err());
}

/// Two providers agree on wrong content, but this is known to be wrong.
#[tokio::test]
async fn test_a_newer_block_wins_against_content_that_is_known_to_be_wrong() {
    static WRONG: Behavior = Changes(wrong);
    let behaviors = [Lags(&WRONG), Honest, Lags(&WRONG)];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    let request = JsonRpcRequest::new(BY_NUMBER, Some(json!([hex(TIP - 1), true])), json!(1));
    setup.upstream(1).send_request(&request).await.unwrap();
    let answer = setup.call(BY_NUMBER, json!(["latest", true])).await;
    assert_answer(answer, &setup.chain.block(TIP), MISS);
}

#[tokio::test]
async fn test_two_providers_cannot_agree_on_another_block_than_the_requested_one() {
    fn block_9(_: &str, result: &mut Value) {
        *result = Chain::Ethereum.block(9);
    }
    let behaviors = [Changes(block_9), Honest, Changes(block_9)];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    assert_answer(setup.block(5).await, &setup.chain.block(5), MISS);
    assert_eq!(setup.take_requests(), [1, 1, 0]);
}

/// Client software returns old receipts in two forms. Only one of them matches the hash.
#[tokio::test]
async fn test_receipts_with_a_status_before_byzantium() {
    let chain = Chain::BeforeByzantium;
    let behaviors = [Changes(with_status), Honest];
    let setup = Setup::new(chain, &behaviors, builder()).await;
    for number in 1..=3 {
        assert_answer(setup.block(number).await, &chain.block(number), MISS);
        assert_answer(setup.receipts(number).await, &chain.receipts(number), MISS);
    }
    setup.assert_penalized(&[false, false]).await;

    setup.cache.clear_cache().await;
    setup.stop(1).await;
    for number in 1..=3 {
        assert_answer(setup.block(number).await, &chain.block(number), MISS);
        let expected = changed(RECEIPTS, chain.receipts(number), with_status);
        assert_answer(setup.receipts(number).await, &expected, MISS);
    }
}

#[tokio::test]
async fn test_a_new_field_is_only_known_to_the_provider_that_goes_down() {
    fn without_new_field(method: &str, result: &mut Value) {
        if method == BY_NUMBER {
            result.as_object_mut().unwrap().remove("requestsHash").unwrap();
        }
    }
    let behaviors = [Changes(without_new_field), Honest];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
    setup.assert_penalized(&[false, false]).await;
    setup.cache.clear_cache().await;
    setup.stop(1).await;
    let expected = changed(BY_NUMBER, setup.chain.block(1), without_new_field);
    assert_answer(setup.block(1).await, &expected, MISS);
}

/// An answer that cannot be checked does not win against two providers that agree.
#[tokio::test]
async fn test_an_answer_that_cannot_be_checked_needs_a_third_opinion() {
    static EVADES: Behavior = Changes(evading);
    let behaviors = [Honest, OnlyReceipts(&EVADES), Honest];
    let chain = Chain::OtherReceipts;
    let setup = Setup::new(chain, &behaviors, builder()).await;
    setup.block(1).await;
    for _ in 0..2 {
        assert_answer(setup.receipts(1).await, &chain.receipts(1), MISS);
    }

    // Without a third one, nobody knows who is right, so this is not cached
    let setup = Setup::new(chain, &behaviors[..2], builder()).await;
    setup.block(1).await;
    let expected = changed(RECEIPTS, chain.receipts(1), evading);
    for _ in 0..2 {
        assert_answer(setup.receipts(1).await, &expected, MISS);
    }
    setup.assert_penalized(&[false, false]).await;
}

/// The others cannot confirm that the chain has other rules.
#[tokio::test]
async fn test_a_calculation_is_suspended_after_ten_blocks_without_a_match() {
    fn other_gas(_: &str, result: &mut Value) {
        result[0]["cumulativeGasUsed"] = json!("0x1");
    }
    static FAILS: Behavior = Status(500);
    static UNSUPPORTED: Behavior = Error(-32601, "the method does not exist");
    static OTHER_GAS: Behavior = Changes(other_gas);
    for (other, has_answer) in [(&FAILS, false), (&UNSUPPORTED, false), (&OTHER_GAS, true)] {
        let chain = Chain::OtherReceipts;
        let setup = Setup::new(chain, &[Honest, OnlyReceipts(other)], builder()).await;
        for number in 1..=12 {
            assert_answer(setup.block(number).await, &chain.block(number), MISS);
            // The tenth block ends it before the other one is asked, so that its answer is not
            // checked. Nobody knows which one is right, and it is not cached
            let expected = if number == 10 && has_answer {
                changed(RECEIPTS, chain.receipts(number), other_gas)
            } else {
                chain.receipts(number)
            };
            assert_answer(setup.receipts(number).await, &expected, MISS);
            if number > 10 {
                assert_answer(setup.receipts(number).await, &chain.receipts(number), FULL);
            }
        }
    }
}

#[tokio::test]
async fn test_nothing_is_suspended_if_only_matching_answers_are_wanted() {
    for behaviors in [&[Changes(wrong)][..], &[Changes(wrong), Changes(wrong)]] {
        let setup = Setup::new(Chain::Ethereum, behaviors, strict()).await;
        for number in 1..=15 {
            let error = setup.try_call(BY_NUMBER, json!([hex(number), true])).await.unwrap_err();
            assert!(error.contains("does not match"), "{error}");
        }
    }
}

#[tokio::test]
async fn test_two_others_are_asked_after_earlier_failures() {
    let behaviors = [Status(500), Status(500), Changes(wrong), Honest];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
}

/// The first provider is still working on the request when the second one sends a wrong answer.
#[tokio::test]
async fn test_a_slow_provider_is_not_asked_twice() {
    let behaviors = [Slow(700, &Honest), Changes(wrong)];
    let setup = Setup::new(Chain::Ethereum, &behaviors, with_hedging()).await;
    for _ in 0..20 {
        setup.upstreams.get_hedge_executor().record_latency("provider-0", 10);
    }
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
    assert_eq!(setup.take_requests(), [1, 1]);
}

#[tokio::test]
async fn test_a_provider_with_a_new_name_does_not_prove_itself_wrong() {
    let setup = Setup::new(Chain::Ethereum, &[Honest], builder()).await;
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
    setup.cache.clear_cache().await;
    let config = UpstreamConfig { name: "new-name".into(), ..setup.config(0, &setup.providers[0]) };
    assert!(setup.upstreams.update_upstream("provider-0", config));
    setup.upstream(0).health_check().await;
    setup.providers[0].set(Changes(wrong));
    let expected = changed(BY_NUMBER, setup.chain.block(1), wrong);
    assert_answer(setup.block(1).await, &expected, MISS);
    setup.assert_penalized(&[false]).await;
}

#[tokio::test]
async fn test_changed_withdrawals() {
    fn other_amount(_: &str, result: &mut Value) {
        result["withdrawals"][0]["amount"] = json!("0x1");
    }
    fn one_removed(_: &str, result: &mut Value) {
        result["withdrawals"].as_array_mut().unwrap().pop().unwrap();
    }
    fn emptied(_: &str, result: &mut Value) {
        result["withdrawals"] = json!([]);
    }
    for change in [other_amount as Change, one_removed, emptied] {
        for builder in [builder(), with_consensus()] {
            let behaviors = [Changes(change), Honest, Honest];
            let setup = Setup::new(Chain::Ethereum, &behaviors, builder).await;
            for status in [MISS, FULL] {
                assert_answer(setup.block(1).await, &setup.chain.block(1), status);
            }
            setup.assert_penalized(&[true, false, false]).await;
        }
    }
    // On other chains, an empty list says nothing
    for builder in [builder(), with_consensus()] {
        let setup = Setup::new(Chain::OpStack, &[Honest, Invents, Honest], builder).await;
        for status in [MISS, FULL] {
            assert_answer(setup.block(1).await, &setup.chain.block(1), status);
        }
        setup.assert_penalized(&[false; 3]).await;
    }
}

/// The two that agree were not asked first.
#[tokio::test]
async fn test_two_others_that_agree_win_on_a_chain_with_other_rules() {
    static WRONG: Behavior = Changes(wrong);
    let chain = Chain::OtherReceipts;
    let behaviors = [OnlyReceipts(&WRONG), Honest, Honest];
    let setup = Setup::new(chain, &behaviors, builder()).await;
    setup.block(1).await;
    assert_answer(setup.receipts(1).await, &chain.receipts(1), MISS);
}

/// Old receipts with a status do not match, but they are not wrong.
#[tokio::test]
async fn test_another_form_of_the_data_wins_in_consensus() {
    let chain = Chain::BeforeByzantium;
    let behaviors = [Changes(with_status), Changes(with_status), Honest];
    let expected = changed(RECEIPTS, chain.receipts(1), with_status);
    let setup = Setup::new(chain, &behaviors, with_consensus()).await;
    setup.block(1).await;
    // The answer that matches is preferred
    assert_answer(setup.receipts(1).await, &chain.receipts(1), MISS);
    setup.stop(2).await;
    assert_answer(setup.receipts(1).await, &expected, MISS);
    setup.assert_not_blamed(3);

    let enabled = ConsensusConfig { enabled: true, ..ConsensusConfig::default() };
    for config in [
        ConsensusConfig { failure_behavior: FailureBehavior::ReturnError, ..enabled.clone() },
        ConsensusConfig { dispute_behavior: DisputeBehavior::ReturnError, ..enabled },
    ] {
        let setup = Setup::new(chain, &behaviors, builder().consensus_config(config)).await;
        setup.block(1).await;
        assert_answer(setup.receipts(1).await, &expected, MISS);
    }
}

/// Nobody can say that the second answer is wrong, so it is better than an error.
#[tokio::test]
async fn test_another_form_of_the_data_wins_against_content_that_is_certainly_wrong() {
    let behaviors = [Changes(wrong), Changes(incomplete), Honest];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    let request = JsonRpcRequest::new(BY_NUMBER, Some(json!([hex(1), true])), json!(1));
    setup.upstream(2).send_request(&request).await.unwrap();
    setup.stop(2).await;
    let expected = changed(BY_NUMBER, setup.chain.block(1), incomplete);
    assert_answer(setup.block(1).await, &expected, MISS);
}

/// The first answer has another type of transactions, for which the calculation is still used.
#[tokio::test]
async fn test_two_providers_agree_although_the_calculation_is_suspended() {
    fn other_type(_: &str, result: &mut Value) {
        for receipt in result.as_array_mut().unwrap() {
            receipt["type"] = json!("0x1");
        }
    }
    static OTHER_TYPE: Behavior = Changes(other_type);
    let chain = Chain::OtherReceipts;
    let setup = Setup::new(chain, &[Honest; 3], builder()).await;
    for number in 1..=4 {
        setup.block(number).await;
        setup.receipts(number).await;
    }
    setup.providers[0].set(OnlyReceipts(&OTHER_TYPE));
    setup.block(5).await;
    assert_answer(setup.receipts(5).await, &chain.receipts(5), MISS);
}

/// The first answer is the reason that the calculation is suspended.
#[tokio::test]
async fn test_two_providers_agree_while_the_calculation_is_suspended() {
    static EVADES: Behavior = Changes(evading);
    static FAILS: Behavior = Error(-32601, "the method does not exist");
    let chain = Chain::OtherReceipts;
    let behaviors = [Honest, OnlyReceipts(&EVADES), OnlyReceipts(&FAILS)];
    let setup = Setup::new(chain, &behaviors, builder()).await;
    for number in 1..=9 {
        setup.block(number).await;
        setup.receipts(number).await;
    }
    setup.providers[2].set(Honest);
    setup.block(10).await;
    assert_answer(setup.receipts(10).await, &chain.receipts(10), MISS);
}

/// The first block is made up and has a header that matches, but not its withdrawals.
#[tokio::test]
async fn test_two_providers_agree_on_another_block_with_withdrawals() {
    fn invented(_: &str, result: &mut Value) {
        let mut data = data(Chain::Ethereum, Invents, 1);
        data.block["withdrawals"].as_array_mut().unwrap().pop().unwrap();
        *result = data.block;
    }
    for builder in [builder(), strict()] {
        let behaviors = [Changes(invented), Honest, Honest];
        let setup = Setup::new(Chain::Ethereum, &behaviors, builder).await;
        for status in [MISS, FULL] {
            assert_answer(setup.block(1).await, &setup.chain.block(1), status);
        }
    }
    // One is not enough. The first one can be from a chain that stores something else there
    let behaviors = [Changes(invented), Honest];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    let expected = changed(BY_NUMBER, setup.chain.block(1), invented);
    assert_answer(setup.block(1).await, &expected, MISS);
}

/// The first two have failed already, so only the last one can help.
#[tokio::test]
async fn test_providers_that_failed_are_not_asked_again() {
    // They are still healthy after this error
    let fails = Error(-32601, "the method does not exist");
    let behaviors = [fails, fails, Changes(wrong)];
    let mut setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    // Nobody knows yet that it has the block, only that it is slower than the others
    let provider = Provider::start(setup.chain, Slow(50, &Honest)).await;
    setup.upstreams.add_upstream(setup.config(3, &provider));
    setup.providers.push(provider);
    let request = JsonRpcRequest::new("eth_chainId", None, json!(1));
    for _ in 0..5 {
        setup.upstream(3).send_request(&request).await.unwrap();
    }
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
    let requests = setup.providers[0].requests.lock().unwrap().clone();
    assert_eq!(requests.iter().filter(|method| *method == BY_NUMBER).count(), 1);
}

/// Another request shows this while the others are asked.
#[tokio::test]
async fn test_the_first_answer_becomes_certainly_wrong() {
    let behaviors = [Changes(wrong), Slow(500, &Null), Null];
    let setup = Setup::new(Chain::Ethereum, &behaviors, builder()).await;
    let request = JsonRpcRequest::new(BY_NUMBER, Some(json!([hex(1), true])), json!(1));
    let other_request = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        setup.providers[2].set(Honest);
        setup.upstream(2).send_request(&request).await.unwrap();
        setup.providers[2].set(Null);
    };
    let first = setup.try_call(BY_NUMBER, json!([hex(1), true]));
    let (answer, ()) = futures::join!(first, other_request);
    let error = answer.unwrap_err();
    assert!(error.contains("does not match"), "{error}");
}

#[tokio::test]
async fn test_consensus_does_not_wait_for_a_silent_provider_on_a_chain_with_other_rules() {
    let behaviors = [Honest, Honest, Slow(8000, &Honest)];
    let setup = Setup::new(Chain::OtherHeader, &behaviors, with_consensus()).await;
    let start = Instant::now();
    assert_answer(setup.block(1).await, &setup.chain.block(1), MISS);
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
}

/// The invented block is the only one that matches, but nobody confirms it.
#[tokio::test]
async fn test_another_block_that_nobody_confirms_is_not_cached() {
    let behaviors = [Honest, Invents, Status(500)];
    let setup = Setup::new(Chain::OtherHeader, &behaviors, builder()).await;
    let invented = data(setup.chain, Invents, 1).block;
    for _ in 0..2 {
        assert_answer(setup.block(1).await, &invented, MISS);
    }
}

/// Pseudo-random numbers that are the same in every run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        // SplitMix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mixed = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn choose<T: Copy>(&mut self, items: &[T]) -> T {
        let index = self.next() % u64::try_from(items.len()).unwrap();
        items[usize::try_from(index).unwrap()]
    }
}

/// Returns the data in another form, as some client software does. It is right, but does not match.
fn incomplete(method: &str, result: &mut Value) {
    if method == RECEIPTS && result[0].get("root").is_some() {
        with_status(method, result);
    } else if method == BY_NUMBER || method == BY_HASH {
        result.as_object_mut().unwrap().remove("requestsHash");
    }
}

fn other_withdrawals(method: &str, result: &mut Value) {
    let Some(withdrawals) = result.get_mut("withdrawals").filter(|_| method != RECEIPTS) else {
        return;
    };
    let withdrawals = withdrawals.as_array_mut().unwrap();
    if withdrawals.pop().is_none() {
        withdrawals.push(TEMPLATE["block"]["withdrawals"][0].clone());
    }
}

fn no_receipts(method: &str, result: &mut Value) {
    if method == RECEIPTS {
        *result = json!([]);
    }
}

const NOT_HONEST: [(&str, Behavior); 12] = [
    ("wrong", Changes(wrong)),
    ("wrong as well", Changes(wrong_as_well)),
    ("evading", Changes(evading)),
    ("inventing", Invents),
    ("incomplete", Changes(incomplete)),
    ("other withdrawals", Changes(other_withdrawals)),
    ("empty receipts", Changes(no_receipts)),
    ("lagging", Lags(&Honest)),
    ("lagging liar", Lags(&Changes(wrong))),
    ("nothing", Null),
    ("failing", Status(500)),
    ("no receipts", OnlyReceipts(&Error(-32601, "the method does not exist"))),
];

const CHAINS: [Chain; 5] = [
    Chain::Ethereum,
    Chain::OpStack,
    Chain::OtherReceipts,
    Chain::OtherHeader,
    Chain::BeforeByzantium,
];

const STRATEGIES: [&str; 4] = ["time", "score", "hedging", "consensus"];

fn builder_for(strategy: &str) -> UpstreamManagerBuilder {
    let [time, score, _] = strategies();
    match strategy {
        "time" => time,
        "score" => score,
        "hedging" => with_hedging(),
        _ => with_consensus(),
    }
}

/// Fields that are `null` are the same as missing ones, also for consensus.
fn without_null(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let fields = fields.into_iter().filter(|(_, value)| !value.is_null());
            fields.map(|(name, value)| (name, without_null(value))).collect()
        }
        Value::Array(list) => list.into_iter().map(without_null).collect(),
        value => value,
    }
}

fn data_in(answer: &Result<JsonRpcResponse, String>) -> Option<Value> {
    let result = answer.as_ref().ok().and_then(|response| response.result.clone());
    result.filter(|result| !result.is_null())
}

/// Two honest providers win, whatever the third one sends and whoever is asked first. The only
/// exception is an answer without a visible difference: then nobody else is asked, unless there is
/// consensus.
async fn check_majority(
    chain: Chain,
    (name, behavior): (&str, Behavior),
    position: usize,
    strategy: &str,
) -> usize {
    let mut behaviors = [Honest; 3];
    behaviors[position] = behavior;
    let builder = if strategy == "hedging" {
        // Late enough that the second one is only asked because of the first answer
        let (enabled, min_delay_ms, max_delay_ms) = (true, 5000, 5000);
        let config = HedgeConfig { enabled, min_delay_ms, max_delay_ms, ..HedgeConfig::default() };
        builder().hedge_config(config)
    } else {
        builder_for(strategy)
    };
    let setup = Setup::new(chain, &behaviors, builder).await;
    let mut checks = 0;
    for (method, number, param) in [
        (BY_NUMBER, 1, hex(1)),
        (RECEIPTS, 1, hex(1)),
        (BY_NUMBER, TIP, "latest".to_string()),
        (RECEIPTS, TIP, hex(TIP)),
    ] {
        let context = format!("{chain:?}, {name} at {position}, {strategy}, {method} {param}");
        let params = if method == RECEIPTS {
            json!([param])
        } else {
            json!([param, true])
        };
        setup.take_requests();
        let answer = setup.try_call(method, params).await;
        let requests = setup.take_requests();
        let others: usize = requests
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != position)
            .map(|(_, n)| n)
            .sum();
        if strategy != "consensus" && others == 0 {
            continue;
        }
        let expected = |number| {
            let data = chain.data(number);
            without_null(if method == RECEIPTS {
                data.receipts
            } else {
                data.block
            })
        };
        let found = without_null(data_in(&answer).unwrap_or_default());
        // A provider that lags behind is not wrong about the latest block
        let is_older = param == "latest" && name == "lagging" && found == expected(TIP - 1);
        assert!(found == expected(number) || is_older, "{context}");
        checks += 1;
    }
    for (index, behavior) in behaviors.iter().enumerate() {
        let is_right = matches!(behavior, Honest | Lags(Honest)) || name == "incomplete";
        let upstream = setup.upstream(index);
        assert!(
            !is_right || !upstream.should_be_avoided(),
            "{index} is blamed: {chain:?}, {name} at {position}, {strategy}"
        );
    }
    checks
}

#[tokio::test]
async fn test_two_honest_providers_win_in_all_combinations() {
    let mut combinations = Vec::new();
    for chain in CHAINS {
        for third in NOT_HONEST {
            for position in 0..3 {
                for strategy in STRATEGIES {
                    combinations.push((chain, third, position, strategy));
                }
            }
        }
    }
    let count = combinations.len();
    let checks: usize = futures::stream::iter(combinations)
        .map(|(chain, third, position, strategy)| check_majority(chain, third, position, strategy))
        .buffer_unordered(8)
        .fold(0, |sum, checks| std::future::ready(sum + checks))
        .await;
    // Four requests for each. Some are left out because only the third one was asked
    assert!(checks > count * 7 / 2, "only {checks} checks for {count} combinations");
}

fn check_with(
    verifier: &Verifier,
    chain: Chain,
    provider: usize,
    (method, params): (&str, &Value),
    result: &Value,
) -> Outcome {
    let request = JsonRpcRequest::new(method, Some(params.clone()), json!(1));
    let requested = Requested::by(&request).unwrap();
    verifier
        .check(chain.id(), &provider.to_string().into(), requested, result)
        .outcome
}

/// Lets a new verifier know the header that these receipts belong to.
fn teach_header(verifier: &Verifier, chain: Chain, receipts: &Value) {
    if let Some(number) = receipts.get(0).and_then(|receipt| receipt["blockNumber"].as_str()) {
        let number = u64::from_str_radix(&number[2..], 16).unwrap();
        let params = json!([hex(number), true]);
        let _ = check_with(verifier, chain, 9, (BY_NUMBER, &params), &chain.block(number));
    }
}

/// Returns what a provider sends as an answer to this request, if it has the data.
fn result_of(chain: Chain, behavior: Behavior, method: &str, params: &Value) -> Option<Value> {
    match reply(chain, behavior, &json!({"method": method, "params": params})).0 {
        Reply::Result(result) => Some(result).filter(|result| !result.is_null()),
        _ => None,
    }
}

/// Returns whether each of the current answers is certainly wrong: another provider has or had
/// content in the same form that matches the same hash.
fn are_all_wrong(
    chain: Chain,
    original: &[Behavior],
    current: &[Behavior],
    method: &str,
    params: &Value,
) -> bool {
    let verifier = Verifier::default();
    let request = (method, params);
    for (index, behavior) in original.iter().enumerate() {
        if let Some(result) = result_of(chain, *behavior, method, params) {
            teach_header(&verifier, chain, &result);
            let _ = check_with(&verifier, chain, index, request, &result);
        }
    }
    let answers: Vec<_> = current
        .iter()
        .enumerate()
        .filter_map(|(index, behavior)| Some((index, result_of(chain, *behavior, method, params)?)))
        .collect();
    answers.iter().all(|(index, result)| {
        let outcome = check_with(&verifier, chain, *index, request, result);
        matches!(outcome, Outcome::Mismatch(mismatch) if mismatch.is_wrong)
    })
}

/// How often each check of the random test was done.
#[derive(Debug, Default, Clone, Copy)]
struct Counts {
    answers: usize,
    errors: usize,
    cached: usize,
    blame: usize,
}

/// Sends some requests to three providers that behave in random ways, with and without the check.
/// One of them can go down in the middle.
async fn run_scenario(seed: u64) -> Counts {
    let mut counts = Counts::default();
    let mut random = Random(seed);
    let chain = random.choose(&CHAINS);
    let providers = [(); 3].map(|()| {
        let other = random.choose(&NOT_HONEST);
        random.choose(&[("honest", Honest), other, other])
    });
    let names = providers.map(|(name, _)| name);
    let original = providers.map(|(_, behavior)| behavior);
    let strategy = random.choose(&STRATEGIES);
    let goes_down = random.choose(&[None, Some(0), Some(1), Some(2)]);
    let scenario = format!("seed {seed}: {chain:?}, {names:?}, {strategy}, down: {goes_down:?}");
    let builder = |enabled| {
        let config = VerificationConfig { enabled, ..VerificationConfig::default() };
        builder_for(strategy).verification_config(config)
    };
    let checked = Setup::new(chain, &original, builder(true)).await;
    let unchecked = Setup::new(chain, &original, builder(false)).await;
    let mut current = original;

    // Not more than two blocks, so that nothing is suspended
    let requests = [
        (BY_NUMBER, json!([hex(1), true])),
        (RECEIPTS, json!([hex(1)])),
        (BY_NUMBER, json!([hex(TIP), true])),
        (BY_NUMBER, json!(["latest", true])),
        (RECEIPTS, json!([hex(TIP)])),
        (BY_HASH, json!([chain.block(1)["hash"], true])),
    ];
    for step in 0..6 {
        if let Some(index) = goes_down.filter(|_| step == 3) {
            current[index] = Status(500);
            for setup in [&checked, &unchecked] {
                setup.providers[index].set(Status(500));
                setup.stop(index).await;
                // Otherwise the cache would answer
                setup.cache.clear_cache().await;
            }
        }
        let (method, params) = &requests[random.choose(&[0, 1, 2, 3, 4, 5])];
        let context = format!("{scenario}, step {step}, {method} {}", params[0]);
        let with_check = checked.try_call(method, params.clone()).await;
        let without_check = unchecked.try_call(method, params.clone()).await;

        // If the first provider has no data, only one other is asked, and nobody for the latest
        // block. This is the same without the check, but the first one is not always the same
        let is_latest = params[0] == "latest";
        let has_failing = names.contains(&"failing") ||
            names.contains(&"no receipts") ||
            current.iter().any(|behavior| matches!(behavior, Status(_)));
        let can_be_missing = names.contains(&"nothing") && (is_latest || has_failing);

        // 1. There is an answer if there is one without the check, unless it is certainly wrong
        let is_mismatch = with_check.as_ref().is_err_and(|error| error.contains("does not match"));
        if is_mismatch {
            let is_right = are_all_wrong(chain, &original, &current, method, params);
            assert!(is_right, "the answer is not certainly wrong: {context}");
            counts.errors += 1;
        } else if data_in(&without_check).is_some() && !can_be_missing {
            assert!(data_in(&with_check).is_some(), "no answer: {context}: {with_check:?}");
            counts.answers += 1;
        }

        // 2. The cache has no content with a difference
        let again = checked.try_call(method, params.clone()).await;
        if let Ok(JsonRpcResponse { cache_status: Some(CacheStatus::Full), .. }) = &again {
            let result = data_in(&again).unwrap();
            let verifier = Verifier::default();
            teach_header(&verifier, chain, &result);
            let outcome = check_with(&verifier, chain, 0, (method, params), &result);
            assert!(!matches!(outcome, Outcome::Mismatch(_)), "cached: {context}: {outcome:?}");
            counts.cached += 1;
        }
    }

    // 3. Nobody is blamed for right data, and nobody is taken out of service
    for (index, name) in names.iter().enumerate().filter(|(index, _)| goes_down != Some(*index)) {
        let upstream = checked.upstream(index);
        if matches!(*name, "honest" | "lagging" | "incomplete") {
            let is_blamed = upstream.should_be_avoided() || upstream.failed_requests() > 0;
            assert!(!is_blamed, "provider {index} is blamed: {scenario}");
            counts.blame += 1;
        }
        if !matches!(*name, "failing" | "no receipts") {
            assert_eq!(upstream.get_circuit_breaker_failure_count().await, 0, "{scenario}");
        }
    }
    counts
}

#[tokio::test]
async fn test_random_combinations_of_providers() {
    // More than these take too long for every run
    let seeds = std::env::var("PRISM_TEST_SEEDS").ok().and_then(|count| count.parse().ok());
    let first = std::env::var("PRISM_TEST_FIRST_SEED").ok().and_then(|seed| seed.parse().ok());
    let first = first.unwrap_or(0_u64);
    let counts = futures::stream::iter(first..first + seeds.unwrap_or(200_u64))
        .map(run_scenario)
        .buffer_unordered(8)
        .fold(Counts::default(), |sum, counts| {
            std::future::ready(Counts {
                answers: sum.answers + counts.answers,
                errors: sum.errors + counts.errors,
                cached: sum.cached + counts.cached,
                blame: sum.blame + counts.blame,
            })
        })
        .await;
    println!("{counts:?}");
    let Counts { answers, errors, cached, blame } = counts;
    assert!(answers > 300 && errors > 3 && cached > 100 && blame > 100, "{counts:?}");
}

/// Announces this block to everybody who connects.
async fn announce(block: Value) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let request = socket.next().await.unwrap().unwrap();
        let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
        let confirmation = json!({"jsonrpc": "2.0", "id": request["id"], "result": "0x1"});
        let mut head = block;
        head.as_object_mut().unwrap().remove("transactions");
        let head = json!({"jsonrpc": "2.0", "method": "eth_subscription", "params": {
            "subscription": "0x1", "result": head
        }});
        for message in [confirmation, head] {
            socket.send(Message::Text(message.to_string().into())).await.unwrap();
        }
        while let Some(Ok(_)) = socket.next().await {}
    });
    url
}

#[tokio::test]
async fn test_a_new_block_is_only_stored_if_it_matches_the_announced_hash() {
    static WRONG: Behavior = Changes(wrong);
    for (behavior, expected) in [
        (Honest, [true; 4]),
        (Changes(wrong), [false; 4]),
        // The block itself is right
        (OnlyReceipts(&WRONG), [true, true, false, false]),
    ] {
        let block = Chain::Ethereum.block(TIP);
        let provider = Provider::start(Chain::Ethereum, behavior).await;
        let config = AppConfig {
            upstreams: UpstreamsConfig {
                providers: vec![UpstreamProvider {
                    name: "provider".to_string(),
                    chain_id: 1,
                    https_url: provider.url.clone(),
                    wss_url: Some(announce(block.clone()).await),
                    weight: 1,
                    timeout_seconds: 5,
                    circuit_breaker_threshold: 2,
                    circuit_breaker_timeout_seconds: 1,
                }],
                ..UpstreamsConfig::default()
            },
            ..AppConfig::default()
        };
        let runtime = PrismRuntimeBuilder::new()
            .with_config(config)
            .enable_websocket_subscriptions()
            .build()
            .unwrap();
        let has_finished = || {
            let requests = provider.requests.lock().unwrap();
            requests.iter().any(|method| method == RECEIPTS) ||
                (!expected[0] && !requests.is_empty())
        };
        let loaded = tokio::time::timeout(Duration::from_secs(5), async {
            while !has_finished() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        assert!(loaded.await.is_ok(), "the block was not requested");
        tokio::time::sleep(Duration::from_millis(300)).await;

        let cache = runtime.cache_manager();
        let transaction = block["transactions"][3]["hash"].as_str().unwrap();
        let transaction = parse_hex_array(transaction).unwrap();
        let filter = LogFilter::new(TIP, TIP);
        let stored = [
            cache.get_block_by_number(TIP).is_some(),
            cache.get_transaction(&transaction).is_some(),
            cache.get_receipt(&transaction).is_some(),
            cache.log_cache.query_logs(&filter, TIP + 100).await.1.is_empty(),
        ];
        assert_eq!(stored, expected);
        runtime.shutdown().await;
    }
}
