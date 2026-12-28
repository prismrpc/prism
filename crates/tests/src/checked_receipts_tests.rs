//! Integration tests for single receipts and logs that are compared with the receipts of the block.

use axum::{routing::post, Json, Router};
use prism_core::{
    alerts::AlertManager,
    cache::{CacheManager, CacheManagerConfig},
    chain::ChainState,
    metrics::MetricsCollector,
    proxy::ProxyEngine,
    types::{JsonRpcRequest, UpstreamConfig},
    upstream::{UpstreamManager, UpstreamManagerBuilder},
    utils::hex_buffer::format_hash32,
    verification::{block_hash, VerificationConfig},
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex,
    },
};

const RECEIPT: &str = "eth_getTransactionReceipt";
const LOGS: &str = "eth_getLogs";
const ALL_RECEIPTS: &str = "eth_getBlockReceipts";

/// The newest block.
const TIP: u64 = 200;

static TEMPLATE: LazyLock<Value> = LazyLock::new(|| {
    let json = include_str!("../../prism-core/src/verification/test_data/hoodi-1049850.json");
    serde_json::from_str(json).unwrap()
});

fn hex(number: u64) -> String {
    format!("{number:#x}")
}

/// The first block that providers can have.
const FIRST: u64 = 90;

/// From this block on, there is a second chain.
const FORK: u64 = 192;

/// The blocks with full transactions and their receipts, on both chains. All of them have the same
/// transactions, except for every fifth one, which is empty.
static CHAINS: LazyLock<[Vec<(Value, Value)>; 2]> = LazyLock::new(|| [chain(false), chain(true)]);

fn chain(is_fork: bool) -> Vec<(Value, Value)> {
    let mut parent = json!(format_hash32(&[1; 32]));
    let blocks = (FIRST..=TIP).map(|number| {
        let (mut block, mut receipts) = (TEMPLATE["block"].clone(), TEMPLATE["receipts"].clone());
        block["number"] = json!(hex(number));
        block["parentHash"] = parent.clone();
        if is_fork && number >= FORK {
            block["extraData"] = json!("0x12");
        }
        if number % 5 == 0 {
            let empty = "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421";
            block["transactionsRoot"] = json!(empty);
            block["receiptsRoot"] = json!(empty);
            block["logsBloom"] = json!(format!("0x{}", "00".repeat(256)));
            block["transactions"] = json!([]);
            receipts = json!([]);
        }
        let hash = format_hash32(&block_hash(&block).unwrap());
        let set = |item: &mut Value| {
            item["blockHash"] = json!(hash);
            item["blockNumber"] = json!(hex(number));
        };
        block["hash"] = json!(hash);
        parent = json!(hash);
        block["transactions"].as_array_mut().unwrap().iter_mut().for_each(set);
        for receipt in receipts.as_array_mut().unwrap() {
            set(receipt);
            receipt["logs"].as_array_mut().unwrap().iter_mut().for_each(set);
        }
        (block, receipts)
    });
    blocks.collect()
}

fn data_on(is_fork: bool, number: u64) -> (Value, Value) {
    CHAINS[usize::from(is_fork)][usize::try_from(number - FIRST).unwrap()].clone()
}

fn data(number: u64) -> (Value, Value) {
    data_on(false, number)
}

fn logs_of(number: u64) -> Vec<Value> {
    logs_on(false, number)
}

fn logs_on(is_fork: bool, number: u64) -> Vec<Value> {
    let receipts = data_on(is_fork, number).1;
    let receipts = receipts.as_array().unwrap().iter();
    receipts
        .flat_map(|receipt| receipt["logs"].as_array().unwrap().clone())
        .collect()
}

/// The transaction that tests ask for is in this block.
const BLOCK: u64 = 101;

/// Has logs.
fn receipt() -> Value {
    let receipts = data(BLOCK).1;
    let mut all = receipts.as_array().unwrap().iter();
    all.find(|receipt| receipt["logs"][0].is_object()).unwrap().clone()
}

