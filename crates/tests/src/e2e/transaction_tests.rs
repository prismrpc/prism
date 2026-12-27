//! Tests for calls, transactions, fees, storage and receipts of blocks
//!
//! The transactions are signed in advance with the last account of the devnet, which nothing else
//! uses. The first run after a reset of the devnet sends the transaction, and later runs send it
//! again, which has to give the same answer.

use super::{
    client::{E2eClient, RpcRequest, RpcResponse},
    config::E2eConfig,
    fixtures::TestFixtures,
};
use serde_json::{json, Value};
use serial_test::serial;
use std::time::Duration;

const SENDER: &str = "0xa0Ee7A142d267C1f36714E4a8F75612F20a79720";
const RECEIVER: &str = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";

/// Transfers 1 wei with nonce 0
const TRANSACTION: &str = "0x02f86d82053980847735940085174876e8008252089470997970c51812dc3a010c7d01b50e0d17dc79c80180c080a095a74e3005bf05c63513478c5226f2c695015b9180e13210bfe9b8f867cf4e31a0610d6407bcc6efa87baf5d7e0d04e48b5aa3cf9bd38ced62aecc1d1f9d16c9a8";
const HASH: &str = "0xa6f2664ffcd4f9006cebefc63f23b81663fdc2926008767ec6ad2ea2a66cb39e";

/// Transfers 2 wei, also with nonce 0
const OTHER_TRANSACTION: &str = "0x02f86d82053980847735940085174876e8008252089470997970c51812dc3a010c7d01b50e0d17dc79c80280c080a0ab5d4daacb2aefef2b037df6a3e24da65f124d3ebf5f7dced9263096731bf625a02eff7873652dd2957b6623b8102f0cc3c66a885fda60dd0412e828ebb440bf0e";

async fn setup() -> E2eClient {
    let client = E2eClient::new(E2eConfig::from_env());
    TestFixtures::new(client.clone())
        .wait_for_environment(Duration::from_secs(30))
        .await
        .expect("Environment not ready");
    client
}

/// Sends a request and returns the result, or code, message and data of the error
///
/// The methods of the client leave out the data of an error.
async fn request(
    client: &E2eClient,
    method: &str,
    params: Value,
) -> Result<Value, (i32, String, Option<Value>)> {
    let answer: RpcResponse<Value> = reqwest::Client::new()
        .post(&client.config().proxy_url)
        .json(&RpcRequest::new(method, params))
        .send()
        .await
        .expect("no answer")
        .json()
        .await
        .expect("no JSON-RPC answer");
    match answer.error {
        Some(error) => Err((error.code, error.message, error.data)),
        None => Ok(answer.result.unwrap_or_default()),
    }
}

#[tokio::test]
async fn test_eth_call() {
    let client = setup().await;
    // The contract at address 4 returns its input
    let call = json!({"to": "0x0000000000000000000000000000000000000004", "data": "0x1234"});
    for block in [json!("latest"), json!("0x1"), json!({"blockNumber": "0x1"})] {
        let result = request(&client, "eth_call", json!([call, block])).await;
        assert_eq!(result, Ok(json!("0x1234")), "{block}");
    }
}

#[tokio::test]
async fn test_reverts_contain_their_data() {
    let client = setup().await;
    // Code that reverts with these four bytes
    let call = json!({"from": SENDER, "data": "0x63deadbeef6000526004601cfd"});
    for method in ["eth_call", "eth_estimateGas"] {
        let (code, message, data) =
            request(&client, method, json!([call, "latest"])).await.unwrap_err();
        assert_eq!(code, 3, "{method}");
        assert!(message.contains("execution reverted"), "{method}: {message}");
        assert_eq!(data, Some(json!("0xdeadbeef")), "{method}");
    }
}

#[tokio::test]
async fn test_eth_estimate_gas() {
    let client = setup().await;
    let transfer = json!([{"from": SENDER, "to": RECEIVER, "value": "0x1"}]);
    assert_eq!(request(&client, "eth_estimateGas", transfer).await, Ok(json!("0x5208")));
}

