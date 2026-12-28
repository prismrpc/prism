//! Answers requests for single receipts and for logs from the receipts of whole blocks.
//!
//! No hash covers a single receipt or the result of a filter, so a provider can change them, and it
//! can leave out logs. But the header of a block covers all of its receipts together. So Prism
//! requests all receipts of the block, compares them with the header, and takes the answer from
//! them. This needs more requests, so it is only done if it is wanted, see
//! [`VerificationConfig`](crate::verification::VerificationConfig).
//!
//! If this is not possible, for example because no provider offers `eth_getBlockReceipts`, the
//! request is answered as usual, but the answer is not cached.

use super::{
    engine::SharedContext,
    errors::ProxyError,
    handlers::{BlocksHandler, ReceiptsFetch, RequestedBlock},
};
use crate::{
    cache::reorg_manager::Head,
    metrics::record_checked_request,
    types::{JsonRpcRequest, JsonRpcResponse},
    upstream::errors::UpstreamError,
    utils::hex_buffer::{format_hash32, format_hex_u64},
    verification::{is_same_receipt, logs::LogQuery, Check, ReceiptsMatch, Verifier},
};
use futures::{StreamExt, TryStreamExt};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tracing::debug;

/// How many blocks are checked at the same time for one request.
const PARALLEL_BLOCKS: usize = 8;

/// How often a receipt is requested if it does not match its block.
const RECEIPT_ATTEMPTS: usize = 3;

/// How long to wait before the next attempt. After a reorg, the providers need a moment.
const RECEIPT_PAUSE: Duration = Duration::from_millis(500);

/// Why there are no checked receipts.
enum Failure {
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
        Ok(response) => {
            response.result.filter(|result| !result.is_null()).ok_or(Failure::Unchecked)
        }
        Err(error @ ProxyError::Upstream(HashMismatch(_) | NoMatchingAnswer(_))) => {
            Err(Failure::Wrong(error))
        }
        Err(error) => {
            debug!(%error, "cannot request a block for a check");
            Err(Failure::Unchecked)
        }
    }
}

/// Counts what became of a request that should be checked.
fn record<T>(method: &str, result: Result<T, Failure>) -> Result<Option<T>, ProxyError> {
    let outcome = match &result {
        Ok(_) => "checked",
        Err(Failure::Unchecked) => "not_checked",
        Err(Failure::Wrong(_)) => "wrong",
    };
    record_checked_request(method, outcome);
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Failure::Unchecked) => Ok(None),
        Err(Failure::Wrong(error)) => Err(error),
    }
}

/// Loads the receipts of blocks and compares them with the headers.
#[derive(Clone)]
pub(super) struct CheckedReceipts {
    ctx: Arc<SharedContext>,
    blocks: Arc<BlocksHandler>,
}

impl CheckedReceipts {
    pub(super) fn new(ctx: Arc<SharedContext>) -> Self {
        let blocks = Arc::new(BlocksHandler::new(Arc::clone(&ctx)));
        Self { ctx, blocks }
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
        let find_in = |result: &Value| find(Head::from_json(result)?.hash);

        // This also stores the block, which is needed to store its receipts
        let through_cache = match block {
            RequestedBlock::Number(_) => {
                self.blocks.handle_block_by_number_request(request.clone()).await
            }
            RequestedBlock::Hash(_) => {
                self.blocks.handle_block_by_hash_request(request.clone()).await
            }
        };
        if let Some(found) = find_in(&result_of(through_cache)?) {
            return Ok(found);
        }
        // It was in the cache, but what was compared then is not remembered anymore
        let result = result_of(self.ctx.forward_to_upstream(&request).await)?;
        find_in(&result).ok_or(Failure::Unchecked)
    }