/// Says for a block number if the provider has the block of the second chain.
type HasFork = Arc<dyn Fn(u64) -> bool + Send + Sync>;

fn answer(request: &Value, has_fork: &HasFork) -> Value {
    let params = &request["params"];
    let read = |text: &str| u64::from_str_radix(text.strip_prefix("0x").unwrap(), 16).unwrap();
    let find = || {
        let param = params[0].get("blockHash").unwrap_or(&params[0]);
        let text = param.as_str().unwrap();
        if text.len() == 66 {
            let mut all = CHAINS.iter().flatten();
            return all.find(|(block, _)| block["hash"] == *param).cloned();
        }
        // For a tag, the newest one
        let number = if text.starts_with("0x") {
            read(text)
        } else {
            TIP
        };
        (FIRST..=TIP).contains(&number).then(|| data_on(has_fork(number), number))
    };
    match request["method"].as_str().unwrap() {
        "eth_blockNumber" => json!(hex(TIP)),
        RECEIPT if params[0] == receipt()["transactionHash"] => receipt(),
        "eth_getBlockByNumber" | "eth_getBlockByHash" => {
            let Some((mut block, _)) = find() else {
                return Value::Null;
            };
            if params[1] == false {
                for transaction in block["transactions"].as_array_mut().unwrap() {
                    *transaction = transaction["hash"].take();
                }
            }
            block
        }
        ALL_RECEIPTS => find().map_or(Value::Null, |(_, receipts)| receipts),
        // Near the second chain, the right ones. Other tests only use them if they are wrong
        LOGS if params[0]["address"].is_null() &&
            read(params[0]["toBlock"].as_str().unwrap()) >= FORK =>
        {
            let range = read(params[0]["fromBlock"].as_str().unwrap())..=
                read(params[0]["toBlock"].as_str().unwrap()).min(TIP);
            // One answer is always from one chain
            let is_fork = has_fork(*range.end());
            range.flat_map(|number| logs_on(is_fork, number)).collect()
        }
        LOGS => json!([{"address": "unchecked"}]),
        _ => Value::Null,
    }
}

/// Changes the result of a method.
type Change = fn(&str, &mut Value);

fn honest(_: &str, _: &mut Value) {}

struct Setup {
    engine: ProxyEngine,
    upstreams: Arc<UpstreamManager>,
    requests: Arc<Mutex<BTreeMap<String, usize>>>,
}

impl Setup {
    async fn new(config: VerificationConfig, providers: &[Change]) -> Self {
        let same_chain = |change: &Change| (*change, Arc::new(|_| false) as HasFork);
        Self::with_forks(config, providers.iter().map(same_chain).collect()).await
    }

    async fn with_forks(config: VerificationConfig, providers: Vec<(Change, HasFork)>) -> Self {
        let state = Arc::new(ChainState::new());
        let _ = state.update_tip_simple(TIP).await;
        let cache = CacheManager::new(&CacheManagerConfig::default(), state.clone()).unwrap();
        let builder = UpstreamManagerBuilder::new().verification_config(config);
        let upstreams = Arc::new(builder.chain_state(state).build().unwrap());
        let requests = Arc::<Mutex<BTreeMap<String, usize>>>::default();
        for (index, (change, has_fork)) in providers.into_iter().enumerate() {
            let url = Self::start(change, has_fork, Arc::clone(&requests)).await;
            upstreams.add_upstream(UpstreamConfig {
                name: format!("provider-{index}").into(),
                url,
                chain_id: 1,
                // The first one is preferred
                weight: 1_000_000 / 1000_u32.pow(u32::try_from(index).unwrap()),
                ..UpstreamConfig::default()
            });
            let all = upstreams.get_all_upstreams();
            all[index].health_check().await;
        }
        requests.lock().unwrap().clear();
        let engine = ProxyEngine::new(
            Arc::new(cache),
            Arc::clone(&upstreams),
            Arc::new(MetricsCollector::new().unwrap()),
            Arc::new(AlertManager::new()),
        );
        Self { engine, upstreams, requests }
    }