#[tokio::test]
#[serial]
async fn test_eth_send_raw_transaction() {
    let client = setup().await;

    // The other nodes know the transaction soon as well, whichever of them got it first
    for _ in 0..5 {
        let sent = request(&client, "eth_sendRawTransaction", json!([TRANSACTION])).await;
        assert_eq!(sent, Ok(json!(HASH)));
        let count = request(&client, "eth_getTransactionCount", json!([SENDER, "pending"])).await;
        assert_eq!(count, Ok(json!("0x1")));
    }

    let mut receipt = Value::Null;
    for _ in 0..60 {
        receipt = request(&client, "eth_getTransactionReceipt", json!([HASH]))
            .await
            .unwrap_or_default();
        if !receipt.is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert_eq!(receipt["status"], "0x1", "the transaction has to get into a block");

    // The nonce is used now, by this transaction and not by the other one
    let again = request(&client, "eth_sendRawTransaction", json!([TRANSACTION])).await;
    assert_eq!(again, Ok(json!(HASH)));
    let mut message = String::new();
    for _ in 0..30 {
        let other = request(&client, "eth_sendRawTransaction", json!([OTHER_TRANSACTION])).await;
        message = other.unwrap_err().1;
        // The node that answers can get the block a bit later than the one with the receipt
        if !message.contains("replacement transaction underpriced") {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(message.contains("nonce too low"), "{message}");
}

#[tokio::test]
async fn test_eth_fee_history() {
    let client = setup().await;
    for newest in ["latest", "0x2"] {
        let history = request(&client, "eth_feeHistory", json!(["0x2", newest, [25, 75]])).await;
        let history = history.unwrap();
        // The base fee of the block after the range is included
        assert_eq!(history["baseFeePerGas"].as_array().unwrap().len(), 3, "{newest}: {history}");
        assert_eq!(history["reward"].as_array().unwrap().len(), 2, "{newest}: {history}");
        if newest == "0x2" {
            assert_eq!(history["oldestBlock"], "0x1");
        }
    }
}

#[tokio::test]
async fn test_eth_max_priority_fee_per_gas() {
    let client = setup().await;
    let fee = request(&client, "eth_maxPriorityFeePerGas", json!([])).await.unwrap();
    assert!(fee.as_str().is_some_and(|fee| fee.starts_with("0x")), "{fee}");
}

#[tokio::test]
async fn test_eth_get_storage_at() {
    let client = setup().await;
    // An account without code has no storage
    for block in [json!("latest"), json!("0x1"), json!({"blockNumber": "0x1"})] {
        let word = request(&client, "eth_getStorageAt", json!([RECEIVER, "0x0", block])).await;
        assert_eq!(word, Ok(json!(format!("0x{}", "0".repeat(64)))), "{block}");
    }
}

#[tokio::test]
async fn test_eth_get_block_receipts() {
    let client = setup().await;
    let block = request(&client, "eth_getBlockByNumber", json!(["0x1", false])).await.unwrap();
    let transactions = block["transactions"].as_array().unwrap();
    let hash = &block["hash"];
    for param in
        [json!("0x1"), json!({"blockNumber": "0x1"}), hash.clone(), json!({"blockHash": hash})]
    {
        let receipts = request(&client, "eth_getBlockReceipts", json!([param])).await.unwrap();
        let receipts = receipts.as_array().unwrap();
        assert_eq!(receipts.len(), transactions.len(), "{param}");
        assert!(receipts.iter().all(|receipt| receipt["blockHash"] == *hash), "{param}");
    }
    assert!(request(&client, "eth_getBlockReceipts", json!(["latest"]))
        .await
        .unwrap()
        .is_array());

    let unknown = json!([format!("0x{}", "ab".repeat(32))]);
    assert_eq!(request(&client, "eth_getBlockReceipts", unknown).await, Ok(Value::Null));
}

#[tokio::test]
async fn test_eth_get_proof() {
    let client = setup().await;
    let proof = request(&client, "eth_getProof", json!([SENDER, ["0x0"], "latest"]))
        .await
        .unwrap();
    assert!(!proof["accountProof"].as_array().unwrap().is_empty(), "{proof}");
    assert_eq!(proof["storageProof"][0]["value"], "0x0");
}

#[tokio::test]
async fn test_eth_create_access_list() {
    let client = setup().await;
    // Code that reads storage slot 1
    let call = json!({"from": SENDER, "data": "0x60015400"});
    let list = request(&client, "eth_createAccessList", json!([call, "latest"])).await.unwrap();
    let slot = &list["accessList"][0]["storageKeys"][0];
    assert_eq!(*slot, format!("0x{:064x}", 1), "{list}");
}
