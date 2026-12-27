//! Response validation and processing for consensus queries.
//!
//! This module contains helper functions for processing and validating
//! responses from upstream nodes during consensus operations.

use super::config::{ConsensusConfig, FailureBehavior};
use crate::{
    types::JsonRpcResponse,
    upstream::{endpoint::UpstreamEndpoint, errors::UpstreamError, scoring::ScoringEngine},
};
use std::sync::Arc;
use tracing::warn;

/// Processes query results, separating successes from failures.
///
/// Returns successful responses or an error based on the configured
/// `FailureBehavior` if all queries failed.
///
/// # Arguments
/// * `results` - Results from querying upstreams (Some = responded, None = timed out)
/// * `config` - Consensus configuration for failure handling
///
/// # Returns
/// `(successes, failures)` where each success pairs an upstream name with its response.
///
/// # Errors
/// - `UpstreamError::ConsensusFailure` if an upstream failed and `failure_behavior` is
///   `ReturnError`
/// - `UpstreamError::RpcError` with the most common error, if there is no result because the
///   upstreams rejected the request. Clients need the original error, for example to split the
///   block range of a log query.
/// - `UpstreamError::ResponseTooLarge` if this is the most common error
/// - `UpstreamError::Timeout` if no upstream answered in time
/// - `UpstreamError::NoHealthyUpstreams` if there is no result for other reasons
#[allow(clippy::type_complexity)]
pub fn process_query_results(
    results: Vec<Option<(Arc<str>, Result<JsonRpcResponse, UpstreamError>)>>,
    config: &ConsensusConfig,
) -> Result<(Vec<(Arc<str>, JsonRpcResponse)>, Vec<Arc<str>>), UpstreamError> {
    // Pre-allocate with expected capacity to avoid reallocations
    let expected_count = results.len();
    let mut successes: Vec<(Arc<str>, JsonRpcResponse)> = Vec::with_capacity(expected_count);
    let mut failures: Vec<Arc<str>> = Vec::new();
    let mut request_errors: Vec<(UpstreamError, usize)> = Vec::new();

    let missing = results.iter().filter(|result| result.is_none()).count();
    let mut failed = missing;

    for (name, result) in results.into_iter().flatten() {
        match result {
            Ok(response) => successes.push((name, response)),
            Err(e) => {
                if !is_caused_by_request(&e) {
                    warn!(upstream = %name, error = %e, "consensus query failed");
                    failed += 1;
                } else if let Some((_, count)) =
                    request_errors.iter_mut().find(|(other, _)| is_same_error(other, &e))
                {
                    *count += 1;
                } else {
                    request_errors.push((e, 1));
                }
                failures.push(name);
            }
        }
    }

    if missing > 0 && missing == expected_count {
        return Err(UpstreamError::Timeout);
    }
    if failed > 0 && matches!(config.failure_behavior, FailureBehavior::ReturnError) {
        return Err(UpstreamError::ConsensusFailure(format!(
            "{failed} of {expected_count} upstreams failed"
        )));
    }
    if !successes.is_empty() {
        return Ok((successes, failures));
    }

    // The first one wins if several are equally common
    let most_common = request_errors.into_iter().rev().max_by_key(|(_, count)| *count);
    Err(most_common.map_or(UpstreamError::NoHealthyUpstreams, |(error, _)| error))
}

/// Returns `true` for JSON-RPC errors that are an answer to the request, and for answers that are
/// too large. They are not a problem of the upstream.
fn is_caused_by_request(error: &UpstreamError) -> bool {
    matches!(error, UpstreamError::RpcError(..) | UpstreamError::ResponseTooLarge) &&
        !error.is_rate_limit() &&
        !error.should_penalize_upstream()
}

fn is_same_error(a: &UpstreamError, b: &UpstreamError) -> bool {
    match (a, b) {
        (
            UpstreamError::RpcError(code_a, message_a, _),
            UpstreamError::RpcError(code_b, message_b, _),
        ) => code_a == code_b && message_a == message_b,
        (UpstreamError::ResponseTooLarge, UpstreamError::ResponseTooLarge) => true,
        _ => false,
    }
}

