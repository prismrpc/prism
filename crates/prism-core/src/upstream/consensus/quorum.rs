//! Quorum-based consensus determination.
//!
//! This module contains the core consensus algorithm for determining agreement
//! among responses from multiple upstreams. All functions are stateless and
//! operate on response data.
//!
//! # Key Functions
//!
//! - [`find_consensus`]: Main consensus determination algorithm
//! - [`group_responses`]: Groups responses by hash value
//! - [`apply_preferences`]: Applies preference-based sorting to groups

use super::{
    config::{ConsensusConfig, DisputeBehavior},
    types::{ConsensusMetadata, ConsensusResult, ResponseGroup, ResponseType, SelectionMethod},
};
use crate::{
    types::{JsonRpcError, JsonRpcResponse},
    upstream::errors::{RpcErrorCategory, UpstreamError},
};
use std::{cmp::Ordering, collections::HashMap, sync::Arc};

/// Finds consensus among successful responses.
///
/// Groups identical responses. The preferred group that at least `min_count` upstreams returned
/// wins, unless another group is just as good: then nothing shows which of the two is right.
/// Without a winner, `dispute_behavior` decides. It only chooses an error, like a revert, if there
/// is no result.
///
/// # Arguments
/// * `responses` - Pairs of upstream names and their responses. If everything else is equal, the
///   first ones win.
/// * `config` - Consensus configuration (thresholds, preferences, etc.)
/// * `method` - RPC method name for looking up per-method `ignore_fields`
/// * `rank` - How much an upstream is trusted in a dispute, with higher values winning. For
///   `PreferBlockHeadLeader` this is its block height, for `PreferHighestScore` its score.
///
/// # Returns
/// The selected response, and whether consensus was achieved. The group of the selected response
/// is the first one in the metadata.
///
/// # Errors
/// Returns `UpstreamError::NoHealthyUpstreams` if responses is empty,
/// or `UpstreamError::ConsensusFailure` if consensus cannot be reached
/// and `dispute_behavior` is `ReturnError`, or `RejectConflicts` and there are different answers.
pub fn find_consensus(
    responses: Vec<(Arc<str>, JsonRpcResponse)>,
    config: &ConsensusConfig,
    method: &str,
    rank: impl Fn(&str) -> f64,
) -> Result<ConsensusResult, UpstreamError> {
    let mut groups = group_responses(responses, Some(&ignored_fields(config, method)));
    apply_preferences(&mut groups, config);

    if groups.is_empty() {
        return Err(UpstreamError::NoHealthyUpstreams);
    }

    let (winner, selection_method) = if let Some(winner) = find_winner(&groups, config) {
        let selection_method = if groups[winner].count >= config.min_count {
            SelectionMethod::Consensus
        } else {
            SelectionMethod::PreferNonEmpty
        };
        (winner, selection_method)
    } else {
        let selection_method = match config.dispute_behavior {
            DisputeBehavior::ReturnError => return Err(no_agreement(&groups, config)),
            DisputeBehavior::RejectConflicts if groups.len() > 1 => {
                return Err(no_agreement(&groups, config));
            }
            DisputeBehavior::AcceptAnyValid => SelectionMethod::FirstValid,
            DisputeBehavior::RejectConflicts | DisputeBehavior::PreferBlockHeadLeader => {
                SelectionMethod::BlockHeadLeader
            }
            DisputeBehavior::PreferHighestScore => SelectionMethod::HighestScore,
        };

        let mut winner = groups.iter().position(|group| !group.is_error()).unwrap_or(0);
        let (is_error, first_type) = (groups[winner].is_error(), groups[winner].response_type);
        if !matches!(config.dispute_behavior, DisputeBehavior::AcceptAnyValid) {
            let mut best_rank = f64::NEG_INFINITY;
            for (index, group) in groups.iter().enumerate() {
                if group.is_error() != is_error ||
                    (config.prefer_non_empty && group.response_type != first_type)
                {
                    continue;
                }
                let group_rank =
                    group.upstreams.iter().map(|name| rank(name)).fold(f64::NEG_INFINITY, f64::max);
                if group_rank > best_rank {
                    best_rank = group_rank;
                    winner = index;
                }
            }
        }
        (winner, selection_method)
    };

    // The other groups stay in the order of preference
    groups[..=winner].rotate_right(1);

    let selected = &groups[0];
    Ok(ConsensusResult {
        response: selected.response.clone(),
        agreement_count: selected.count,
        total_queried: groups.iter().map(|group| group.count).sum(),
        consensus_achieved: matches!(
            selection_method,
            SelectionMethod::Consensus | SelectionMethod::PreferNonEmpty
        ),
        disagreeing_upstreams: groups[1..]
            .iter()
            .flat_map(|group| group.upstreams.iter().map(Arc::clone))
            .collect(),
        response_type: selected.response_type,
        metadata: ConsensusMetadata { selection_method, response_groups: groups, duration_ms: 0 },
    })
}

