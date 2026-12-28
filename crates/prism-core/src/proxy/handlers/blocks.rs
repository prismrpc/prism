use serde_json::Value;
use std::sync::Arc;
use tracing::debug;

use crate::{
    cache::{
        converter::{
            block_header_and_body_to_json, block_with_transactions_to_json, json_block_to_records,
            receipt_record_to_json,
        },
        log_cache::CacheSnapshot,
        types::{BlockBody, BlockHeader},
        validation::are_receipts_of_block,
    },
    proxy::engine::SharedContext,
    types::{Agreement, CacheStatus, JsonRpcRequest, JsonRpcResponse, JSONRPC_VERSION_COW},
    upstream::consensus::CachedData,
    utils::{block_param::BlockTag, BlockParameter},
    verification::ReceiptsMatch,
};

use super::super::{errors::ProxyError, utils::parse_hash};

/// Block that an `eth_getBlockReceipts` request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestedBlock {
    Number(u64),
    Hash([u8; 32]),
}

impl RequestedBlock {
    /// Reads the parameters of an `eth_getBlockReceipts` request: a number, a hash, or an object
    /// with one of them as in EIP-1898.
    ///
    /// Returns `None` for tags, and for everything that Prism does not know, such as
    /// `requireCanonical` or invalid parameters. A provider has to answer those.
    pub(crate) fn from_params(params: Option<&Value>) -> Option<Self> {
        let [block] = params?.as_array()?.as_slice() else {
            return None;
        };
        let number = |value: &str| {
            let number = value.starts_with("0x").then(|| BlockParameter::parse_number(value))?;
            number.map(Self::Number)
        };
        let hash = |value: &str| parse_hash(value).ok().map(Self::Hash);
        match block {
            Value::String(block) => hash(block).or_else(|| number(block)),
            Value::Object(block) if block.len() == 1 => {
                let field = |name| block.get(name).and_then(Value::as_str);
                field("blockHash")
                    .and_then(hash)
                    .or_else(|| field("blockNumber").and_then(number))
            }
            _ => None,
        }
    }
}

/// What was known before the receipts of a block were requested. It limits what may be cached.
#[derive(Clone, Copy)]
pub(crate) struct ReceiptsFetch {
    snapshot: CacheSnapshot,
    safe_block: u64,
}

/// Handler for block-related RPC methods.
///
/// Provides caching and upstream forwarding for `eth_getBlockByNumber`, `eth_getBlockByHash` and
/// `eth_getBlockReceipts`.
pub struct BlocksHandler {
    ctx: Arc<SharedContext>,
}

impl BlocksHandler {
    /// Creates a new `BlocksHandler` instance with shared context.
    #[must_use]
    pub fn new(ctx: Arc<SharedContext>) -> Self {
        Self { ctx }
    }

    /// Handles `eth_getBlockByNumber` requests with cache lookup.
    ///
    /// Special tags (latest, earliest, pending, safe, finalized) bypass cache and go directly to
    /// upstream. Numeric block numbers are checked against the cache first, then forwarded if
    /// not found.
    ///
    /// # Errors
    /// Returns [`ProxyError::InvalidParams`] if parameters are malformed or missing.
    /// Returns [`ProxyError::Upstream`] if upstream request fails.
    pub async fn handle_block_by_number_request(
        &self,
        request: JsonRpcRequest,
    ) -> Result<JsonRpcResponse, ProxyError> {
        let params = request.params.as_ref().ok_or_else(|| {
            ProxyError::InvalidParams("Missing parameters for eth_getBlockByNumber".into())
        })?;

        let block_param = params
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .ok_or_else(|| ProxyError::InvalidParams("Invalid block parameter".into()))?;

        if BlockTag::is_tag(block_param) {
            debug!(block_tag = block_param, "forwarding special block tag to upstream");
            return self.ctx.forward_to_upstream(&request).await;
        }

        let block_number = BlockParameter::parse_number(block_param)
            .ok_or_else(|| ProxyError::InvalidParams("Invalid block number".into()))?;

        let cached = self.ctx.cache_manager.get_block_by_number(block_number);
        if let Some(block_json) = cached.and_then(|block| self.block_from_cache(&block, params)) {
            debug!(block_number = block_number, "block cache hit");
            self.ctx.metrics_collector.record_cache_hit("eth_getBlockByNumber");
            self.ctx.cache_manager.block_cache.record_request(true);

            return Ok(JsonRpcResponse {
                jsonrpc: JSONRPC_VERSION_COW,
                result: Some(block_json),
                error: None,
                id: request.id,
                cache_status: Some(CacheStatus::Full),
                serving_upstream: None,
                agreement: None,
            });
        }

        debug!(block_number = block_number, "block cache miss, fetching from upstream");
        self.ctx.metrics_collector.record_cache_miss("eth_getBlockByNumber");
        self.ctx.cache_manager.block_cache.record_request(false);

        let snapshot = self.ctx.cache_manager.log_cache.snapshot();
        let response = self.ctx.forward_to_upstream(&request).await?;

        if let Some(result) = response.result.as_ref() {
            let is_requested = |header: &BlockHeader| header.number == block_number;
            self.cache_block_from_response(
                result,
                response.agreement,
                is_requested,
                true,
                snapshot,
            )
            .await;
        }

        Ok(response)
    }

