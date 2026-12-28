//! Answers requests for single receipts and for logs from the receipts of whole blocks.
//!
//! No hash covers a single receipt or the result of a filter, so a provider can change them, and it
//! can leave out logs. But the header of a block covers all of its receipts together. So Prism
//! requests all receipts of the block, compares them with the header, and takes the answer from
//! them. This needs more requests, so it is only done if it is wanted, see
//! [`VerificationConfig`](crate::verification::VerificationConfig).
//!
//! If this is not possible, for example because no provider offers `eth_getBlockReceipts`, the
//! request is answered as usual, but the answer is not cached. Before that, other providers are
//! asked: otherwise a single one could prevent the check with something unknown in its answer.

use super::{
    engine::SharedContext,
    errors::ProxyError,
    handlers::{BlocksHandler, ReceiptsFetch, RequestedBlock},
};
use crate::{
    cache::{reorg_manager::Head, types::BlockHeader},
    metrics::record_checked_request,
    types::{JsonRpcRequest, JsonRpcResponse},
    upstream::errors::UpstreamError,
    utils::hex_buffer::{format_hash32, format_hex_u64},
    verification::{is_other_receipt, logs::LogQuery, Check, ReceiptsMatch, Verifier},
};
use futures::{StreamExt, TryStreamExt};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use tracing::debug;

/// How many blocks are checked at the same time for one request.
const PARALLEL_BLOCKS: usize = 8;

/// How many blocks are loaded at the same time to find logs, for all requests together.
const MAX_LOADING_BLOCKS: usize = 64;

/// How many providers are asked in addition if the answer of the first one cannot be used.
const OTHER_PROVIDERS: usize = 2;

/// How often a receipt is requested if it does not match its block.
const RECEIPT_ATTEMPTS: usize = 3;

/// How long to wait before the next attempt. After a reorg, the providers need a moment.
const RECEIPT_PAUSE: Duration = Duration::from_millis(500);

/// How many blocks of a request for logs are loaded again because they are from another chain.
const MAX_REPLACED_BLOCKS: usize = 32;

/// Why there are no checked receipts.
enum Failure {
    /// The providers say that it does not exist.
    Missing,
    /// Nothing is known about them, so the request is answered as usual.
    Unchecked,
    /// The providers only have content that does not match.
    Wrong(ProxyError),
}

impl Failure {
    fn wrong(block: u64) -> Self {
        Self::Wrong(UpstreamError::NoMatchingAnswer(block).into())
    }
}

/// Returns the result of a request, if there is one.
fn result_of(response: Result<JsonRpcResponse, ProxyError>) -> Result<Value, Failure> {
    use UpstreamError::{HashMismatch, NoMatchingAnswer};
    match response {
        Ok(response) if response.error.is_some() => Err(Failure::Unchecked),
        Ok(response) => response.result.filter(|result| !result.is_null()).ok_or(Failure::Missing),
        Err(error @ ProxyError::Upstream(HashMismatch(_) | NoMatchingAnswer(_))) => {
            Err(Failure::Wrong(error))
        }
        Err(error) => {
            debug!(%error, "cannot request a block for a check");
            Err(Failure::Unchecked)
        }
    }
}

/// The answer to a request for a receipt.
enum FoundReceipt {
    Checked(JsonRpcResponse),
    /// Nobody has something that can be checked
    Unchecked(JsonRpcResponse),
}

/// The logs of one block that belong to a filter.
struct BlockLogs {
    hash: [u8; 32],
    /// The hash of the block before it
    parent: [u8; 32],
    logs: Vec<Value>,
}

/// Loads the receipts of blocks and compares them with the headers.
#[derive(Clone)]
pub(super) struct CheckedReceipts {
    ctx: Arc<SharedContext>,
    blocks: Arc<BlocksHandler>,
    loading: Arc<Semaphore>,
}

impl CheckedReceipts {
    pub(super) fn new(ctx: Arc<SharedContext>) -> Self {
        let blocks = Arc::new(BlocksHandler::new(Arc::clone(&ctx)));
        Self { ctx, blocks, loading: Arc::new(Semaphore::new(MAX_LOADING_BLOCKS)) }
    }

    fn verifier(&self) -> &Verifier {
        self.ctx.upstream_manager.verifier()
    }

