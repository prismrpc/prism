//! Consensus about the hash of a block instead of its whole content.
//!
//! A block with full transactions and the receipts of a block are large, and the hash of the block
//! covers them. So it is enough if one upstream sends them, and the others confirm the hash.
//!
//! This is only a shortcut. Whenever something does not match, cannot be compared or fails, the
//! caller compares whole answers instead. Only the few fields that cannot be calculated, such as
//! `size`, are not compared here.

use super::{RoutingContext, SmartRouter};
use crate::{
    types::{Agreement, JsonRpcRequest, JsonRpcResponse},
    upstream::{
        answers::CheckedResponse,
        consensus::{ConsensusConfig, ConsensusEngine},
        endpoint::UpstreamEndpoint,
        FailureBehavior,
    },
    utils::hex_buffer::format_hex_u64,
    verification::{Check, PartOutcome, Requested, RequestedBlock},
};
use alloy_primitives::B256;
use futures::future::join_all;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;
use tracing::debug;

/// Returns what is requested if the hash of a block covers the whole answer.
fn requested_content(request: &JsonRpcRequest) -> Option<(Requested, RequestedBlock)> {
    let requested = Requested::by(request)?;
    let block = match requested {
        // Without the transactions, the answer is small and nothing covers their hashes
        Requested::Block(block) if request.params.as_ref()?.get(1)? == true => block,
        Requested::Receipts(block) => block,
        _ => return None,
    };
    (block != RequestedBlock::Tag).then_some((requested, block))
}

/// Returns `true` if everything that the hash covers was compared and matches, and in receipts also
/// the fields that can be calculated.
fn is_complete(requested: Requested, answer: &CheckedResponse) -> bool {
    let needed = match requested {
        Requested::Block(_) => [Check::Header, Check::Transactions],
        _ => [Check::Receipts, Check::ReceiptTransactions],
    };
    let is_fine = |(check, outcome): &(Check, PartOutcome)| match check {
        // Another block with a requested hash
        Check::Chain => matches!(outcome, PartOutcome::Verified | PartOutcome::Unchecked),
        _ => *outcome == PartOutcome::Verified,
    };
    needed
        .iter()
        .all(|check| answer.parts.contains(&(*check, PartOutcome::Verified))) &&
        answer.parts.iter().all(is_fine)
}

impl SmartRouter {
    /// Answers a request for a block or its receipts with the content of one upstream, if enough
    /// others confirm the hash of the block.
    ///
    /// Nobody is asked for the hash if the light client has proven the block, if enough upstreams
    /// have confirmed it before, or if the client asks for this hash. Returns `None` if whole
    /// answers have to be compared.
    pub(super) async fn agree_on_hash(
        request: &JsonRpcRequest,
        ctx: &RoutingContext,
    ) -> Option<JsonRpcResponse> {
        let engine = &ctx.consensus_engine;
        let config = engine.get_config().await;
        let may_be_used = config.compare_hashes &&
            !matches!(config.failure_behavior, FailureBehavior::ReturnError) &&
            !config.ignore_fields.contains_key(&request.method) &&
            ctx.load_balancer.answer_checks().verifier().is_enabled();
        if !may_be_used {
            return None;
        }
        let (requested, block) = requested_content(request)?;
        let number = match block {
            // Clients that wait for the next block ask for it all the time
            RequestedBlock::Number(number) if number > ctx.chain_state.current_tip() => return None,
            RequestedBlock::Number(number) => Some(number),
            _ => None,
        };

        let (candidates, _) = ctx.get_upstreams_for_consensus(request).await;
        let mut candidates = engine.filter_available_upstreams(candidates).await;
        if candidates.len() < config.min_count {
            return None;
        }
        let first = Self::select_upstream(&candidates, ctx).await?;
        candidates.retain(|candidate| !Arc::ptr_eq(candidate, &first));

        let limit = Duration::from_secs(config.timeout_seconds);
        let answer = Self::send_and_check(&first, request, ctx);
        let (answer, confirmed) = match number {
            Some(number) if Self::settled_hash(number, ctx).is_none() => {
                let votes = Self::ask_for_hash(number, candidates, &config, ctx);
                timeout(limit, async { tokio::join!(answer, votes) }).await.ok()?
            }
            _ => (timeout(limit, answer).await.ok()?, None),
        };
        let mut answer = answer.ok().filter(|answer| is_complete(requested, answer))?;
        if let Some(number) = number {
            let (_, hash) = requested.block_in(answer.response.result.as_ref()?)?;
            let is_settled = Self::settled_hash(number, ctx) == Some(hash);
            if !is_settled && confirmed != Some(hash) {
                debug!(block = number, method = %request.method, "no agreement about the hash");
                return None;
            }
            engine.remember_agreed_block(number, hash, ctx.chain_state.current_tip());
        }
        ConsensusEngine::record_agreement(&request.method);
        answer.response.agreement =
            Some(Agreement { is_reached: true, height: None, only_for: None });
        Some(answer.response)
    }

    /// Returns the hash of a block if nobody has to be asked for it.
    fn settled_hash(number: u64, ctx: &RoutingContext) -> Option<B256> {
        let proven = ctx.load_balancer.answer_checks().verifier().proven_blocks().get(number);
        proven
            .map(|proven| proven.hash)
            .or_else(|| ctx.consensus_engine.agreed_block(number))
    }

    /// Asks as many of these upstreams for the hash of the block as are needed in addition to the
    /// one that sends the content. Returns the hash if all of them have the same.
    async fn ask_for_hash(
        number: u64,
        upstreams: Vec<Arc<UpstreamEndpoint>>,
        config: &ConsensusConfig,
        ctx: &RoutingContext,
    ) -> Option<B256> {
        let params = json!([format_hex_u64(number), false]);
        let request = JsonRpcRequest::new("eth_getBlockByNumber", Some(params), json!(1));
        let needed = config.min_count - 1;
        let answers = upstreams.iter().take(needed).map(|upstream| {
            let request = &request;
            async move { Self::send_and_check(upstream, request, ctx).await.ok() }
        });
        let hash_in = |answer: Option<CheckedResponse>| {
            let result = answer?.response.result.filter(|result| !Value::is_null(result))?;
            Requested::Block(RequestedBlock::Number(number)).hash_in(&result)
        };
        let hashes: Option<Vec<_>> = join_all(answers).await.into_iter().map(hash_in).collect();
        let hashes = hashes.filter(|hashes| hashes.len() == needed)?;
        let first = *hashes.first()?;
        hashes.iter().all(|hash| *hash == first).then_some(first)
    }
}