    async fn start(
        change: Change,
        has_fork: HasFork,
        requests: Arc<Mutex<BTreeMap<String, usize>>>,
    ) -> String {
        let respond = move |Json(request): Json<Value>| {
            let method = request["method"].as_str().unwrap().to_string();
            let mut result = answer(&request, &has_fork);
            change(&method, &mut result);
            *requests.lock().unwrap().entry(method).or_default() += 1;
            async move { Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result})) }
        };
        let app = Router::new().route("/", post(respond));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let request = JsonRpcRequest::new(method, Some(params), json!(1));
        let response = self.engine.process_request(request).await;
        let response = response.map_err(|error| error.to_string())?;
        assert!(response.error.is_none(), "{:?}", response.error);
        Ok(response.result.unwrap_or_default())
    }

    async fn receipt(&self) -> Result<Value, String> {
        self.call(RECEIPT, json!([receipt()["transactionHash"]])).await
    }

    async fn logs(&self, filter: Value) -> Result<Value, String> {
        self.call(LOGS, json!([filter])).await
    }

    fn take_requests(&self) -> BTreeMap<String, usize> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }

    fn is_avoided(&self, index: usize) -> bool {
        self.upstreams.get_all_upstreams()[index].should_be_avoided()
    }
}

fn with_receipts() -> VerificationConfig {
    VerificationConfig { receipts: true, ..VerificationConfig::default() }
}

fn with_logs() -> VerificationConfig {
    VerificationConfig { logs: true, ..VerificationConfig::default() }
}

/// Compares the fields that the expected value has. The cache leaves out some that are optional.
fn assert_same(found: &Value, expected: &Value) {
    for field in ["transactionHash", "status", "blockHash", "gasUsed", "address", "topics", "data"]
    {
        assert_eq!(found[field], expected[field], "{field}");
    }
}

/// Changes a receipt or a log, but nothing that is checked anyway.
fn wrong_receipt(method: &str, result: &mut Value) {
    if method == RECEIPT {
        result["status"] = json!("0x0");
        result["logs"] = json!([]);
    }
}

/// Also changes all receipts of the block.
fn wrong_receipts(method: &str, result: &mut Value) {
    wrong_receipt(method, result);
    if method == ALL_RECEIPTS && result[0].is_object() {
        result[0]["status"] = json!("0x0");
        result
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .for_each(|receipt| receipt["logs"] = json!([]));
    }
}

fn without_block_receipts(method: &str, result: &mut Value) {
    if method == ALL_RECEIPTS {
        *result = Value::Null;
    }
}

/// Says that the transaction is in another block.
fn other_block(method: &str, result: &mut Value) {
    if method == RECEIPT {
        let (block, _) = data(BLOCK - 1);
        result["blockNumber"] = block["number"].clone();
        result["blockHash"] = block["hash"].clone();
    }
}

#[tokio::test]
async fn test_a_receipt_comes_from_its_block() {
    let setup = Setup::new(with_receipts(), &[honest]).await;
    assert_same(&setup.receipt().await.unwrap(), &receipt());
    let requests = setup.take_requests();
    assert_eq!(requests[RECEIPT], 1);
    assert_eq!(requests["eth_getBlockByNumber"], 1);
    assert_eq!(requests[ALL_RECEIPTS], 1);

    // Now the cache has all receipts of the block
    let receipts = data(BLOCK).1;
    for other in receipts.as_array().unwrap() {
        let found = setup.call(RECEIPT, json!([other["transactionHash"]])).await.unwrap();
        assert_same(&found, other);
    }
    assert!(setup.take_requests().is_empty());
}