/// Returns the error for answers without a consensus.
pub(super) fn no_agreement(groups: &[ResponseGroup], config: &ConsensusConfig) -> UpstreamError {
    let most = groups.iter().map(|group| group.count).max().unwrap_or(0);
    UpstreamError::ConsensusFailure(format!(
        "Consensus not reached: best group has {most} responses, {} required, {} different \
         responses",
        config.min_count,
        groups.len()
    ))
}

/// Returns the index of the group that wins without a dispute.
///
/// The groups must be sorted by preference.
fn find_winner(groups: &[ResponseGroup], config: &ConsensusConfig) -> Option<usize> {
    let non_empty_always_wins = config.prefer_non_empty && config.prefer_non_empty_always;
    let winner = groups.iter().position(|group| {
        group.count >= config.min_count ||
            (non_empty_always_wins && group.response_type == ResponseType::NonEmpty)
    })?;

    let is_unique = groups
        .get(winner + 1)
        .is_none_or(|next| compare_groups(&groups[winner], next, config).is_ne());
    is_unique.then_some(winner)
}

/// Counts equal responses while they arrive, to find out when the result cannot change anymore.
pub(super) struct Votes<'a> {
    config: &'a ConsensusConfig,
    ignored_fields: Vec<String>,
    groups: HashMap<u64, (usize, ResponseType)>,
}

impl<'a> Votes<'a> {
    pub(super) fn new(config: &'a ConsensusConfig, method: &str) -> Self {
        Self { config, ignored_fields: ignored_fields(config, method), groups: HashMap::new() }
    }

    pub(super) fn add(&mut self, response: &JsonRpcResponse) {
        self.groups
            .entry(group_hash(response, &self.ignored_fields))
            .or_insert_with(|| (0, ResponseType::from_response(response)))
            .0 += 1;
    }

    /// Returns how many more upstreams have to agree with the largest group, at least one. Without
    /// any answer, the request itself is the problem, and further upstreams do not help.
    pub(super) fn missing_for_agreement(&self) -> usize {
        let most = self.groups.values().map(|(count, _)| *count).max();
        most.map_or(0, |most| self.config.min_count.saturating_sub(most).max(1))
    }

    /// Returns `true` if a group has won, whatever the upstreams answer that are still missing.
    pub(super) fn is_decided(&self, missing: usize) -> bool {
        // With `prefer_non_empty`, a group only competes with those of the same type, and loses
        // against one of a better type
        let rank = |response_type: ResponseType| {
            if self.config.prefer_non_empty {
                response_type.priority_order()
            } else {
                0
            }
        };
        let needed_by_better = if self.config.prefer_non_empty_always {
            1
        } else {
            self.config.min_count
        };

        self.groups.iter().any(|(hash, (count, response_type))| {
            let own_rank = rank(*response_type);
            let most_of_another = |is_relevant: &dyn Fn(u8) -> bool| {
                self.groups
                    .iter()
                    .filter(|(other, (_, other_type))| {
                        *other != hash && is_relevant(rank(*other_type))
                    })
                    .map(|(_, (count, _))| *count)
                    .max()
                    .unwrap_or(0)
            };

            *count >= self.config.min_count &&
                *count > most_of_another(&|rank| rank == own_rank) + missing &&
                (own_rank == 0 ||
                    most_of_another(&|rank| rank < own_rank) + missing < needed_by_better)
        })
    }
}