    /// Returns the hash of a block if it is known without a request.
    fn known_hash(&self, block: RequestedBlock) -> Option<[u8; 32]> {
        match block {
            RequestedBlock::Hash(hash) => Some(hash),
            RequestedBlock::Number(number) => {
                let proven = self.verifier().proven_blocks().get(number);
                proven
                    .map(|proven| proven.hash.0)
                    .or_else(|| Some(self.ctx.cache_manager.get_header_by_number(number)?.hash))
            }
        }
    }

    /// Returns number and hash of a block, after its header was compared with the hash, and if
    /// wanted also its transactions.
    ///
    /// If the light client has proven another block, or if the header has something unknown, other
    /// providers are asked. With consensus, they have to send the block that was agreed on.
    async fn load_block(
        &self,
        block: RequestedBlock,
        with_transactions: bool,
    ) -> Result<(u64, [u8; 32]), Failure> {
        let find = |hash: [u8; 32]| {
            let number = self.verifier().number_of(hash.into(), with_transactions)?;
            Some((number, hash))
        };
        if let Some(found) = self.known_hash(block).and_then(find) {
            return Ok(found);
        }
        let (method, param) = match block {
            RequestedBlock::Number(number) => ("eth_getBlockByNumber", format_hex_u64(number)),
            RequestedBlock::Hash(hash) => ("eth_getBlockByHash", format_hash32(&hash)),
        };
        let request =
            JsonRpcRequest::new(method, Some(json!([param, with_transactions])), json!(1));

        // This also stores the block, which is needed to store its receipts
        let answer = match block {
            RequestedBlock::Number(_) => {
                self.blocks.handle_block_by_number_request(request.clone()).await
            }
            RequestedBlock::Hash(_) => {
                self.blocks.handle_block_by_hash_request(request.clone()).await
            }
        };
        let serving = answer.as_ref().ok().and_then(|answer| answer.serving_upstream.clone());
        let mut asked: Vec<_> = serving.into_iter().collect();
        // If nobody has an answer that matches, the router has asked others already
        let mut result = result_of(answer)?;
        let consensus = self.ctx.upstream_manager.get_consensus_engine();
        let agreed = if consensus.requires_consensus(method).await {
            Some(Head::from_json(&result).ok_or(Failure::Unchecked)?.hash)
        } else {
            None
        };

        let mut failure = Failure::Unchecked;
        for others in (0..=OTHER_PROVIDERS).rev() {
            let hash = Head::from_json(&result).map(|head| head.hash);
            let is_wanted = |hash: &[u8; 32]| match block {
                RequestedBlock::Hash(wanted) => *hash == wanted,
                RequestedBlock::Number(_) => agreed.is_none_or(|agreed| *hash == agreed),
            };
            if let Some(hash) = hash.filter(is_wanted) {
                if let Some(error) = self.other_proven_block(block, hash) {
                    failure = error;
                } else if let Some(found) = find(hash) {
                    return Ok(found);
                }
            }
            if others == 0 {
                break;
            }
            let Some(answer) = self.ctx.upstream_manager.ask_next(&request, &mut asked).await
            else {
                break;
            };
            result = result_of(answer.map_err(ProxyError::from)).unwrap_or_default();
        }
        Err(failure)
    }

    /// Returns a failure if the light client has proven another block with this number. Before it
    /// is final, this can be a reorg, and the request is answered as usual.
    fn other_proven_block(&self, block: RequestedBlock, hash: [u8; 32]) -> Option<Failure> {
        let RequestedBlock::Number(number) = block else {
            // Whoever knows the hash of a replaced block may still ask for it
            return None;
        };
        let proven = self.verifier().proven_blocks().get(number)?;
        if proven.hash.0 == hash {
            None
        } else if proven.is_final || self.verifier().is_strict() {
            Some(Failure::wrong(number))
        } else {
            Some(Failure::Unchecked)
        }
    }

    /// Compares receipts with the block that has this hash, and returns them again.
    async fn compare(
        &self,
        hash: [u8; 32],
        receipts: Vec<Value>,
    ) -> Result<(ReceiptsMatch, Vec<Value>), Failure> {
        let upstreams = Arc::clone(&self.ctx.upstream_manager);
        let check = tokio::task::spawn_blocking(move || {
            (upstreams.verifier().compare_receipts(hash.into(), &receipts), receipts)
        });
        check.await.map_err(|_| Failure::Unchecked)
    }