#[tokio::test]
async fn test_a_wrong_receipt_is_replaced_and_its_provider_is_blamed() {
    let setup = Setup::new(with_receipts(), &[wrong_receipt, honest]).await;
    assert_same(&setup.receipt().await.unwrap(), &receipt());
    assert!(setup.is_avoided(0) && !setup.is_avoided(1));

    // All that is needed for the check can be from the same provider
    let setup = Setup::new(with_receipts(), &[wrong_receipt]).await;
    assert_same(&setup.receipt().await.unwrap(), &receipt());

    // The setting is off
    let setup = Setup::new(VerificationConfig::default(), &[wrong_receipt]).await;
    assert_eq!(setup.receipt().await.unwrap()["status"], json!("0x0"));
}

#[tokio::test]
async fn test_there_is_an_error_if_only_wrong_receipts_exist() {
    for change in [wrong_receipts as Change, other_block] {
        let setup = Setup::new(with_receipts(), &[change]).await;
        let error = setup.receipt().await.unwrap_err();
        assert!(error.contains("No provider has an answer that matches block"), "{error}");
    }
    for change in [wrong_receipts as Change, other_block] {
        let setup = Setup::new(with_receipts(), &[change, honest]).await;
        assert_same(&setup.receipt().await.unwrap(), &receipt());
    }
}

#[tokio::test]
async fn test_unchecked_receipts_are_returned_but_not_cached() {
    let setup = Setup::new(with_receipts(), &[without_block_receipts]).await;
    for _ in 0..2 {
        assert_same(&setup.receipt().await.unwrap(), &receipt());
        assert_eq!(setup.take_requests()[RECEIPT], 1);
    }
    let missing = json!([format_hash32(&[9; 32])]);
    assert_eq!(setup.call(RECEIPT, missing).await.unwrap(), Value::Null);
}

#[tokio::test]
async fn test_logs_come_from_the_receipts() {
    let setup = Setup::new(with_logs(), &[honest]).await;
    let expected: Vec<_> = (99..=103).flat_map(logs_of).collect();
    assert!(expected.len() > 5);
    let range = json!({"fromBlock": hex(99), "toBlock": hex(103)});
    let found = setup.logs(range.clone()).await.unwrap();
    let found = found.as_array().unwrap();
    assert_eq!(found.len(), expected.len());
    for (found, expected) in found.iter().zip(&expected) {
        assert_same(found, expected);
        assert_eq!(found["logIndex"], expected["logIndex"]);
    }
    let requests = setup.take_requests();
    assert!(!requests.contains_key(LOGS));
    // Not for the empty block
    assert_eq!(requests[ALL_RECEIPTS], 4);

    // From the cache
    let again = setup.logs(range).await.unwrap();
    assert_eq!(again.as_array().unwrap().len(), expected.len());
    assert!(setup.take_requests().is_empty());
}

#[tokio::test]
async fn test_all_kinds_of_filters() {
    let setup = Setup::new(with_logs(), &[honest]).await;
    let first = logs_of(BLOCK)[0].clone();
    let (block, _) = data(BLOCK);
    let same = |log: &&Value| log["address"] == first["address"];
    let count = logs_of(BLOCK).iter().filter(same).count();
    let zero = format!("0x{}", "00".repeat(20));
    for filter in [
        json!({"blockHash": block["hash"], "address": first["address"]}),
        json!({"fromBlock": hex(BLOCK), "toBlock": hex(BLOCK), "address": first["address"]}),
        json!({"fromBlock": hex(BLOCK), "toBlock": hex(BLOCK), "address": [zero, first["address"]]}),
    ] {
        let found = setup.logs(filter.clone()).await.unwrap();
        assert_eq!(found.as_array().unwrap().len(), count, "{filter}");
        assert_same(&found[0], &first);
    }
    // The newest block is empty
    assert_eq!(setup.logs(json!({"address": first["address"]})).await.unwrap(), json!([]));
    setup.take_requests();

    // The header says that there are none
    let none = json!({"fromBlock": hex(150), "toBlock": hex(159), "address": zero});
    assert_eq!(setup.logs(none).await.unwrap(), json!([]));
    assert_eq!(setup.take_requests(), BTreeMap::from([("eth_getBlockByNumber".into(), 10)]));
}