/// Returns the fields of responses to this method that are not compared.
///
/// Besides the configured ones, these are fields that only some client software and providers
/// return, and that say nothing about the data itself.
fn ignored_fields(config: &ConsensusConfig, method: &str) -> Vec<String> {
    let optional: &[&str] = match method {
        "eth_getLogs" => &["*.blockTimestamp"],
        "eth_getTransactionReceipt" => &["logs.*.blockTimestamp"],
        "eth_getBlockReceipts" => &["*.logs.*.blockTimestamp"],
        // `yParity` is the same as `v`, and `authority` follows from the signature
        "eth_getTransactionByHash" => {
            &["blockTimestamp", "yParity", "authorizationList.*.authority"]
        }
        "eth_getBlockByNumber" | "eth_getBlockByHash" => &[
            "totalDifficulty",
            "transactions.*.blockTimestamp",
            "transactions.*.yParity",
            "transactions.*.authorizationList.*.authority",
        ],
        _ => &[],
    };
    let configured = config.ignore_fields.get(method).into_iter().flatten();
    optional.iter().map(ToString::to_string).chain(configured.cloned()).collect()
}

/// Returns `true` if two responses to this method are the same, except for fields that only some
/// client software returns.
pub(in crate::upstream) fn is_same_answer(
    method: &str,
    first: &JsonRpcResponse,
    second: &JsonRpcResponse,
) -> bool {
    let ignored = ignored_fields(&ConsensusConfig::default(), method);
    group_hash(first, &ignored) == group_hash(second, &ignored)
}

/// Returns the answer that this error stands for, for example a revert. An upstream that failed or
/// refused the request did not give one.
pub(super) fn answer_of_error(
    error: &UpstreamError,
    id: &Arc<serde_json::Value>,
) -> Option<JsonRpcResponse> {
    match error {
        UpstreamError::RpcError(code, message, data)
            if error.rpc_category() == Some(RpcErrorCategory::ExecutionError) =>
        {
            let error = JsonRpcError { code: *code, message: message.clone(), data: data.clone() };
            let response = JsonRpcResponse::error(0, String::new(), Arc::clone(id));
            Some(JsonRpcResponse { error: Some(error), ..response })
        }
        _ => None,
    }
}

/// Returns the data of a revert.
fn revert_data(error: &JsonRpcError) -> Option<&serde_json::Value> {
    let is_data = |data: &str| data.starts_with("0x") && data != "0x";
    error.data.as_ref().filter(|data| data.as_str().is_some_and(is_data))
}

/// Returns `true` if a contract rejected the call.
pub(super) fn is_revert(error: &JsonRpcError) -> bool {
    revert_data(error).is_some() || error.message.to_lowercase().contains("revert")
}

/// Returns what has to be equal in two errors. Client software has different codes and messages
/// for the same revert, so its data is compared, if there is any.
fn comparable_error(error: &JsonRpcError) -> JsonRpcError {
    let data = revert_data(error).cloned();
    let message = match &data {
        Some(_) => String::new(),
        None if is_revert(error) => "revert".to_string(),
        None => error.message.to_lowercase(),
    };
    JsonRpcError { code: 0, message, data }
}

/// Returns the hash that is the same for all responses of a group.
fn group_hash(response: &JsonRpcResponse, ignored_fields: &[String]) -> u64 {
    if let Some(error) = &response.error {
        let error = Some(comparable_error(error));
        hash_response(&JsonRpcResponse { error, ..response.clone() })
    } else if ignored_fields.is_empty() {
        hash_response(response)
    } else {
        crate::utils::json_hash::hash_json_response_filtered(response, ignored_fields)
    }
}

/// Groups responses by hash value with type classification.
///
/// When `ignore_paths` is provided, those field paths are excluded from the hash
/// computation, allowing responses with minor differences (like timestamps) to
/// be grouped together.
///
/// The groups are in the order of their first response.
#[must_use]
pub fn group_responses(
    responses: Vec<(Arc<str>, JsonRpcResponse)>,
    ignore_paths: Option<&[String]>,
) -> Vec<ResponseGroup> {
    let ignore_paths = ignore_paths.unwrap_or_default();
    let mut groups: Vec<ResponseGroup> = Vec::with_capacity(responses.len());

    for (upstream_name, response) in responses {
        let hash = group_hash(&response, ignore_paths);
        if let Some(group) = groups.iter_mut().find(|group| group.response_hash == hash) {
            group.upstreams.push(upstream_name);
            group.count += 1;
        } else {
            groups.push(ResponseGroup {
                response_hash: hash,
                upstreams: vec![upstream_name],
                count: 1,
                response_type: ResponseType::from_response(&response),
                response_size: calculate_response_size(&response),
                response,
            });
        }
    }

    groups
}