    /// Requests the receipts of a block while the block itself is requested as well.
    ///
    /// Returns `None` if the block is known already, or if several providers have to agree on the
    /// receipts. Then it is better to wait for the block.
    async fn request_early(
        &self,
        block: RequestedBlock,
    ) -> Option<(JsonRpcResponse, ReceiptsFetch)> {
        const METHOD: &str = "eth_getBlockReceipts";
        let RequestedBlock::Number(number) = block else {
            return None;
        };
        let hash = self.known_hash(block);
        if hash.is_some_and(|hash| self.verifier().number_of(hash.into(), true).is_some()) ||
            self.ctx
                .upstream_manager
                .get_consensus_engine()
                .requires_consensus(METHOD)
                .await
        {
            return None;
        }
        let params = json!([format_hex_u64(number)]);
        let request = JsonRpcRequest::new(METHOD, Some(params), json!(1));
        self.blocks.fetch_receipts(&request).await.ok()
    }

    /// Returns the header of a block and its receipts, if all of them are cached. Only what was
    /// checked is stored.
    fn cached_receipts(&self, block: RequestedBlock) -> Option<(Arc<BlockHeader>, Vec<Value>)> {
        let header = match block {
            RequestedBlock::Number(number) => self.ctx.cache_manager.get_header_by_number(number),
            RequestedBlock::Hash(hash) => self.ctx.cache_manager.get_header_by_hash(&hash),
        }?;
        // By its hash, because the block with this number can change
        match self.blocks.receipts_from_cache(RequestedBlock::Hash(header.hash))? {
            Value::Array(receipts) => Some((header, receipts)),
            _ => None,
        }
    }

    /// Returns the hash of a block and all of its receipts, after they were compared with its
    /// header and transactions.
    async fn load_receipts(
        &self,
        block: RequestedBlock,
    ) -> Result<([u8; 32], Vec<Value>), Failure> {
        if let Some((header, receipts)) = self.cached_receipts(block) {
            return Ok((header.hash, receipts));
        }
        // Both requests at the same time save a round trip
        let (loaded, early) = tokio::join!(self.load_block(block, true), self.request_early(block));
        let (number, hash) = loaded?;
        let mut asked = Vec::new();
        if let Some((response, started)) = early {
            let receipts = response.result.as_ref().and_then(Value::as_array).cloned();
            if let Some(receipts) = receipts {
                match self.compare(hash, receipts).await? {
                    (ReceiptsMatch::Yes, receipts) => {
                        self.blocks.cache_receipts(&response, block, started).await;
                        return Ok((hash, receipts));
                    }
                    (ReceiptsMatch::Unknown, _) => asked.extend(response.serving_upstream),
                    // Now that the block is known, the router asks other providers
                    (ReceiptsMatch::No, _) => {}
                }
            }
        }
        let by_hash = json!({"blockHash": format_hash32(&hash)});
        let is_by_number = matches!(block, RequestedBlock::Number(_));
        let param = if is_by_number {
            json!(format_hex_u64(number))
        } else {
            by_hash.clone()
        };
        let request =
            |param| JsonRpcRequest::new("eth_getBlockReceipts", Some(json!([param])), json!(1));
        let mut failure = Failure::Unchecked;
        if asked.is_empty() {
            let answer = self.blocks.handle_block_receipts_request(request(param.clone())).await;
            asked.extend(answer.as_ref().ok().and_then(|answer| answer.serving_upstream.clone()));
            let mut result = match result_of(answer) {
                // The block exists, so they just do not offer its receipts
                Err(Failure::Missing) => return Err(Failure::Unchecked),
                result => self.compare_result(hash, result?).await?,
            };
            if result.0 == ReceiptsMatch::No && is_by_number {
                // They can be from another block with the same number
                let answer = self.blocks.handle_block_receipts_request(request(by_hash)).await;
                if let Ok(receipts) = result_of(answer) {
                    result = self.compare_result(hash, receipts).await?;
                }
            }
            match result {
                (ReceiptsMatch::Yes, receipts) => return Ok((hash, receipts)),
                (ReceiptsMatch::No, _) => failure = Failure::wrong(number),
                (ReceiptsMatch::Unknown, _) => {}
            }
        }
        for _ in 0..OTHER_PROVIDERS {
            let started = self.blocks.start_receipts_fetch();
            let request = request(param.clone());
            let Some(answer) = self.ctx.upstream_manager.ask_next(&request, &mut asked).await
            else {
                break;
            };
            let Ok(response) = answer else {
                continue;
            };
            let Some(receipts) = response.result.clone() else {
                continue;
            };
            match self.compare_result(hash, receipts).await? {
                (ReceiptsMatch::Yes, receipts) => {
                    self.blocks.cache_receipts(&response, block, started).await;
                    return Ok((hash, receipts));
                }
                (ReceiptsMatch::No, _) => failure = Failure::wrong(number),
                (ReceiptsMatch::Unknown, _) => {}
            }
        }
        Err(failure)
    }