    /// Handles `eth_getBlockByHash` requests with cache lookup.
    ///
    /// Validates the hash format and length before querying the cache or upstream.
    ///
    /// # Errors
    /// Returns [`ProxyError::InvalidParams`] if parameters are malformed or missing.
    /// Returns [`ProxyError::Upstream`] if upstream request fails.
    pub async fn handle_block_by_hash_request(
        &self,
        request: JsonRpcRequest,
    ) -> Result<JsonRpcResponse, ProxyError> {
        let params = request.params.as_ref().ok_or_else(|| {
            ProxyError::InvalidParams("Missing parameters for eth_getBlockByHash".into())
        })?;

        let block_hash = params
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .ok_or_else(|| ProxyError::InvalidParams("Invalid block hash parameter".into()))?;

        let block_hash_array = parse_hash(block_hash)?;

        let cached = self.ctx.cache_manager.get_block_by_hash(&block_hash_array);
        if let Some(block_json) = cached.and_then(|block| self.block_from_cache(&block, params)) {
            debug!(block_hash = block_hash, "block cache hit");
            self.ctx.metrics_collector.record_cache_hit("eth_getBlockByHash");
            self.ctx.cache_manager.block_cache.record_request(true);

            return Ok(JsonRpcResponse {
                jsonrpc: JSONRPC_VERSION_COW,
                result: Some(block_json),
                error: None,
                id: request.id,
                cache_status: Some(CacheStatus::Full),
                serving_upstream: None,
                agreement: None,
            });
        }

        debug!(block_hash = block_hash, "block cache miss, fetching from upstream");
        self.ctx.metrics_collector.record_cache_miss("eth_getBlockByHash");
        self.ctx.cache_manager.block_cache.record_request(false);

        let snapshot = self.ctx.cache_manager.log_cache.snapshot();
        let response = self.ctx.forward_to_upstream(&request).await?;

        if let Some(result) = response.result.as_ref() {
            let is_requested = |header: &BlockHeader| header.hash == block_hash_array;
            self.cache_block_from_response(
                result,
                response.agreement,
                is_requested,
                false,
                snapshot,
            )
            .await;
        }

        Ok(response)
    }

    /// Handles `eth_getBlockReceipts` requests with cache lookup.
    ///
    /// The cache answers if it has the block and the receipt of every transaction in it. Tags
    /// such as `latest` go directly to a provider, as for `eth_getBlockByNumber`.
    ///
    /// # Errors
    /// Returns [`ProxyError::Upstream`] if upstream request fails.
    pub async fn handle_block_receipts_request(
        &self,
        request: JsonRpcRequest,
    ) -> Result<JsonRpcResponse, ProxyError> {
        let Some(block) = RequestedBlock::from_params(request.params.as_ref()) else {
            debug!("forwarding request for block receipts to upstream");
            return self.ctx.forward_to_upstream(&request).await;
        };

        let cached = self.receipts_from_cache(block);
        self.ctx.cache_manager.transaction_cache.record_receipt_lookup(cached.is_some());
        if let Some(receipts) = cached {
            debug!(?block, "block receipts cache hit");
            self.ctx.metrics_collector.record_cache_hit("eth_getBlockReceipts");

            return Ok(JsonRpcResponse {
                jsonrpc: JSONRPC_VERSION_COW,
                result: Some(receipts),
                error: None,
                id: request.id,
                cache_status: Some(CacheStatus::Full),
                serving_upstream: None,
                agreement: None,
            });
        }

        debug!(?block, "block receipts cache miss, fetching from upstream");
        self.ctx.metrics_collector.record_cache_miss("eth_getBlockReceipts");

        let (response, started) = self.fetch_receipts(&request).await?;
        self.cache_receipts(&response, block, started).await;
        Ok(response)
    }