#[tokio::test]
async fn test_wrong_logs_are_never_returned() {
    let range = json!({"fromBlock": hex(BLOCK), "toBlock": hex(BLOCK)});
    let setup = Setup::new(with_logs(), &[wrong_receipts]).await;
    let error = setup.logs(range.clone()).await.unwrap_err();
    assert!(error.contains("No provider has an answer that matches block"), "{error}");

    let setup = Setup::new(with_logs(), &[wrong_receipts, honest]).await;
    let found = setup.logs(range).await.unwrap();
    assert_eq!(found.as_array().unwrap().len(), logs_of(BLOCK).len());
}

#[tokio::test]
async fn test_other_log_requests_are_answered_as_usual_and_not_cached() {
    let unchecked = json!([{"address": "unchecked"}]);
    let setup =
        Setup::new(VerificationConfig { max_log_blocks: 3, ..with_logs() }, &[honest]).await;
    for (from, to) in [(100, 103), (TIP - 1, TIP + 1)] {
        let filter = json!({"fromBlock": hex(from), "toBlock": hex(to), "address": []});
        assert_eq!(setup.logs(filter).await.unwrap(), unchecked, "{from}-{to}");
    }
    let setup = Setup::new(with_logs(), &[without_block_receipts]).await;
    for _ in 0..2 {
        let range = json!({"fromBlock": hex(BLOCK), "toBlock": hex(BLOCK)});
        assert_eq!(setup.logs(range).await.unwrap(), unchecked);
        assert_eq!(setup.take_requests()[LOGS], 1);
    }
}

/// Says that the transaction is in a block that nobody has.
fn missing_block(method: &str, result: &mut Value) {
    wrong_receipt(method, result);
    if method == RECEIPT {
        result["blockNumber"] = json!("0xffffffff");
    }
}

fn without_block_number(method: &str, result: &mut Value) {
    wrong_receipt(method, result);
    if method == RECEIPT {
        result["blockNumber"] = Value::Null;
    }
}

/// Changes all receipts, and adds something so that nobody can check them.
fn unknown_field_in_receipts(method: &str, result: &mut Value) {
    wrong_receipts(method, result);
    if method == ALL_RECEIPTS && result[0].is_object() {
        result[0]["unknown"] = json!("0x1");
    }
}

fn unknown_field_in_block(method: &str, result: &mut Value) {
    wrong_receipts(method, result);
    if method.starts_with("eth_getBlockBy") && result.is_object() {
        result["unknown"] = json!("0x1");
    }
}

/// Changes fields that no hash covers.
fn wrong_gas(method: &str, result: &mut Value) {
    if method == ALL_RECEIPTS && result[0].is_object() {
        result[0]["gasUsed"] = json!("0x1");
        result[0]["effectiveGasPrice"] = json!("0x1");
    }
}

#[tokio::test]
async fn test_a_provider_cannot_avoid_the_check_of_a_receipt() {
    let changes: [Change; 4] =
        [missing_block, without_block_number, unknown_field_in_receipts, unknown_field_in_block];
    for (index, change) in changes.into_iter().enumerate() {
        let setup = Setup::new(with_receipts(), &[change, honest]).await;
        assert_same(&setup.receipt().await.unwrap(), &receipt());
        assert_eq!(setup.receipt().await.unwrap()["status"], receipt()["status"], "{index}");
    }
    // Nobody has the block, so this is not a receipt that just cannot be checked
    for change in [missing_block as Change, without_block_number] {
        let setup = Setup::new(with_receipts(), &[change]).await;
        assert!(setup.receipt().await.is_err());
    }
}