    async fn request_receipts(
        &self,
        param: Value,
        hash: [u8; 32],
    ) -> Result<(ReceiptsMatch, Vec<Value>), Failure> {
        let request = JsonRpcRequest::new("eth_getBlockReceipts", Some(json!([param])), json!(1));
        let result = result_of(self.blocks.handle_block_receipts_request(request).await)?;
        let Value::Array(receipts) = result else {
            return Err(Failure::Unchecked);
        };
        self.compare(hash, receipts).await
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

    /// Returns all receipts of a block, after they were compared with its header and transactions.
    async fn load_receipts(&self, block: RequestedBlock) -> Result<Vec<Value>, Failure> {
        // Only what was checked is stored
        if let Some(Value::Array(receipts)) = self.blocks.receipts_from_cache(block) {
            return Ok(receipts);
        }
        // Both requests at the same time save a round trip
        let (loaded, early) = tokio::join!(self.load_block(block, true), self.request_early(block));
        let (number, hash) = loaded?;
        if let Some((response, started)) = early {
            let receipts = response.result.as_ref().and_then(Value::as_array).cloned();
            if let Some(receipts) = receipts {
                if let (ReceiptsMatch::Yes, receipts) = self.compare(hash, receipts).await? {
                    self.blocks.cache_receipts(&response, block, started).await;
                    return Ok(receipts);
                }
            }
            // Now that the block is known, the router asks other providers if they do not match
        }
        let by_hash = json!({"blockHash": format_hash32(&hash)});
        let is_by_number = matches!(block, RequestedBlock::Number(_));
        let param = if is_by_number {
            json!(format_hex_u64(number))
        } else {
            by_hash.clone()
        };
        match self.request_receipts(param, hash).await? {
            (ReceiptsMatch::Yes, receipts) => return Ok(receipts),
            (ReceiptsMatch::Unknown, _) => return Err(Failure::Unchecked),
            (ReceiptsMatch::No, _) => {}
        }
        // They can be from another block with the same number
        if is_by_number {
            if let Ok((ReceiptsMatch::Yes, receipts)) = self.request_receipts(by_hash, hash).await {
                return Ok(receipts);
            }
        }
        Err(Failure::wrong(number))
    }

    /// Compares the receipt in this answer with its block, and returns the one from the block.
    ///
    /// Returns `None` if this is not wanted or not possible. A transaction without a receipt is not
    /// checked: there is nothing to compare.
    ///
    /// # Errors
    /// Returns an error if the providers only have receipts that do not match.
    pub(super) async fn check_receipt(
        &self,
        request: &JsonRpcRequest,
        response: &JsonRpcResponse,
    ) -> Result<Option<JsonRpcResponse>, ProxyError> {
        let is_missing = response.result.as_ref().is_none_or(Value::is_null);
        if is_missing || !self.verifier().has_checked_receipts() {
            return Ok(None);
        }
        let result = self.find_receipt(request, response.clone()).await;
        record(&request.method, result)
    }

    async fn find_receipt(
        &self,
        request: &JsonRpcRequest,
        mut response: JsonRpcResponse,
    ) -> Result<JsonRpcResponse, Failure> {
        let wanted = request.params.as_ref().and_then(|params| params[0].as_str());
        let wanted = wanted.ok_or(Failure::Unchecked)?;
        let mut last_block = 0;
        for attempt in 0..RECEIPT_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(RECEIPT_PAUSE).await;
                response = self
                    .ctx
                    .forward_to_upstream(request)
                    .await
                    .map_err(|_| Failure::wrong(last_block))?;
            }
            let Some(receipt) = response.result.as_ref().filter(|result| !result.is_null()) else {
                // The transaction may be pending again
                return Ok(response);
            };
            let block = receipt["blockNumber"].as_str();
            let number =
                block.and_then(|number| u64::from_str_radix(number.strip_prefix("0x")?, 16).ok());
            let number = number.ok_or(Failure::Unchecked)?;
            last_block = number;
            let receipts = self.load_receipts(RequestedBlock::Number(number)).await?;
            let is_wanted = |receipt: &&Value| {
                let hash = receipt["transactionHash"].as_str();
                hash.is_some_and(|hash| hash.eq_ignore_ascii_case(wanted))
            };
            let found = receipts.iter().find(is_wanted);
            if !found.is_some_and(|found| is_same_receipt(found, receipt)) {
                self.penalize(&response, receipt, number);
            }
            if let Some(found) = found {
                response.result = Some(found.clone());
                return Ok(response);
            }
            debug!(block = number, "the block does not contain the transaction of a receipt");
        }
        Err(Failure::wrong(last_block))
    }

    /// Lets the provider of a wrong receipt be asked last for a while. If the receipt is about
    /// another block, this can be a reorg, unless the block is final.
    fn penalize(&self, response: &JsonRpcResponse, receipt: &Value, number: u64) {
        let known =
            self.known_hash(RequestedBlock::Number(number)).map(|hash| format_hash32(&hash));
        let proven = self.verifier().proven_blocks().get(number);
        let is_same_block = known.is_some() && known.as_deref() == receipt["blockHash"].as_str();
        if !is_same_block && !proven.is_some_and(|proven| proven.is_final) {
            return;
        }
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
        record(&request.method, result)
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
        let logs = futures::stream::iter(blocks.into_iter().map(|block| {
            let (this, query) = (self.clone(), Arc::clone(&query));
            async move { this.logs_in_block(&query, block).await }
        }));
        logs.buffered(PARALLEL_BLOCKS).try_concat().await
    }

    async fn logs_in_block(
        &self,
        query: &LogQuery,
        block: RequestedBlock,
    ) -> Result<Vec<Value>, Failure> {
        if let Some(Value::Array(receipts)) = self.blocks.receipts_from_cache(block) {
            return Ok(query.find_in(&receipts));
        }
        // The header says if the block can have such logs, and is much smaller than the block
        let (_, hash) = self.load_block(block, false).await?;
        if !self.verifier().may_have_logs(hash.into(), query) {
            return Ok(Vec::new());
        }
        Ok(query.find_in(&self.load_receipts(block).await?))
    }
}
