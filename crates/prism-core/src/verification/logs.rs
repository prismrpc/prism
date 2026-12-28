//! Finds the logs that belong to a filter in the receipts of a block.

use super::fields::{self, Fields};
use alloy_primitives::{Address, Bloom, BloomInput, B256};
use serde_json::Value;

/// The conditions of an `eth_getLogs` filter, without the blocks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct LogQuery {
    /// Any of these addresses, or all if it is empty
    addresses: Vec<Address>,
    /// For each position any of these topics, or all if it is empty. A log needs at least this
    /// many topics
    topics: Vec<Vec<B256>>,
}

/// The highest number of topics that a log can have.
const MAX_TOPICS: usize = 4;

/// Reads a value or a list of values. `null` is an empty list.
fn read_any<T: fields::FromHex>(value: Option<&Value>) -> Option<Vec<T>> {
    match value {
        None | Some(Value::Null) => Some(Vec::new()),
        Some(Value::Array(list)) => list.iter().map(|value| fields::read(value).ok()).collect(),
        Some(value) => Some(vec![fields::read(value).ok()?]),
    }
}

impl LogQuery {
    /// Reads the filter. Returns `None` if there is anything in it that is not known.
    pub(crate) fn read(filter: &Value) -> Option<Self> {
        let is_known = |name: &str| {
            matches!(name, "address" | "topics" | "fromBlock" | "toBlock" | "blockHash")
        };
        let filter = Fields::new(filter, is_known).ok()?;
        let addresses = read_any(filter.get("address"))?;
        let topics = match filter.get("topics") {
            None => Vec::new(),
            Some(topics) => topics
                .as_array()?
                .iter()
                .map(|topic| read_any(Some(topic)))
                .collect::<Option<_>>()?,
        };
        (topics.len() <= MAX_TOPICS).then_some(Self { addresses, topics })
    }

    /// Returns `false` if a block with this bloom filter certainly has no such log.
    pub(super) fn may_be_in(&self, bloom: &Bloom) -> bool {
        fn has_any<T: AsRef<[u8]>>(bloom: &Bloom, values: &[T]) -> bool {
            let has = |value: &T| bloom.contains_input(BloomInput::Raw(value.as_ref()));
            values.is_empty() || values.iter().any(has)
        }
        has_any(bloom, &self.addresses) && self.topics.iter().all(|topics| has_any(bloom, topics))
    }

    /// Returns `true` if the filter asks for this log.
    fn matches(&self, log: &Value) -> bool {
        let address = fields::read(&log["address"]).ok();
        let Some(topics) = log["topics"].as_array() else {
            return false;
        };
        let is_wanted = |(wanted, topic): (&Vec<B256>, &Value)| {
            wanted.is_empty() || fields::read(topic).is_ok_and(|topic| wanted.contains(&topic))
        };
        (self.addresses.is_empty() ||
            address.is_some_and(|address| self.addresses.contains(&address))) &&
            self.topics.len() <= topics.len() &&
            self.topics.iter().zip(topics).all(is_wanted)
    }

    /// Returns the logs in these receipts that the filter asks for.
    pub(crate) fn find_in(&self, receipts: &[Value]) -> Vec<Value> {
        let logs = receipts.iter().filter_map(|receipt| receipt["logs"].as_array()).flatten();
        logs.filter(|log| self.matches(log)).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verification::test_data::hoodi;
    use serde_json::json;

    fn word(number: u8) -> B256 {
        B256::repeat_byte(number)
    }

    #[test]
    fn test_logs_are_found_like_providers_do() {
        let log = |address: u8, topics: &[u8]| {
            let topics: Vec<_> = topics.iter().map(|topic| word(*topic)).collect();
            json!({"address": Address::repeat_byte(address), "topics": topics})
        };
        let receipts = [
            json!({"logs": [log(1, &[]), log(1, &[5, 6])]}),
            json!({"logs": []}),
            json!({"logs": [log(2, &[5]), log(3, &[6, 5, 7])]}),
        ];
        let address = |number: u8| json!(Address::repeat_byte(number));
        for (filter, found) in [
            (json!({}), vec![0, 1, 2, 3]),
            (json!({"address": null, "topics": []}), vec![0, 1, 2, 3]),
            (json!({"address": address(1)}), vec![0, 1]),
            (json!({"address": [address(2), address(3)]}), vec![2, 3]),
            (json!({"address": address(9)}), vec![]),
            (json!({"topics": [word(5)]}), vec![1, 2]),
            (json!({"topics": [[word(5), word(6)]]}), vec![1, 2, 3]),
            (json!({"topics": [null, word(5)]}), vec![3]),
            // The log has to have this many topics
            (json!({"topics": [word(5), null]}), vec![1]),
            (json!({"topics": [[], []]}), vec![1, 3]),
            (json!({"address": address(1), "topics": [word(5)]}), vec![1]),
        ] {
            let all: Vec<_> = LogQuery::default().find_in(&receipts);
            let expected: Vec<_> = found.iter().map(|index: &usize| all[*index].clone()).collect();
            let query = LogQuery::read(&filter).unwrap();
            assert_eq!(query.find_in(&receipts), expected, "{filter}");
        }
    }

    #[test]
    fn test_unknown_filters_are_not_read() {
        for filter in [
            json!(null),
            json!([]),
            json!({"topicsAnywhere": [word(5)]}),
            json!({"address": "0x12"}),
            json!({"address": 5}),
            json!({"topics": word(5)}),
            json!({"topics": ["0x12"]}),
            json!({"topics": [[null, word(5)]]}),
            json!({"topics": [null, null, null, null, null]}),
        ] {
            assert_eq!(LogQuery::read(&filter), None, "{filter}");
        }
    }

    /// Otherwise logs would be missing in the answer.
    #[test]
    fn test_the_bloom_filter_never_hides_a_log() {
        for data in hoodi() {
            let bloom = fields::read(&data.block["logsBloom"]).unwrap();
            let receipts = data.receipts.as_array().unwrap();
            let logs = LogQuery::default().find_in(receipts);
            assert!(!logs.is_empty());
            for log in &logs {
                for filter in [
                    json!({"address": log["address"], "topics": log["topics"]}),
                    json!({"address": [Address::ZERO, log["address"]]}),
                ] {
                    let query = LogQuery::read(&filter).unwrap();
                    assert!(query.may_be_in(&bloom));
                    assert!(query.find_in(receipts).contains(log));
                }
            }
            let other = LogQuery::read(&json!({"topics": [word(0x77)]})).unwrap();
            assert!(!other.may_be_in(&bloom));
        }
    }
}