#[tokio::test]
async fn test_a_provider_cannot_avoid_the_check_of_logs() {
    for change in [unknown_field_in_receipts as Change, unknown_field_in_block] {
        let setup = Setup::new(with_logs(), &[change, honest]).await;
        let range = json!({"fromBlock": hex(BLOCK), "toBlock": hex(BLOCK)});
        let found = setup.logs(range).await.unwrap();
        let (found, expected) = (found.as_array().unwrap(), logs_of(BLOCK));
        assert_eq!(found.len(), expected.len());
        for (found, expected) in found.iter().zip(&expected) {
            assert_same(found, expected);
        }
        assert!(!setup.take_requests().contains_key(LOGS));
    }
}

#[tokio::test]
async fn test_fields_without_a_hash_come_from_a_provider_that_has_them_right() {
    let first = data(BLOCK).1[0].clone();
    let params = json!([first["transactionHash"]]);
    let only_first: Change = |method, result| {
        if method == RECEIPT {
            *result = data(BLOCK).1[0].clone();
        }
    };
    let both: Change = |method, result| {
        wrong_gas(method, result);
        if method == RECEIPT {
            *result = data(BLOCK).1[0].clone();
        }
    };
    let setup = Setup::new(with_receipts(), &[both, only_first]).await;
    for _ in 0..2 {
        let found = setup.call(RECEIPT, params.clone()).await.unwrap();
        assert_eq!(found["gasUsed"], first["gasUsed"]);
        assert_eq!(found["effectiveGasPrice"], first["effectiveGasPrice"]);
    }
    // If nobody has them right, this is not better than what the first provider sent
    let setup = Setup::new(with_receipts(), &[both]).await;
    let found = setup.call(RECEIPT, params).await.unwrap();
    assert_eq!(found["gasUsed"], first["gasUsed"]);
}

#[tokio::test]
async fn test_a_receipt_in_another_form_is_not_wrong() {
    let changes: [Change; 2] = [
        |method, result| {
            if method == RECEIPT {
                result["l1Fee"] = json!("0x1");
            }
        },
        |method, result| {
            if method == RECEIPT {
                result.as_object_mut().unwrap().remove("logsBloom");
            }
        },
    ];
    for change in changes {
        let setup = Setup::new(with_receipts(), &[change, honest]).await;
        assert_same(&setup.receipt().await.unwrap(), &receipt());
        assert!(!setup.is_avoided(0));
    }
}

/// Checks that all logs are from one chain and none is missing. Returns which chain it is.
fn chain_of(logs: &Value, blocks: std::ops::RangeInclusive<u64>) -> Result<bool, String> {
    let position = |log: &Value| (log["blockHash"].clone(), log["logIndex"].clone());
    let found: Vec<_> = logs.as_array().unwrap().iter().map(position).collect();
    for is_fork in [false, true] {
        let expected = blocks.clone().flat_map(|number| logs_on(is_fork, number));
        if found == expected.map(|log| position(&log)).collect::<Vec<_>>() {
            return Ok(is_fork);
        }
    }
    let mut mixed = Vec::new();
    for number in blocks {
        for is_fork in [false, true] {
            let hash = &data_on(is_fork, number).0["hash"];
            let count = found.iter().filter(|(block, _)| block == hash).count();
            if count > 0 && (number >= FORK || !is_fork) {
                mixed.push(format!("{number}{} {count}", if is_fork { "B" } else { "A" }));
            }
        }
    }
    Err(mixed.join(", "))
}

const RANGE: std::ops::RangeInclusive<u64> = 188..=199;

fn range() -> Value {
    json!({"fromBlock": hex(*RANGE.start()), "toBlock": hex(*RANGE.end())})
}