/// Applies preference-based sorting to response groups.
///
/// Sorting priority (when enabled):
/// 1. `prefer_non_empty`: Prioritize `NonEmpty` > `Empty` > `ConsensusError` > `InfraError`
/// 2. Within same type, sort by vote count (descending)
/// 3. `prefer_larger_responses`: Among same count, prefer larger response bodies
/// 4. Data before empty results: an upstream without the data is often just behind
///
/// Groups that are still equal keep their order.
pub fn apply_preferences(groups: &mut [ResponseGroup], config: &ConsensusConfig) {
    groups.sort_by(|a, b| {
        compare_groups(a, b, config)
            .then_with(|| a.response_type.priority_order().cmp(&b.response_type.priority_order()))
    });
}

/// Compares two groups by the configured preferences and their votes. The better one is less.
///
/// If they are equal, there is no consensus about which one is right.
fn compare_groups(a: &ResponseGroup, b: &ResponseGroup, config: &ConsensusConfig) -> Ordering {
    let by_type = if config.prefer_non_empty {
        a.response_type.priority_order().cmp(&b.response_type.priority_order())
    } else {
        Ordering::Equal
    };
    let by_size = if config.prefer_larger_responses {
        b.response_size.cmp(&a.response_size)
    } else {
        Ordering::Equal
    };
    by_type.then(b.count.cmp(&a.count)).then(by_size)
}

/// Calculates the approximate size of a response in bytes.
///
/// Uses a length estimation algorithm instead of full JSON serialization
/// for better performance. The estimate is accurate enough for response
/// size comparison in consensus logic.
pub fn calculate_response_size(response: &JsonRpcResponse) -> usize {
    response.result.as_ref().map_or(0, estimate_json_size)
}

/// Estimates JSON value size without serialization.
///
/// This is ~10x faster than `serde_json::to_string().len()` for large objects
/// while providing accurate enough estimates for response comparison.
///
/// # Size Calculations
/// - Null: 4 bytes (`"null"`)
/// - Bool: 4-5 bytes (`"true"` or `"false"`)
/// - Number: variable (stringified length)
/// - String: length + 2 (quotes)
/// - Array: brackets + commas + element sizes
/// - Object: braces + commas + colons + keys + values
pub fn estimate_json_size(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null => 4, // "null"
        serde_json::Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        } // "true" or "false"
        serde_json::Value::Number(n) => n.to_string().len(),
        serde_json::Value::String(s) => s.len() + 2, // quotes
        serde_json::Value::Array(arr) => {
            // brackets + commas + element sizes
            2 + arr.len().saturating_sub(1) + arr.iter().map(estimate_json_size).sum::<usize>()
        }
        serde_json::Value::Object(obj) => {
            // braces + commas + colons + key quotes + key lengths + value sizes
            2 + obj.len().saturating_sub(1) +
                obj.iter()
                    .map(|(k, v)| k.len() + 3 + estimate_json_size(v)) // key + quotes + colon
                    .sum::<usize>()
        }
    }
}

/// Computes a hash of a JSON-RPC response for comparison.
#[must_use]
pub fn hash_response(response: &JsonRpcResponse) -> u64 {
    crate::utils::json_hash::hash_json_response(response)
}