    /// Like [`Self::compare`]. If this is no list, nothing is known about it.
    async fn compare_result(
        &self,
        hash: [u8; 32],
        result: Value,
    ) -> Result<(ReceiptsMatch, Vec<Value>), Failure> {
        match result {
            Value::Array(receipts) => self.compare(hash, receipts).await,
            _ => Ok((ReceiptsMatch::Unknown, Vec::new())),
        }
    }

    /// Compares the receipt in this answer with its block, and returns the one from the block.
    ///
    /// If nobody has something that can be checked, this is the receipt of a provider. It must not
    /// be cached. Returns `None` if the check is not wanted, or if there is no receipt: then there
    /// is nothing to compare.
    ///
    /// # Errors
    /// Returns an error if the providers only have receipts that do not match, or receipts of
    /// blocks that do not exist.
    pub(super) async fn check_receipt(
        &self,
        request: &JsonRpcRequest,
        response: &JsonRpcResponse,
    ) -> Result<Option<JsonRpcResponse>, ProxyError> {
        let is_missing = response.result.as_ref().is_none_or(Value::is_null);
        if is_missing || !self.verifier().has_checked_receipts() {
            return Ok(None);
        }
        let (outcome, result) = match self.find_receipt(request, response.clone()).await {
            Ok(FoundReceipt::Checked(response)) => ("checked", Ok(Some(response))),
            Ok(FoundReceipt::Unchecked(response)) => ("not_checked", Ok(Some(response))),
            Err(error) => ("wrong", Err(error)),
        };
        record_checked_request(&request.method, outcome);
        result
    }

    /// The first provider decides which block is loaded for the check. So if this does not work,
    /// the next one is asked for the receipt.
    async fn find_receipt(
        &self,
        request: &JsonRpcRequest,
        mut response: JsonRpcResponse,
    ) -> Result<FoundReceipt, ProxyError> {
        let wanted = request.params.as_ref().and_then(|params| params[0].as_str());
        let Some(wanted) = wanted else {
            return Ok(FoundReceipt::Unchecked(response));
        };
        let mut asked: Vec<_> = response.serving_upstream.clone().into_iter().collect();
        // A receipt that nobody can check, and the number of its block
        let mut unchecked: Option<(JsonRpcResponse, u64)> = None;
        let mut others: Vec<(JsonRpcResponse, u64)> = Vec::new();
        let mut error = ProxyError::from(UpstreamError::InvalidResponse(
            "the receipt has no block number".to_string(),
        ));
        // Whether there may have been a reorg, or the block is too new for some of the providers
        let mut needs_time = false;
        for attempt in 0..RECEIPT_ATTEMPTS {
            if attempt > 0 {
                if needs_time {
                    tokio::time::sleep(RECEIPT_PAUSE).await;
                }
                let next = self.ctx.upstream_manager.ask_next(request, &mut asked).await;
                let next = match next {
                    Some(next) => next.map_err(ProxyError::from),
                    None if needs_time => self.ctx.forward_to_upstream(request).await,
                    None => break,
                };
                let Ok(next) = next else {
                    continue;
                };
                response = next;
            }
            let Some(receipt) = response.result.as_ref().filter(|result| !result.is_null()) else {
                if unchecked.is_some() {
                    break;
                }
                // The transaction may be pending again
                return Ok(FoundReceipt::Checked(response));
            };
            let number =
                receipt["blockNumber"].as_str().and_then(|number| number.strip_prefix("0x"));
            let Some(number) = number.and_then(|number| u64::from_str_radix(number, 16).ok())
            else {
                needs_time = false;
                continue;
            };
            if unchecked.as_ref().is_some_and(|(_, other)| *other == number) {
                // Two providers name this block
                break;
            }
            let receipts = match self.load_receipts(RequestedBlock::Number(number)).await {
                Ok((_, receipts)) => receipts,
                Err(Failure::Unchecked) => {
                    needs_time = false;
                    unchecked.get_or_insert((response.clone(), number));
                    continue;
                }
                Err(Failure::Missing) => {
                    debug!(block = number, "nobody has the block of a receipt");
                    needs_time = true;
                    error = UpstreamError::NoMatchingAnswer(number).into();
                    others.push((response.clone(), number));
                    continue;
                }
                Err(Failure::Wrong(wrong)) => {
                    needs_time = false;
                    error = wrong;
                    continue;
                }
            };
            let is_wanted = |receipt: &&Value| {
                let hash = receipt["transactionHash"].as_str();
                hash.is_some_and(|hash| hash.eq_ignore_ascii_case(wanted))
            };
            let Some(found) = receipts.iter().find(is_wanted) else {
                debug!(block = number, "the block does not contain the transaction of a receipt");
                self.penalize(&response, number);
                needs_time = true;
                error = UpstreamError::NoMatchingAnswer(number).into();
                others.push((response.clone(), number));
                continue;
            };
            if is_other_receipt(found, receipt) {
                self.penalize(&response, number);
            }
            let proven = self.verifier().proven_blocks().get(number);
            if proven.is_some_and(|proven| proven.is_final) {
                // The transaction is certainly in this block
                for (other, _) in others.iter().filter(|(_, other)| *other != number) {
                    self.blame(other, number);
                }
            }
            response.result = Some(found.clone());
            return Ok(FoundReceipt::Checked(response));
        }
        unchecked.map(|(response, _)| FoundReceipt::Unchecked(response)).ok_or(error)
    }