/// Selects the upstream with the highest block number.
///
/// This is used for the `OnlyBlockHeadLeader` low participants behavior.
///
/// # Arguments
/// * `upstreams` - Available upstreams to choose from
/// * `scoring_engine` - Scoring engine for reading block heights
///
/// # Returns
/// The upstream with the highest known block number, or the first upstream
/// if no block height information is available.
pub async fn select_block_head_leader(
    upstreams: &[Arc<UpstreamEndpoint>],
    scoring_engine: &Arc<ScoringEngine>,
) -> Option<Arc<UpstreamEndpoint>> {
    let mut best_upstream: Option<Arc<UpstreamEndpoint>> = None;
    let mut highest_block = 0u64;

    for upstream in upstreams {
        let block = newest_block(upstream, scoring_engine).await;
        if block > highest_block {
            highest_block = block;
            best_upstream = Some(upstream.clone());
        }
    }

    best_upstream.or_else(|| upstreams.first().cloned())
}

/// Returns the newest block that an upstream is known to have, or 0.
///
/// The endpoint knows about new heads, the scoring engine about the answers to all requests.
pub(super) async fn newest_block(
    upstream: &UpstreamEndpoint,
    scoring_engine: &ScoringEngine,
) -> u64 {
    let metrics = scoring_engine.get_metrics(&upstream.config().name);
    upstream
        .known_height()
        .await
        .max(metrics.map_or(0, |(_, _, _, block, _)| block))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::JSONRPC_VERSION_COW;
    use serde_json::json;

    fn test_response(result: Option<serde_json::Value>) -> JsonRpcResponse {
        JsonRpcResponse {
            jsonrpc: JSONRPC_VERSION_COW.clone(),
            result,
            error: None,
            id: Arc::new(json!(1)),
            cache_status: None,
            serving_upstream: None,
            agreement: None,
        }
    }

    #[test]
    fn test_process_query_results_all_success() {
        let results = vec![
            Some((Arc::from("up1"), Ok(test_response(Some(json!({"block": 100})))))),
            Some((Arc::from("up2"), Ok(test_response(Some(json!({"block": 100})))))),
        ];

        let config = ConsensusConfig::default();
        let (successes, failures) = process_query_results(results, &config).unwrap();

        assert_eq!(successes.len(), 2);
        assert!(failures.is_empty());
    }

    #[test]
    fn test_process_query_results_mixed() {
        let results = vec![
            Some((Arc::from("up1"), Ok(test_response(Some(json!({"block": 100})))))),
            Some((Arc::from("up2"), Err(UpstreamError::Timeout))),
        ];

        let config = ConsensusConfig::default();
        let (successes, failures) = process_query_results(results, &config).unwrap();

        assert_eq!(successes.len(), 1);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].as_ref(), "up2");
    }

    #[test]
    fn test_process_query_results_all_failed_return_error() {
        let results = vec![
            Some((Arc::from("up1"), Err(UpstreamError::Timeout))),
            Some((Arc::from("up2"), Err(UpstreamError::Timeout))),
        ];

        let config = ConsensusConfig {
            failure_behavior: FailureBehavior::ReturnError,
            ..Default::default()
        };
        let result = process_query_results(results, &config);

        assert!(matches!(result, Err(UpstreamError::ConsensusFailure(_))));
    }

    #[test]
    fn test_process_query_results_all_failed_accept_any() {
        let results = vec![
            Some((Arc::from("up1"), Err(UpstreamError::Timeout))),
            Some((Arc::from("up2"), Err(UpstreamError::Timeout))),
        ];

        let config = ConsensusConfig {
            failure_behavior: FailureBehavior::AcceptAnyValid,
            ..Default::default()
        };
        let result = process_query_results(results, &config);

        assert!(matches!(result, Err(UpstreamError::NoHealthyUpstreams)));
    }

    #[test]
    fn test_process_query_results_with_none() {
        let results = vec![
            Some((Arc::from("up1"), Ok(test_response(Some(json!({"block": 100})))))),
            None, // Timed out response
        ];

        let config = ConsensusConfig::default();
        let (successes, failures) = process_query_results(results, &config).unwrap();

        // None entries are skipped (flatten)
        assert_eq!(successes.len(), 1);
        assert!(failures.is_empty());
    }
}
