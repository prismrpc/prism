//! Answers JSON-RPC requests with the data of the generated chain.

use crate::chain::{Block, Chain, StoredLog, CHAIN_ID, FIRST};
use alloy_primitives::{keccak256, Address, B256};
use serde_json::{json, Value};
use std::{sync::Arc, time::Instant};

/// Blocks behind the newest one that count as final.
const FINALIZED: u64 = 64;
const SAFE: u64 = 32;

/// The chain at the current time. All providers share it.
pub struct Node {
    pub chain: Chain,
    /// The number of the newest block at the start
    start: u64,
    started: Instant,
    block_time: f64,
}

type Answer = Result<String, (i64, String)>;

impl Node {
    pub fn new(chain: Chain, future_blocks: u64, block_time: f64) -> Arc<Self> {
        let last = FIRST + chain.blocks.len() as u64 - 1;
        let start = last.saturating_sub(future_blocks).max(FIRST);
        Arc::new(Self { chain, start, started: Instant::now(), block_time })
    }

    /// The number of the newest block.
    pub fn head(&self) -> u64 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let new = (self.started.elapsed().as_secs_f64() / self.block_time) as u64;
        (self.start + new).min(FIRST + self.chain.blocks.len() as u64 - 1)
    }

    /// Answers a request or a batch. The second value is the number of requests.
    pub fn answer(&self, body: &[u8]) -> (String, usize) {
        match serde_json::from_slice(body) {
            Ok(Value::Array(requests)) => {
                let answers: Vec<_> = requests.iter().map(|one| self.answer_one(one)).collect();
                (format!("[{}]", answers.join(",")), requests.len())
            }
            Ok(request) => (self.answer_one(&request), 1),
            Err(_) => (error(&Value::Null, -32700, "parse error"), 1),
        }
    }

    fn answer_one(&self, request: &Value) -> String {
        let id = &request["id"];
        match self.result(request["method"].as_str().unwrap_or_default(), &request["params"]) {
            Ok(result) => format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#),
            Err((code, message)) => error(id, code, &message),
        }
    }

    fn result(&self, method: &str, params: &Value) -> Answer {
        let block_or_null = |render: &dyn Fn(&Block) -> String| {
            Ok(self.block(&params[0]).map_or_else(|| "null".into(), render))
        };
        let transaction = || {
            let (number, index) = self.chain.find_transaction(&read_hash(&params[0])?)?;
            Some((self.known(number)?, index))
        };
        match method {
            "eth_chainId" => Ok(quoted(CHAIN_ID)),
            "net_version" => Ok(format!("\"{CHAIN_ID}\"")),
            "web3_clientVersion" => Ok("\"bench-provider\"".into()),
            "eth_syncing" => Ok("false".into()),
            "eth_blockNumber" => Ok(quoted(self.head())),
            "eth_getBlockByNumber" | "eth_getBlockByHash" => {
                let is_full = params[1].as_bool().unwrap_or_default();
                block_or_null(&|block| block.json(is_full))
            }
            "eth_getBlockReceipts" => block_or_null(&Block::all_receipts),
            "eth_getTransactionByHash" => Ok(transaction()
                .map_or_else(|| "null".into(), |(block, index)| block.transaction(index).into())),
            "eth_getTransactionReceipt" => {
                Ok(transaction()
                    .map_or_else(|| "null".into(), |(block, index)| block.receipt(index)))
            }
            "eth_getLogs" => self.logs(&params[0]),
            "eth_gasPrice" => Ok(quoted(1_100_000_000)),
            "eth_maxPriorityFeePerGas" => Ok(quoted(100_000_000)),
            "eth_estimateGas" => Ok(quoted(90_000)),
            "eth_getBalance" | "eth_getTransactionCount" => {
                Ok(quoted(u64::from(made_up(params).as_slice()[0]) * 1_000))
            }
            "eth_getStorageAt" => Ok(format!("\"{}\"", made_up(params))),
            "eth_getCode" => Ok(repeated(params, 128)),
            // Most calls return one value, some a long list
            "eth_call" => {
                let is_long = made_up(params).as_slice()[1] < 16;
                Ok(repeated(params, if is_long { 100 } else { 1 }))
            }
            "eth_feeHistory" => {
                let count = params[0].as_str().and_then(read_number).unwrap_or(1).clamp(1, 1024);
                let fees = vec!["0x3b9aca00"; usize::try_from(count).unwrap_or(1) + 1];
                Ok(json!({
                    "oldestBlock": format!("{:#x}", self.head() + 1 - count),
                    "baseFeePerGas": fees,
                    "gasUsedRatio": vec![0.5; fees.len() - 1],
                })
                .to_string())
            }
            _ => Err((-32601, format!("the method {method} does not exist"))),
        }
    }

    /// The block with this number, if it exists already.
    fn known(&self, number: u64) -> Option<&Block> {
        (number <= self.head()).then(|| self.chain.by_number(number))?
    }

    fn number(&self, param: &Value) -> Option<u64> {
        match param.as_str()? {
            "latest" | "pending" => Some(self.head()),
            "safe" => Some(self.head().saturating_sub(SAFE).max(FIRST)),
            "finalized" => Some(self.head().saturating_sub(FINALIZED).max(FIRST)),
            "earliest" => Some(FIRST),
            text => read_number(text),
        }
    }

    fn block(&self, param: &Value) -> Option<&Block> {
        let number = match read_hash(param) {
            Some(hash) => self.chain.number_of(&hash)?,
            None => self.number(param)?,
        };
        self.known(number)
    }

    fn logs(&self, filter: &Value) -> Answer {
        let filter_error = || (-32602, "invalid filter".to_string());
        let (from, to) = if filter["blockHash"].is_string() {
            let hash = read_hash(&filter["blockHash"]).ok_or_else(filter_error)?;
            let number = self.chain.number_of(&hash).ok_or((-32000, "unknown block".into()))?;
            (number, number)
        } else {
            let bound = |name: &str| match &filter[name] {
                Value::Null => Ok(self.head()),
                value => self.number(value).ok_or_else(filter_error),
            };
            (bound("fromBlock")?, bound("toBlock")?.min(self.head()))
        };
        let addresses: Vec<Address> = read_list(&filter["address"]).ok_or_else(filter_error)?;
        let topics = filter["topics"].as_array().map_or(&[][..], Vec::as_slice);
        let topics: Vec<Vec<B256>> =
            topics.iter().map(read_list).collect::<Option<_>>().ok_or_else(filter_error)?;
        let is_match = |log: &&StoredLog| {
            (addresses.is_empty() || addresses.contains(&log.address)) &&
                topics.iter().enumerate().all(|(index, wanted)| {
                    wanted.is_empty() ||
                        log.topics.get(index).is_some_and(|topic| wanted.contains(topic))
                })
        };
        let logs: Vec<_> = (from..=to)
            .filter_map(|number| self.known(number))
            .flat_map(Block::logs)
            .filter(is_match)
            .map(|log| log.json.as_str())
            .collect();
        Ok(format!("[{}]", logs.join(",")))
    }
}