    /// Lets the provider of a wrong receipt be asked last for a while. If the receipt is about
    /// another block, this can be a reorg, unless the block is final.
    fn penalize(&self, response: &JsonRpcResponse, number: u64) {
        let known =
            self.known_hash(RequestedBlock::Number(number)).map(|hash| format_hash32(&hash));
        let named = response.result.as_ref().and_then(|receipt| receipt["blockHash"].as_str());
        let proven = self.verifier().proven_blocks().get(number);
        let is_same_block = known.is_some() && known.as_deref() == named;
        if is_same_block || proven.is_some_and(|proven| proven.is_final) {
            self.blame(response, number);
        }
    }

    fn blame(&self, response: &JsonRpcResponse, number: u64) {
        let Some(name) = &response.serving_upstream else {
            return;
        };
        let upstreams = self.ctx.upstream_manager.get_all_upstreams();
        if let Some(upstream) = upstreams.iter().find(|other| other.config().name == *name) {
            upstream.penalize_wrong(Check::Receipts, number);
        }
    }

    /// Returns the logs for this request from the receipts of the blocks, and the range of blocks.
    ///
    /// Returns `None` if this is not wanted or not possible.
    ///
    /// # Errors
    /// Returns an error if the providers only have blocks or receipts that do not match.
    pub(super) async fn find_logs(
        &self,
        request: &JsonRpcRequest,
    ) -> Result<Option<Vec<Value>>, ProxyError> {
        let Some(max_blocks) = self.verifier().max_checked_log_blocks() else {
            return Ok(None);
        };
        let result = match self.read_filter(request, max_blocks) {
            Some((query, blocks)) => self.logs_in(query, blocks).await,
            None => Err(Failure::Unchecked),
        };
        let (outcome, result) = match result {
            Ok(logs) => ("checked", Ok(Some(logs))),
            Err(Failure::Missing | Failure::Unchecked) => ("not_checked", Ok(None)),
            Err(Failure::Wrong(error)) => ("wrong", Err(error)),
        };
        record_checked_request(&request.method, outcome);
        result
    }