    /// Requests the receipts of a block, without using or changing the cache.
    pub(crate) async fn fetch_receipts(
        &self,
        request: &JsonRpcRequest,
    ) -> Result<(JsonRpcResponse, ReceiptsFetch), ProxyError> {
        let started = self.start_receipts_fetch();
        Ok((self.ctx.forward_to_upstream(request).await?, started))
    }

    /// Returns the state of the cache before receipts are requested.
    pub(crate) fn start_receipts_fetch(&self) -> ReceiptsFetch {
        let cache_manager = &self.ctx.cache_manager;
        ReceiptsFetch {
            snapshot: cache_manager.log_cache.snapshot(),
            safe_block: cache_manager.log_cache.safe_block(cache_manager.get_current_tip()),
        }
    }

    /// Caches the answer to [`Self::fetch_receipts`], as far as consensus allows it.
    pub(crate) async fn cache_receipts(
        &self,
        response: &JsonRpcResponse,
        block: RequestedBlock,
        ReceiptsFetch { snapshot, safe_block }: ReceiptsFetch,
    ) {
        let Some(receipts) = response.result.as_ref().and_then(Value::as_array) else {
            return;
        };
        if self.ctx.may_cache(response.agreement, CachedData::Receipts).await {
            let with_logs = self.ctx.may_cache(response.agreement, CachedData::Logs).await;
            let safe_block = with_logs.then_some(safe_block);
            self.cache_receipts_from_response(receipts, block, snapshot, safe_block).await;
        }
    }

    /// Builds the list of all receipts of a block, or returns `None` if one of them is missing.
    pub(crate) fn receipts_from_cache(&self, block: RequestedBlock) -> Option<Value> {
        let cache_manager = &self.ctx.cache_manager;
        // Not with the functions for whole blocks, which count for the hit rate of block requests
        let hash = match block {
            RequestedBlock::Number(number) => cache_manager.get_header_by_number(number)?.hash,
            RequestedBlock::Hash(hash) => hash,
        };
        let body = cache_manager.get_body_by_hash(&hash)?;
        let receipts = cache_manager.transaction_cache.get_receipts_of(&body)?;
        Some(receipts.iter().map(|receipt| receipt_record_to_json(receipt)).collect())
    }

    /// Caches the receipts of a block that a provider returned.
    ///
    /// Only the block itself tells if they are complete, so it has to be cached. It also has to be
    /// part of the chain: a transaction can be in an abandoned block as well, whose receipt must
    /// not replace the current one.
    ///
    /// A reorg can go unnoticed without a `WebSocket` connection. Only an answer to a request by
    /// number shows that the block is still part of the chain. What is cached of another block at
    /// its height is outdated then, and its logs are cached as well, unless the block is newer than
    /// `safe_block` and can still be replaced. Without a `safe_block`, no logs are cached.
    async fn cache_receipts_from_response(
        &self,
        receipts: &[Value],
        block: RequestedBlock,
        snapshot: CacheSnapshot,
        safe_block: Option<u64>,
    ) {
        let cache_manager = &self.ctx.cache_manager;
        let number = match block {
            RequestedBlock::Number(number) => Some(number),
            RequestedBlock::Hash(hash) => {
                cache_manager.get_header_by_hash(&hash).map(|header| header.number)
            }
        };
        // The blocks that are found by their number are part of the chain
        let header =
            number
                .and_then(|number| cache_manager.get_header_by_number(number))
                .filter(|header| match block {
                    RequestedBlock::Number(_) => true,
                    RequestedBlock::Hash(hash) => header.hash == hash,
                });
        let Some((header, body)) = header.and_then(|header| {
            let body = cache_manager.get_body_by_hash(&header.hash)?;
            Some((header, body))
        }) else {
            debug!(?block, "block is not cached, not caching its receipts");
            return;
        };

        if !are_receipts_of_block(receipts, header.number, &body) {
            tracing::warn!(
                block_number = header.number,
                receipt_count = receipts.len(),
                transaction_count = body.transactions.len(),
                "provider returned other receipts than those of the cached block, not caching them"
            );
            return;
        }
        let verifier = self.ctx.upstream_manager.verifier();
        if verifier.caches_only_checked_receipts() &&
            verifier.compare_receipts(header.hash.into(), receipts) != ReceiptsMatch::Yes
        {
            debug!(?block, "the receipts were not checked, not caching them");
            return;
        }
        let is_confirmed = matches!(block, RequestedBlock::Number(_));
        let snapshot = if is_confirmed {
            cache_manager
                .drop_other_blocks_since(snapshot, header.number, &header.hash)
                .await
        } else {
            (!cache_manager.has_other_block(header.number, &header.hash)).then_some(snapshot)
        };
        let Some(snapshot) = snapshot else {
            debug!(?block, "block can have been replaced, not caching its receipts");
            return;
        };
        let with_logs = is_confirmed && safe_block.is_some_and(|safe| header.number <= safe);
        let store = cache_manager.insert_block_receipts(
            header.number,
            &header.hash,
            receipts,
            snapshot,
            with_logs,
        );
        cache_manager
            .store_if_current(snapshot, header.number, &header.hash, store)
            .await;
    }