#[tokio::test]
async fn test_logs_are_from_one_chain_if_a_reorg_happens_during_the_request() {
    for config in [with_logs(), VerificationConfig::default()] {
        // Prism gets the blocks up to 195 before the reorg
        let has_fork: HasFork = Arc::new(|number| number > 195);
        let setup = Setup::with_forks(config.clone(), vec![(honest, has_fork)]).await;
        let logs = setup.logs(range()).await.unwrap();
        assert_eq!(chain_of(&logs, RANGE), Ok(true), "{config:?}");
    }
}

#[tokio::test]
async fn test_logs_are_from_one_chain_if_old_blocks_are_cached() {
    for config in [with_logs(), VerificationConfig::default()] {
        let switched = Arc::new(AtomicBool::new(false));
        let has_fork: HasFork = {
            let switched = Arc::clone(&switched);
            Arc::new(move |_| switched.load(Ordering::SeqCst))
        };
        let setup = Setup::with_forks(config.clone(), vec![(honest, has_fork)]).await;
        let first = json!({"fromBlock": hex(188), "toBlock": hex(194)});
        assert_eq!(chain_of(&setup.logs(first).await.unwrap(), 188..=194), Ok(false));
        switched.store(true, Ordering::SeqCst);
        let logs = setup.logs(range()).await.unwrap();
        assert_eq!(chain_of(&logs, RANGE), Ok(true), "{config:?}");
    }
}

#[tokio::test]
async fn test_logs_are_from_one_chain_if_providers_have_different_ones() {
    for config in [with_logs(), VerificationConfig::default()] {
        // The first one does not have all of the blocks
        let incomplete: Change = |method, result| {
            if method == "eth_getBlockByNumber" && result["number"] == hex(197) {
                *result = Value::Null;
            }
        };
        let providers: Vec<(Change, HasFork)> =
            vec![(incomplete, Arc::new(|_| false)), (honest, Arc::new(|_| true))];
        let setup = Setup::with_forks(config.clone(), providers).await;
        let logs = setup.logs(range()).await.unwrap();
        assert!(chain_of(&logs, RANGE).is_ok(), "{:?} {config:?}", chain_of(&logs, RANGE));
    }
}

#[tokio::test]
async fn test_logs_are_from_one_chain_if_only_the_last_block_is_old() {
    let has_fork: HasFork = Arc::new(|number| number != 199);
    let setup = Setup::with_forks(with_logs(), vec![(honest, has_fork)]).await;
    // Providers still know replaced blocks by their hash
    let logs = setup.logs(range()).await.unwrap();
    assert_eq!(chain_of(&logs, RANGE), Ok(false));
    assert!(!setup.take_requests().contains_key(LOGS));
}

#[tokio::test]
async fn test_one_provider_is_asked_if_nobody_has_the_other_blocks_of_a_chain() {
    let without_hashes: Change = |method, result| {
        if method == "eth_getBlockByHash" {
            *result = Value::Null;
        }
    };
    let has_fork: HasFork = Arc::new(|number| number > 195);
    let setup = Setup::with_forks(with_logs(), vec![(without_hashes, has_fork)]).await;
    let logs = setup.logs(range()).await.unwrap();
    assert_eq!(chain_of(&logs, RANGE), Ok(true));
    assert_eq!(setup.take_requests()[LOGS], 1);
}

#[tokio::test]
async fn test_a_reorg_only_costs_requests_for_the_replaced_blocks() {
    let count = |requests: BTreeMap<String, usize>| requests.values().sum::<usize>();
    let setup = Setup::new(with_logs(), &[honest]).await;
    setup.logs(range()).await.unwrap();
    let requests = setup.take_requests();
    assert!(!requests.contains_key("eth_getBlockByHash"));
    let without_reorg = count(requests);

    let has_fork: HasFork = Arc::new(|number| number > 195);
    let setup = Setup::with_forks(with_logs(), vec![(honest, has_fork)]).await;
    setup.logs(range()).await.unwrap();
    // Header, block and receipts of 192 to 194, and only the header of 195, which is empty
    assert_eq!(count(setup.take_requests()), without_reorg + 10);
}