    /// Reads the filter and its blocks. Returns `None` if there are too many, if they do not exist
    /// yet, or if the filter has something that is not known.
    fn read_filter(
        &self,
        request: &JsonRpcRequest,
        max_blocks: u64,
    ) -> Option<(LogQuery, Vec<RequestedBlock>)> {
        let params = request.params.as_ref()?;
        let filter = params.get(0)?;
        let query = LogQuery::read(filter)?;
        let field = |name: &str| filter.get(name).filter(|value| !value.is_null());
        if field("blockHash").is_some() {
            if field("fromBlock").or_else(|| field("toBlock")).is_some() {
                return None;
            }
            let block = json!([{"blockHash": field("blockHash")}]);
            return Some((query, vec![RequestedBlock::from_params(Some(&block))?]));
        }
        let tip = self.ctx.cache_manager.get_current_tip();
        let number = |name: &str| match field(name).map(Value::as_str) {
            None | Some(Some("latest")) => Some(tip),
            Some(Some("earliest")) => Some(0),
            Some(text) => u64::from_str_radix(text?.strip_prefix("0x")?, 16).ok(),
        };
        let (first, last) = (number("fromBlock")?, number("toBlock")?);
        if first > last || last > tip || last - first >= max_blocks {
            return None;
        }
        Some((query, (first..=last).map(RequestedBlock::Number).collect()))
    }

    async fn logs_in(
        &self,
        query: LogQuery,
        blocks: Vec<RequestedBlock>,
    ) -> Result<Vec<Value>, Failure> {
        let query = Arc::new(query);
        let first = blocks.first().copied();
        let found = futures::stream::iter(blocks.into_iter().map(|block| {
            let (this, query) = (self.clone(), Arc::clone(&query));
            async move { this.logs_in_block(&query, block).await }
        }));
        let mut found: Vec<BlockLogs> = found.buffered(PARALLEL_BLOCKS).try_collect().await?;
        if let Some(RequestedBlock::Number(first)) = first {
            self.link(&query, first, &mut found).await?;
        }
        Ok(found.into_iter().flat_map(|block| block.logs).collect())
    }

    /// Makes sure that these blocks, whose numbers start with `first`, are from one chain.
    ///
    /// Each of them was requested by its number. During a reorg, some can be from the old chain:
    /// because it happened in the meantime, because they were cached, or because the providers do
    /// not agree yet. The last block decides, and the ones before it are requested by the hash
    /// that the next block names. Without a reorg, this needs no request.
    async fn link(
        &self,
        query: &LogQuery,
        first: u64,
        found: &mut [BlockLogs],
    ) -> Result<(), Failure> {
        let mut replaced = 0;
        for index in (0..found.len().saturating_sub(1)).rev() {
            let number = first + index as u64;
            let parent = found[index + 1].parent;
            if found[index].hash == parent {
                continue;
            }
            debug!(block = number, "a block for logs is from another chain than the next one");
            if let Some(failure) = self.other_proven_block(RequestedBlock::Number(number), parent) {
                return Err(failure);
            }
            replaced += 1;
            if replaced > MAX_REPLACED_BLOCKS {
                return Err(Failure::Unchecked);
            }
            found[index] = self.logs_in_block(query, RequestedBlock::Hash(parent)).await?;
        }
        Ok(())
    }