    /// Builds the answer from a cached block.
    ///
    /// The second parameter decides between hashes and full transactions. Returns `None` if the
    /// cache does not have what was asked for, or if the parameter is not one Prism knows.
    fn block_from_cache(
        &self,
        (header, body): &(Arc<BlockHeader>, Arc<BlockBody>),
        params: &Value,
    ) -> Option<Value> {
        match params.get(1) {
            None | Some(Value::Null | Value::Bool(false)) => {
                Some(block_header_and_body_to_json(header, body))
            }
            Some(Value::Bool(true)) => self
                .ctx
                .cache_manager
                .transaction_cache
                .get_transactions_of(body)
                .map(|transactions| block_with_transactions_to_json(header, &transactions)),
            Some(_) => None,
        }
    }

    /// Caches a block that a provider returned, along with its transactions if it has them, as far
    /// as consensus allows it.
    ///
    /// `is_requested` guards against a provider that answers with another block.
    async fn cache_block_from_response(
        &self,
        block_json: &Value,
        agreement: Option<Agreement>,
        is_requested: impl Fn(&BlockHeader) -> bool,
        canonical: bool,
        snapshot: CacheSnapshot,
    ) {
        if block_json.is_null() || !self.ctx.may_cache(agreement, CachedData::Blocks).await {
            return;
        }
        let Some((header, body, mut transactions)) = json_block_to_records(block_json) else {
            tracing::warn!("failed to convert block, not caching it");
            return;
        };
        if !is_requested(&header) {
            tracing::warn!(
                block_number = header.number,
                "provider returned another block than requested, not caching it"
            );
            return;
        }
        if !self.ctx.may_cache(agreement, CachedData::Transactions).await {
            transactions.clear();
        }
        let cache_manager = &self.ctx.cache_manager;
        let (block_number, block_hash) = (header.number, header.hash);
        let store = cache_manager.insert_block(header, body, transactions, canonical);
        cache_manager.store_if_current(snapshot, block_number, &block_hash, store).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Test parsing block parameter with hex format
    #[test]
    fn test_parse_block_parameter_hex() {
        // "0x123" → 291
        let hex_block = "0x123";
        let result = BlockParameter::parse_number(hex_block);
        assert_eq!(result, Some(0x123), "Should parse hex block number correctly");
    }

    #[test]
    fn test_parse_block_parameter_decimal() {
        // "123" → 123 (decimal parsing is supported)
        let decimal_block = "123";
        let result = BlockParameter::parse_number(decimal_block);
        assert_eq!(result, Some(123), "Should parse decimal block numbers");
    }

    #[test]
    fn test_parse_block_parameter_tags() {
        // Special tags like "latest", "earliest", "safe", "finalized", "pending"
        // These should NOT be parsed as numbers
        let tags = ["latest", "earliest", "safe", "finalized", "pending"];
        for tag in &tags {
            let result = BlockParameter::parse_number(tag);
            assert!(result.is_none(), "Tag '{tag}' should not be parsed as number");
        }
    }

    #[test]
    fn test_parse_block_parameter_zero() {
        let zero_block = "0x0";
        let result = BlockParameter::parse_number(zero_block);
        assert_eq!(result, Some(0), "Should parse 0x0 as block 0");
    }

    #[test]
    fn test_parse_block_parameter_large_number() {
        let large_block = "0xffffff"; // 16777215
        let result = BlockParameter::parse_number(large_block);
        assert_eq!(result, Some(0x00ff_ffff), "Should parse large hex numbers");
    }

    /// Test block hash validation
    #[test]
    fn test_block_hash_validation_length() {
        // Valid hash is 66 chars (0x + 64 hex chars)
        let valid_hash = "0x1234567890123456789012345678901234567890123456789012345678901234";
        assert_eq!(valid_hash.len(), 66, "Valid block hash should be 66 chars");

        // After stripping 0x, should be 64 chars (32 bytes)
        let hex_part = &valid_hash[2..];
        assert_eq!(hex_part.len(), 64, "Hex part should be 64 chars");
    }

    #[test]
    fn test_block_hash_hex_decode() {
        let valid_hash = "0x1234567890123456789012345678901234567890123456789012345678901234";
        let hex_part = &valid_hash[2..];
        let result = hex::decode(hex_part);
        assert!(result.is_ok(), "Valid hex should decode successfully");
        assert_eq!(result.unwrap().len(), 32, "Decoded hash should be 32 bytes");
    }

    #[test]
    fn test_block_hash_invalid_hex() {
        let invalid_hash = "0xGGGG567890123456789012345678901234567890123456789012345678901234";
        let hex_part = &invalid_hash[2..];
        let result = hex::decode(hex_part);
        assert!(result.is_err(), "Invalid hex characters should fail to decode");
    }

    #[test]
    fn test_block_hash_wrong_length() {
        let short_hash = "0x1234"; // Too short
        let hex_part = &short_hash[2..];
        let result = hex::decode(hex_part);
        assert!(result.is_ok(), "Decoding succeeds but length is wrong");
        assert_ne!(result.unwrap().len(), 32, "Length should not be 32 bytes");
    }

    /// Test special tag constants
    #[test]
    fn test_special_tags_constant() {
        assert_eq!(BlockTag::ALL.len(), 5, "Should have 5 special tags");
        assert!(BlockTag::ALL.contains(&"latest"));
        assert!(BlockTag::ALL.contains(&"finalized"));
        assert!(!BlockTag::ALL.contains(&"invalid"));
        assert!(BlockTag::is_tag("latest"));
        assert!(BlockTag::is_tag("finalized"));
        assert!(!BlockTag::is_tag("invalid"));
    }

    /// Test block response assembly (conceptual test)
    #[test]
    fn test_block_response_structure() {
        // A valid block response should have these fields
        let block = json!({
            "number": "0x123",
            "hash": "0x1234567890123456789012345678901234567890123456789012345678901234",
            "parentHash": "0x0000000000000000000000000000000000000000000000000000000000000000",
            "timestamp": "0x5f5e100",
            "transactions": []
        });

        assert!(block.get("number").is_some());
        assert!(block.get("hash").is_some());
        assert!(block.get("parentHash").is_some());
    }

    /// Test response construction for block requests
    #[test]
    fn test_block_response_construction() {
        let response = JsonRpcResponse::success(
            json!({
                "number": "0x1",
                "hash": "0x1234567890123456789012345678901234567890123456789012345678901234"
            }),
            Arc::new(json!(1)),
        );

        assert_eq!(response.jsonrpc.as_ref(), "2.0");
        assert!(response.result.is_some());
        assert!(response.error.is_none());
    }

    /// Test parameter extraction
    #[test]
    fn test_extract_block_parameter_from_params() {
        let params = json!(["0x123", true]);
        let block_param = params.as_array().and_then(|arr| arr.first()).and_then(|v| v.as_str());
        assert_eq!(block_param, Some("0x123"));
    }

    #[test]
    fn test_extract_missing_parameter() {
        let params = json!([]);
        let block_param = params.as_array().and_then(|arr| arr.first()).and_then(|v| v.as_str());
        assert!(block_param.is_none(), "Should handle missing parameters");
    }
}