fn error(id: &Value, code: i64, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }).to_string()
}

fn quoted(number: u64) -> String {
    format!("\"{number:#x}\"")
}

fn read_number(text: &str) -> Option<u64> {
    u64::from_str_radix(text.strip_prefix("0x")?, 16).ok()
}

fn read_hash(param: &Value) -> Option<B256> {
    param.as_str()?.parse().ok()
}

/// Reads nothing, one value or a list.
fn read_list<T: std::str::FromStr>(value: &Value) -> Option<Vec<T>> {
    let read = |item: &Value| item.as_str()?.parse().ok();
    match value {
        Value::Null => Some(Vec::new()),
        Value::Array(items) => items.iter().map(read).collect(),
        item => Some(vec![read(item)?]),
    }
}

/// An answer that only depends on the request, so that all providers agree.
fn made_up(params: &Value) -> B256 {
    keccak256(params.to_string())
}

fn repeated(params: &Value, times: usize) -> String {
    let word = made_up(params).to_string();
    format!("\"0x{}\"", word[2..].repeat(times))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(node: &Node, method: &str, params: &Value) -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
        let answer: Value =
            serde_json::from_str(&node.answer(request.to_string().as_bytes()).0).unwrap();
        assert_eq!(answer["id"], 7);
        answer["result"].clone()
    }

    #[test]
    fn test_answers_belong_together() {
        let node = Node::new(Chain::new(10, 20), 3, 1_000.0);
        let head = json!(format!("{:#x}", FIRST + 6));
        assert_eq!(ask(&node, "eth_blockNumber", &json!([])), head);

        let block = ask(&node, "eth_getBlockByNumber", &json!(["latest", true]));
        assert_eq!(block["number"], head);
        assert_eq!(ask(&node, "eth_getBlockByHash", &json!([block["hash"], true])), block);

        let transaction = &block["transactions"][2];
        let hash = &transaction["hash"];
        assert_eq!(ask(&node, "eth_getTransactionByHash", &json!([hash])), *transaction);
        let receipts = ask(&node, "eth_getBlockReceipts", &json!([head]));
        assert_eq!(ask(&node, "eth_getTransactionReceipt", &json!([hash])), receipts[2]);
    }

    #[test]
    fn test_logs_are_filtered() {
        let node = Node::new(Chain::new(10, 20), 0, 1_000.0);
        let range = json!({ "fromBlock": "earliest", "toBlock": "latest" });
        let all = ask(&node, "eth_getLogs", &json!([range]));
        let all = all.as_array().unwrap();
        let address = &all[0]["address"];
        let mut filter = range.clone();
        filter["address"] = address.clone();
        filter["topics"] = json!([null, [all[0]["topics"][1]]]);
        let found = ask(&node, "eth_getLogs", &json!([filter]));
        let expected: Vec<_> = all
            .iter()
            .filter(|log| log["address"] == *address && log["topics"][1] == all[0]["topics"][1])
            .collect();
        assert_eq!(found, json!(expected));
        assert!(!expected.is_empty() && expected.len() < all.len());
    }

    #[test]
    fn test_future_blocks_are_unknown() {
        let node = Node::new(Chain::new(10, 5), 3, 1_000.0);
        let future = &node.chain.blocks[9];
        let by_number = json!([format!("{:#x}", FIRST + 9), false]);
        assert_eq!(ask(&node, "eth_getBlockByNumber", &by_number), Value::Null);
        assert_eq!(ask(&node, "eth_getBlockByHash", &json!([future.hash, false])), Value::Null);
        let receipt = json!([future.transaction_hashes[0]]);
        assert_eq!(ask(&node, "eth_getTransactionReceipt", &receipt), Value::Null);
    }
}