    async fn logs_in_block(
        &self,
        query: &LogQuery,
        block: RequestedBlock,
    ) -> Result<BlockLogs, Failure> {
        if let Some((header, receipts)) = self.cached_receipts(block) {
            let logs = query.find_in(&receipts);
            return Ok(BlockLogs { hash: header.hash, parent: header.parent_hash, logs });
        }
        // Never closed, so this cannot fail
        let _permit = self.loading.acquire().await;
        // The header says if the block can have such logs, and is much smaller than the block
        let (_, mut hash) = self.load_block(block, false).await?;
        let mut logs = Vec::new();
        if self.verifier().may_have_logs(hash.into(), query) {
            // After a reorg, this can be another block than before
            let (loaded, receipts) = self.load_receipts(block).await?;
            hash = loaded;
            logs = query.find_in(&receipts);
        }
        let parent = self.verifier().parent_of(hash.into()).ok_or(Failure::Unchecked)?;
        Ok(BlockLogs { hash, parent: parent.0, logs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        alerts::AlertManager,
        cache::{CacheManager, CacheManagerConfig},
        chain::ChainState,
        metrics::MetricsCollector,
        types::UpstreamConfig,
        upstream::{UpstreamManager, UpstreamManagerBuilder},
        verification::{block_hash, VerificationConfig},
    };

    fn checked_receipts(
        upstreams: Arc<UpstreamManager>,
        state: Arc<ChainState>,
    ) -> CheckedReceipts {
        let cache = CacheManager::new(&CacheManagerConfig::default(), state).unwrap();
        CheckedReceipts::new(Arc::new(SharedContext {
            cache_manager: Arc::new(cache),
            upstream_manager: upstreams,
            metrics_collector: Arc::new(MetricsCollector::new().unwrap()),
            alert_manager: Arc::new(AlertManager::new()),
        }))
    }

    /// The next block names another one than the light client has proven.
    #[tokio::test]
    async fn test_a_proven_block_is_not_replaced_by_the_one_that_the_next_block_names() {
        for (strict, is_final) in [(false, false), (false, true), (true, false)] {
            let config = VerificationConfig { strict, logs: true, ..Default::default() };
            let state = Arc::new(ChainState::new());
            let builder = UpstreamManagerBuilder::new().verification_config(config);
            let upstreams = Arc::new(builder.chain_state(Arc::clone(&state)).build().unwrap());
            let blocks = upstreams.proven_blocks();
            if is_final {
                blocks.finalize((100, [1; 32].into())).unwrap();
            } else {
                blocks.finalize((99, [9; 32].into())).unwrap();
                assert!(blocks.add_head((100, [1; 32].into()), [9; 32].into()));
            }
            let checked = checked_receipts(upstreams, state);
            let query = LogQuery::read(&json!({})).unwrap();
            let block = |hash, parent| BlockLogs {
                hash: [hash; 32],
                parent: [parent; 32],
                logs: Vec::new(),
            };
            let same_chain = &mut [block(1, 9), block(2, 1)];
            assert!(checked.link(&query, 100, same_chain).await.is_ok());
            let result = checked.link(&query, 100, &mut [block(1, 9), block(3, 7)]).await;
            if strict || is_final {
                assert!(matches!(result, Err(Failure::Wrong(_))));
            } else {
                // This can be a reorg, so the request is answered as usual
                assert!(matches!(result, Err(Failure::Unchecked)));
            }
        }
    }

    /// The only provider returns a block without logs, but another one is proven.
    #[tokio::test]
    async fn test_logs_of_another_block_than_the_proven_one_are_not_used() {
        const NUMBER: u64 = 100;
        let json = include_str!("../verification/test_data/hoodi-1049850.json");
        let mut block = serde_json::from_str::<Value>(json).unwrap()["block"].take();
        block["number"] = json!(format_hex_u64(NUMBER));
        block["transactions"] = json!([]);
        for root in ["transactionsRoot", "receiptsRoot"] {
            block[root] = json!(alloy_consensus::EMPTY_ROOT_HASH);
        }
        block["logsBloom"] = json!(format!("0x{}", "00".repeat(256)));
        let hash = block_hash(&block).unwrap();
        block["hash"] = json!(format_hash32(&hash));
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/")
            .with_body(json!({"jsonrpc": "2.0", "id": 1, "result": block}).to_string())
            .create_async()
            .await;

        for (proven, is_final) in
            [(None, false), (Some(hash), true), (Some([7; 32]), false), (Some([7; 32]), true)]
        {
            let state = Arc::new(ChainState::new());
            let _ = state.update_tip_simple(NUMBER + 50).await;
            let config = VerificationConfig { logs: true, ..VerificationConfig::default() };
            let builder = UpstreamManagerBuilder::new().verification_config(config);
            let upstreams = Arc::new(builder.chain_state(Arc::clone(&state)).build().unwrap());
            upstreams.add_upstream(UpstreamConfig {
                name: "node".into(),
                url: server.url(),
                chain_id: 1,
                ..UpstreamConfig::default()
            });
            if let Some(proven) = proven {
                let blocks = upstreams.proven_blocks();
                if is_final {
                    blocks.finalize((NUMBER, proven.into())).unwrap();
                } else {
                    blocks.finalize((NUMBER - 1, [1; 32].into())).unwrap();
                    assert!(blocks.add_head((NUMBER, proven.into()), [1; 32].into()));
                }
            }
            let checked = checked_receipts(upstreams, state);
            let filter = json!([{"fromBlock": "0x64", "toBlock": "0x64"}]);
            let request = JsonRpcRequest::new("eth_getLogs", Some(filter), json!(1));
            let result = checked.find_logs(&request).await;
            match (proven == Some([7; 32]), is_final) {
                (false, _) => assert_eq!(result.unwrap(), Some(Vec::new())),
                // This can be a reorg, so the request is answered as usual
                (true, false) => assert_eq!(result.unwrap(), None),
                (true, true) => assert!(result.is_err(), "{result:?}"),
            }
        }
    }
}