/// Checks if two responses match by comparing their hashes.
#[must_use]
pub fn responses_match(resp1: &JsonRpcResponse, resp2: &JsonRpcResponse) -> bool {
    hash_response(resp1) == hash_response(resp2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::JSONRPC_VERSION_COW;
    use serde_json::json;

    /// Helper to create a test response for consensus tests
    fn test_response(result: Option<serde_json::Value>, id: serde_json::Value) -> JsonRpcResponse {
        JsonRpcResponse {
            jsonrpc: JSONRPC_VERSION_COW.clone(),
            result,
            error: None,
            id: Arc::new(id),
            cache_status: None,
            serving_upstream: None,
            agreement: None,
        }
    }

    #[test]
    fn test_group_responses_identical() {
        let responses = vec![
            (Arc::from("up1"), test_response(Some(json!({"block": 100})), json!(1))),
            (Arc::from("up2"), test_response(Some(json!({"block": 100})), json!(1))),
            (Arc::from("up3"), test_response(Some(json!({"block": 100})), json!(1))),
        ];

        let groups = group_responses(responses, None);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].count, 3);
        assert_eq!(groups[0].upstreams.len(), 3);
    }

    #[test]
    fn test_group_responses_different() {
        let responses = vec![
            (Arc::from("up1"), test_response(Some(json!({"block": 100})), json!(1))),
            (Arc::from("up2"), test_response(Some(json!({"block": 101})), json!(1))),
            (Arc::from("up3"), test_response(Some(json!({"block": 102})), json!(1))),
        ];

        let groups = group_responses(responses, None);
        assert_eq!(groups.len(), 3);
    }

    #[test]
    fn test_group_responses_with_ignore_paths() {
        let responses = vec![
            (
                Arc::from("up1"),
                test_response(Some(json!({"block": 100, "timestamp": 1000})), json!(1)),
            ),
            (
                Arc::from("up2"),
                test_response(Some(json!({"block": 100, "timestamp": 2000})), json!(1)),
            ),
        ];

        // Paths are relative to the result (not prefixed with "result.")
        let ignore_paths = vec!["timestamp".to_string()];
        let groups = group_responses(responses, Some(&ignore_paths));

        // Should be grouped together since timestamp is ignored
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].count, 2);
    }

    #[test]
    fn test_ignored_field_in_the_logs_of_block_receipts() {
        let receipts = |log: serde_json::Value| {
            test_response(Some(json!([{"status": "0x1", "logs": [log]}])), json!(1))
        };
        let responses = vec![
            (Arc::from("up1"), receipts(json!({"data": "0x1"}))),
            (Arc::from("up2"), receipts(json!({"data": "0x1", "blockTimestamp": "0x5"}))),
            (Arc::from("up3"), receipts(json!({"data": "0x2"}))),
        ];

        let ignored = ["*.logs.*.blockTimestamp".to_string()];
        let mut counts: Vec<_> = group_responses(responses, Some(&ignored))
            .iter()
            .map(|group| group.count)
            .collect();
        counts.sort_unstable();
        assert_eq!(counts, [1, 2]);
    }

    #[test]
    fn test_additional_fields_of_some_providers_are_the_same_answer() {
        let is_same = |method, first, second| {
            let ignored = ignored_fields(&ConsensusConfig::default(), method);
            let hash = |result| group_hash(&test_response(Some(result), json!(1)), &ignored);
            hash(first) == hash(second)
        };
        let receipts = |receipt| json!([receipt]);
        let plain = receipts(json!({"status": "0x1", "logs": []}));
        let zero = receipts(json!({"status": "0x1", "logs": [], "blobGasUsed": "0x0"}));
        let other = receipts(json!({"status": "0x0", "logs": [], "blobGasUsed": "0x0"}));
        assert!(is_same("eth_getBlockReceipts", plain.clone(), zero));
        assert!(!is_same("eth_getBlockReceipts", plain, other));

        let with = |authorization| json!({"hash": "0x1", "authorizationList": [authorization]});
        let plain = with(json!({"nonce": "0x1"}));
        let authority = with(json!({"nonce": "0x1", "authority": "0x2"}));
        let other = with(json!({"nonce": "0x2", "authority": "0x2"}));
        assert!(is_same("eth_getTransactionByHash", plain.clone(), authority.clone()));
        assert!(!is_same("eth_getTransactionByHash", plain.clone(), other));
        let block = |transaction| json!({"number": "0x1", "transactions": [transaction]});
        assert!(is_same("eth_getBlockByNumber", block(plain), block(authority)));
    }

    #[test]
    fn test_apply_preferences_prefer_non_empty() {
        let mut groups = vec![
            ResponseGroup {
                response_hash: 1,
                upstreams: vec![Arc::from("up1")],
                count: 2,
                response: test_response(None, json!(1)),
                response_type: ResponseType::Empty,
                response_size: 0,
            },
            ResponseGroup {
                response_hash: 2,
                upstreams: vec![Arc::from("up2")],
                count: 1,
                response: test_response(Some(json!({"data": "value"})), json!(1)),
                response_type: ResponseType::NonEmpty,
                response_size: 20,
            },
        ];

        let config = ConsensusConfig { prefer_non_empty: true, ..Default::default() };
        apply_preferences(&mut groups, &config);

        // NonEmpty should come first despite lower count
        assert_eq!(groups[0].response_type, ResponseType::NonEmpty);
    }

    #[test]
    fn test_apply_preferences_by_count() {
        let mut groups = vec![
            ResponseGroup {
                response_hash: 1,
                upstreams: vec![Arc::from("up1")],
                count: 1,
                response: test_response(Some(json!({"a": 1})), json!(1)),
                response_type: ResponseType::NonEmpty,
                response_size: 10,
            },
            ResponseGroup {
                response_hash: 2,
                upstreams: vec![Arc::from("up2"), Arc::from("up3")],
                count: 2,
                response: test_response(Some(json!({"b": 2})), json!(1)),
                response_type: ResponseType::NonEmpty,
                response_size: 10,
            },
        ];

        let config = ConsensusConfig::default();
        apply_preferences(&mut groups, &config);

        // Higher count should come first
        assert_eq!(groups[0].count, 2);
    }

    #[test]
    fn test_estimate_json_size_primitives() {
        assert_eq!(estimate_json_size(&json!(null)), 4);
        assert_eq!(estimate_json_size(&json!(true)), 4);
        assert_eq!(estimate_json_size(&json!(false)), 5);
        assert_eq!(estimate_json_size(&json!(123)), 3);
        assert_eq!(estimate_json_size(&json!("hello")), 7); // 5 + 2 quotes
    }

    #[test]
    fn test_estimate_json_size_complex() {
        let value = json!({"key": "value", "num": 42});
        let size = estimate_json_size(&value);
        // Should be close to serialized length
        let serialized = serde_json::to_string(&value).unwrap();
        #[allow(clippy::cast_possible_wrap)]
        let size_i64 = size as i64;
        #[allow(clippy::cast_possible_wrap)]
        let len_i64 = serialized.len() as i64;
        assert!(
            size_i64.saturating_sub(len_i64).abs() < 5,
            "estimate {} vs actual {}",
            size,
            serialized.len()
        );
    }

    #[test]
    fn test_hash_response_deterministic() {
        let resp1 = test_response(Some(json!({"data": 123})), json!(1));
        let resp2 = test_response(Some(json!({"data": 123})), json!(1));
        let resp3 = test_response(Some(json!({"data": 456})), json!(1));

        assert_eq!(hash_response(&resp1), hash_response(&resp2));
        assert_ne!(hash_response(&resp1), hash_response(&resp3));
    }

    #[test]
    fn test_responses_match() {
        let resp1 = test_response(Some(json!({"block": 100})), json!(1));
        let resp2 = test_response(Some(json!({"block": 100})), json!(1));
        let resp3 = test_response(Some(json!({"block": 101})), json!(1));

        assert!(responses_match(&resp1, &resp2));
        assert!(!responses_match(&resp1, &resp3));
    }

    #[test]
    fn test_find_consensus_achieved() {
        let responses = vec![
            (Arc::from("up1"), test_response(Some(json!({"block": 100})), json!(1))),
            (Arc::from("up2"), test_response(Some(json!({"block": 100})), json!(1))),
            (Arc::from("up3"), test_response(Some(json!({"block": 101})), json!(1))),
        ];

        let config = ConsensusConfig { min_count: 2, ..Default::default() };
        let result = find_consensus(responses, &config, "eth_getBlockByNumber", |_| 0.0).unwrap();

        assert!(result.consensus_achieved);
        assert_eq!(result.agreement_count, 2);
        assert_eq!(result.disagreeing_upstreams.len(), 1);
    }

    #[test]
    fn test_find_consensus_not_achieved() {
        let responses = vec![
            (Arc::from("up1"), test_response(Some(json!({"block": 100})), json!(1))),
            (Arc::from("up2"), test_response(Some(json!({"block": 101})), json!(1))),
            (Arc::from("up3"), test_response(Some(json!({"block": 102})), json!(1))),
        ];

        let config = ConsensusConfig {
            min_count: 2,
            dispute_behavior: DisputeBehavior::AcceptAnyValid,
            ..Default::default()
        };
        let result = find_consensus(responses, &config, "eth_getBlockByNumber", |_| 0.0).unwrap();

        assert!(!result.consensus_achieved);
        assert_eq!(result.agreement_count, 1);
    }

    #[test]
    fn test_find_consensus_empty() {
        let responses = vec![];
        let config = ConsensusConfig::default();
        let result = find_consensus(responses, &config, "test", |_| 0.0);

        assert!(result.is_err());
    }
}
