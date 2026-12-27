//! Sends transactions, and counts the ones of an account.
//!
//! Pending transactions are only known to the upstreams that got them. So the upstreams give
//! different answers, and all of them can be right.

use super::{smart::Failure, RoutingContext, SmartRouter};
use crate::{
    types::{JsonRpcRequest, JsonRpcResponse, JSONRPC_VERSION_COW},
    upstream::errors::UpstreamError,
    utils::{transaction_hash::transaction_hash, BlockParameter},
};
use std::{sync::Arc, time::Duration};
use tokio::{
    task::JoinSet,
    time::{timeout, timeout_at, Instant},
};
use tracing::debug;

/// How long to wait for the other upstreams after the first one has answered.
const WAIT_FOR_OTHERS: Duration = Duration::from_secs(1);

/// How long the search for a transaction may take.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);

impl SmartRouter {
    /// Sends a transaction to one upstream, and to the next one if this fails.
    ///
    /// This is safe, because a chain executes a signed transaction only once. But if the first
    /// upstream got the transaction and only its answer was lost, the next one refuses it as
    /// already known or because its nonce is used. For the client this is a success, and so it gets
    /// the hash of the transaction. It gets the same if it sends the transaction again.
    pub(super) async fn send_transaction(
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        let candidates = ctx.get_capable_upstreams(request).await;
        let nothing_sent = UpstreamError::NoHealthyUpstreams;
        let failure = match Self::try_upstreams(request, candidates, nothing_sent, ctx).await {
            Ok(response) => return Ok(response),
            Err(failure) => failure,
        };

        let raw = request.params.as_ref().and_then(|params| params.get(0)?.as_str());
        let Some(hash) = raw.and_then(transaction_hash) else {
            return Err(failure.error);
        };
        if !Self::was_accepted(&failure, &hash, ctx).await {
            return Err(failure.error);
        }

        debug!(%hash, error = %failure.error, "the transaction was accepted before");
        Ok(JsonRpcResponse {
            jsonrpc: JSONRPC_VERSION_COW,
            result: Some(serde_json::Value::String(hash)),
            error: None,
            id: Arc::clone(&request.id),
            cache_status: None,
            serving_upstream: None,
            agreement: None,
        })
    }

    /// Finds out if an upstream has the transaction although it could not be sent.
    async fn was_accepted(failure: &Failure, hash: &str, ctx: &RoutingContext) -> bool {
        if failure.error.is_already_known() {
            return true;
        }
        // Another transaction can have used the nonce as well
        if !failure.is_outcome_unknown && !failure.error.is_nonce_too_low() {
            return false;
        }
        let search = JsonRpcRequest::new(
            "eth_getTransactionByHash",
            Some(serde_json::json!([hash])),
            serde_json::json!(1),
        );
        let Ok(Ok(answers)) = timeout(SEARCH_TIMEOUT, Self::ask_all(&search, ctx)).await else {
            return false;
        };
        answers
            .iter()
            .any(|answer| answer.result.as_ref().is_some_and(|r| !r.is_null()))
    }

    /// Checks if the request asks for the number of transactions including the pending ones.
    pub(super) fn asks_for_pending_count(request: &JsonRpcRequest) -> bool {
        request.method == "eth_getTransactionCount" &&
            request
                .params
                .as_ref()
                .and_then(|params| params.get(1))
                .is_some_and(|block| block == "pending")
    }

    /// Asks all upstreams for the number of transactions, and returns the highest one.
    ///
    /// Clients use it as the nonce of their next transaction. An upstream that does not know the
    /// last transaction yet returns a number that is too low, and the next transaction would
    /// replace the last one or be refused.
    pub(super) async fn highest_transaction_count(
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        let count = |answer: &JsonRpcResponse| {
            answer.result.as_ref().and_then(BlockParameter::from_json_value)
        };
        let answers = Self::ask_all(request, ctx).await?;
        answers.into_iter().max_by_key(count).ok_or(UpstreamError::NoHealthyUpstreams)
    }

    /// Sends the request to all healthy upstreams, and returns their answers.
    ///
    /// Slow upstreams are left out: after the first answer, the others get [`WAIT_FOR_OTHERS`].
    /// Returns an error if no upstream answers.
    async fn ask_all(
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Result<Vec<JsonRpcResponse>, UpstreamError> {
        let request = Arc::new(request.clone());
        let mut running = JoinSet::new();
        for upstream in ctx.get_capable_upstreams(&request).await {
            let (request, ctx) = (Arc::clone(&request), ctx.clone());
            running.spawn(async move { Self::send_to_upstream(&upstream, &request, &ctx).await });
        }

        let mut answers = Vec::with_capacity(running.len());
        let mut last_error = UpstreamError::NoHealthyUpstreams;
        let mut deadline = None;
        loop {
            let next = match deadline {
                None => running.join_next().await,
                Some(deadline) => {
                    timeout_at(deadline, running.join_next()).await.unwrap_or_default()
                }
            };
            match next {
                Some(Ok(Ok(answer))) => {
                    deadline.get_or_insert_with(|| Instant::now() + WAIT_FOR_OTHERS);
                    answers.push(answer);
                }
                Some(Ok(Err(e))) => last_error = last_error.or_more_useful(e),
                Some(Err(_)) => {}
                None => break,
            }
        }
        // The others end by their own timeout, so that it is noticed if they do not answer
        running.detach_all();

        if answers.is_empty() {
            Err(last_error)
        } else {
            Ok(answers)
        }
    }
}
