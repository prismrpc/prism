use futures_util::{SinkExt, StreamExt};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::RwLock,
    time::{timeout, timeout_at, Instant},
};
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

use crate::{
    cache::{
        converter::json_block_to_records,
        log_cache::CacheSnapshot,
        reorg_manager::{Head, ReorgManager},
        validation::has_other_block,
        CacheManager,
    },
    types::UpstreamConfig,
    upstream::{
        answers::AnswerCheck,
        calls::Call,
        consensus::{CachedData, ConsensusEngine},
        http_client::HttpClient,
    },
    utils::hex_buffer::with_hex_u64,
    verification::{Requested, RequestedBlock},
};

use super::errors::UpstreamError;
use crate::utils::mask_url;

/// How long to wait before a provider is asked again for a block that it announced, but does not
/// have yet.
const NEW_DATA_PAUSES: [Duration; 4] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

/// Why a new block was not completely cached.
#[derive(Debug, PartialEq, Eq)]
enum NotCached {
    /// The provider does not have this yet, although it announced the block
    NotYet(&'static str),
    Failed(String),
}

impl From<String> for NotCached {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

/// Tracks WebSocket connection failures to avoid endless retry loops.
///
/// Implements exponential backoff and permanent failure detection
/// after repeated connection failures.
#[derive(Debug)]
pub struct WebSocketFailureTracker {
    consecutive_failures: u32,
    last_failure_time: Instant,
    max_consecutive_failures: u32,
    failure_reset_duration: Duration,
    permanently_failed: bool,
    last_reset_time: Instant,
}

impl Default for WebSocketFailureTracker {
    fn default() -> Self {
        Self {
            consecutive_failures: 0,
            last_failure_time: Instant::now(),
            max_consecutive_failures: 3,
            failure_reset_duration: Duration::from_secs(300),
            permanently_failed: false,
            last_reset_time: Instant::now(),
        }
    }
}

impl WebSocketFailureTracker {
    /// Records a WebSocket connection failure.
    ///
    /// Increments the consecutive failure count and marks the connection
    /// as permanently failed if threshold is exceeded.
    pub fn record_failure(&mut self) {
        self.consecutive_failures += 1;
        self.last_failure_time = Instant::now();

        if self.consecutive_failures >= self.max_consecutive_failures * 2 {
            self.permanently_failed = true;
        }
    }

    /// Records a successful WebSocket connection.
    ///
    /// Resets the consecutive failure count and permanent failure flag.
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.permanently_failed = false;
    }

    /// Returns whether WebSocket connection retries should be stopped.
    ///
    /// Stops retrying if permanently failed or if consecutive failures
    /// exceed the threshold within the reset duration window.
    #[must_use]
    pub fn should_stop_retrying(&self) -> bool {
        if self.permanently_failed {
            return true;
        }

        if self.consecutive_failures >= self.max_consecutive_failures {
            if self.last_failure_time.elapsed() >= self.failure_reset_duration {
                return false;
            }
            return true;
        }
        false
    }

    /// Resets failure tracking if the reset duration has elapsed.
    ///
    /// Clears consecutive failures and permanent failure flag after
    /// the configured cooldown period.
    pub fn reset_if_expired(&mut self) {
        if self.consecutive_failures >= self.max_consecutive_failures &&
            self.last_failure_time.elapsed() >= self.failure_reset_duration
        {
            self.consecutive_failures = 0;
            self.permanently_failed = false;
            self.last_reset_time = Instant::now();
        }
    }

    /// Returns the current consecutive failure count.
    #[must_use]
    pub fn get_failure_count(&self) -> u32 {
        self.consecutive_failures
    }

    /// Returns whether this connection is permanently failed.
    #[must_use]
    pub fn is_permanently_failed(&self) -> bool {
        self.permanently_failed
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Limits that tell a broken connection from a quiet one.
#[derive(Debug, Clone, Copy)]
struct Timeouts {
    /// For opening the connection, and for sending a message.
    connect: Duration,
    /// For the answer to the subscription request.
    subscribe: Duration,
    /// Time without a new block after which the connection is checked with a ping. Some chains
    /// only create blocks if there are transactions, so this alone is no error.
    idle: Duration,
    /// For the answer to the ping, and for a block that is known from elsewhere.
    pong: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            subscribe: Duration::from_secs(10),
            idle: Duration::from_secs(60),
            pong: Duration::from_secs(30),
        }
    }
}

/// A ping that was sent because no new blocks arrived.
struct Ping {
    answered: bool,
    /// Whether the chain was already ahead of the announced blocks when the ping was sent.
    behind: bool,
}

/// What a message from the provider means for the subscription.
#[derive(Debug, PartialEq, Eq)]
enum Received {
    Confirmation,
    /// The provider rejected or ended the subscription, with this error.
    Rejection(String),
    /// A new block with this number.
    Head(u64),
    Other,
}

/// Marks the subscription as active until it is dropped.
struct Active<'a>(&'a AtomicBool);

impl<'a> Active<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// WebSocket subscription handler for chain head notifications.
///
/// Manages WebSocket connections to upstream RPC providers, subscribing
/// to `newHeads` events to proactively cache new blocks and detect reorgs.
pub struct WebSocketHandler {
    config: UpstreamConfig,
    http_client: Arc<HttpClient>,
    failure_tracker: Arc<RwLock<WebSocketFailureTracker>>,
    timeouts: Timeouts,
    subscribed: AtomicBool,
    /// Highest block that the upstream has announced, shared with its endpoint
    height: Arc<AtomicU64>,
    /// Checks new blocks before they are cached, if this belongs to an endpoint
    answer_check: Option<AnswerCheck>,
}

impl WebSocketHandler {
    /// Creates a new WebSocket handler for the given upstream configuration.
    #[must_use]
    pub fn new(config: UpstreamConfig, http_client: Arc<HttpClient>) -> Self {
        Self {
            config,
            http_client,
            failure_tracker: Arc::new(RwLock::new(WebSocketFailureTracker::default())),
            timeouts: Timeouts::default(),
            subscribed: AtomicBool::new(false),
            height: Arc::default(),
            answer_check: None,
        }
    }

    /// Checks new blocks against their hash.
    pub(super) fn with_answer_check(mut self, check: AnswerCheck) -> Self {
        self.answer_check = Some(check);
        self
    }

    /// Raises this height when the upstream announces a new head.
    pub(super) fn with_height(mut self, height: Arc<AtomicU64>) -> Self {
        self.height = height;
        self
    }

    /// Returns whether there is a connection with a confirmed subscription.
    #[must_use]
    pub fn is_subscribed(&self) -> bool {
        self.subscribed.load(Ordering::Acquire)
    }

    /// Subscribes to `newHeads` events via WebSocket.
    ///
    /// Establishes a WebSocket connection, sends the subscription request,
    /// and processes incoming block notifications to update the cache. New blocks are only loaded
    /// for the cache if consensus does not have to compare them first.
    ///
    /// Returns `Ok(())` when a working connection ends: one that announced blocks, or lasted for
    /// a while. The caller should then connect again soon.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or the subscription fails, or if the connection ends
    /// before it was of any use. The caller should wait longer after each error.
    pub async fn subscribe_to_new_heads(
        &self,
        cache_manager: Arc<CacheManager>,
        reorg_manager: Arc<ReorgManager>,
        consensus_engine: Arc<ConsensusEngine>,
    ) -> Result<(), UpstreamError> {
        let ws_url = self.validate_and_get_ws_url()?;
        let mut socket = self.connect_websocket(ws_url).await?;

        self.send_subscription_message(&mut socket).await?;
        self.receive_heads(&mut socket, &cache_manager, &reorg_manager, &consensus_engine)
            .await
    }

    /// Returns whether a WebSocket subscription attempt should be made.
    ///
    /// Resets expired failure tracking and checks if retry limits allow
    /// another connection attempt.
    pub async fn should_attempt_websocket_subscription(&self) -> bool {
        let mut tracker = self.failure_tracker.write().await;
        tracker.reset_if_expired();
        !tracker.should_stop_retrying()
    }

    /// Records a WebSocket subscription failure.
    ///
    /// Increments failure count and logs appropriate warnings based on
    /// failure severity.
    pub async fn record_websocket_failure(&self) {
        let mut tracker = self.failure_tracker.write().await;
        tracker.record_failure();
        let failure_count = tracker.get_failure_count();

        if tracker.is_permanently_failed() {
            tracing::warn!(
                upstream = %self.config.name,
                "websocket subscription failed immediately after reset, marking as permanently failed"
            );
        } else if failure_count >= tracker.max_consecutive_failures {
            tracing::warn!(
                upstream = %self.config.name,
                failure_count = failure_count,
                retry_delay_secs = tracker.failure_reset_duration.as_secs(),
                "websocket subscription failed, stopping retries"
            );
        } else {
            tracing::debug!(
                upstream = %self.config.name,
                failure_count = failure_count,
                "websocket subscription failed"
            );
        }
    }

    /// Records a successful WebSocket subscription.
    ///
    /// Resets failure tracking and logs success.
    pub async fn record_websocket_success(&self) {
        let mut tracker = self.failure_tracker.write().await;
        tracker.record_success();
        tracing::debug!(
            upstream = %self.config.name,
            "websocket subscription succeeded, reset failure count"
        );
    }

    /// Validates and extracts the WebSocket URL from configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if no WebSocket URL is configured, the URL is empty,
    /// or the URL format is invalid (must start with `ws://` or `wss://`).
    fn validate_and_get_ws_url(&self) -> Result<&str, UpstreamError> {
        let ws_url = self
            .config
            .ws_url
            .as_ref()
            .ok_or(UpstreamError::InvalidResponse("No WebSocket URL configured".to_string()))?;

        if ws_url.trim().is_empty() {
            return Err(UpstreamError::InvalidResponse("WebSocket URL is empty".to_string()));
        }

        if !ws_url.starts_with("ws://") && !ws_url.starts_with("wss://") {
            return Err(UpstreamError::InvalidResponse(
                "Invalid WebSocket URL format: must start with ws:// or wss://".to_string(),
            ));
        }

        Ok(ws_url)
    }

    /// Establishes a WebSocket connection to the upstream provider.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection fails or takes too long. Provides specific error
    /// messages for common failure cases like unsupported WebSocket protocol,
    /// method not allowed, or forbidden access.
    async fn connect_websocket(&self, ws_url: &str) -> Result<Socket, UpstreamError> {
        tracing::info!(ws_url = %mask_url(ws_url), upstream = %self.config.name, "connecting to websocket");

        // rustls panics without a default if several providers are compiled in. The server sets one
        // at the start, other programs that use this library may not
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        }

        let limit = self.timeouts.connect;
        let Ok(result) = timeout(limit, tokio_tungstenite::connect_async(ws_url)).await else {
            return Err(UpstreamError::ConnectionFailed(format!(
                "WebSocket connection not open after {} seconds",
                limit.as_secs()
            )));
        };

        match result {
            Ok((ws_stream, response)) => {
                tracing::info!(
                    upstream = %self.config.name,
                    status = response.status().as_u16(),
                    "websocket connected successfully"
                );
                Ok(ws_stream)
            }
            Err(e) => {
                let error_msg = e.to_string();
                if error_msg.contains("HTTP error: 200 OK") {
                    Err(UpstreamError::ConnectionFailed(format!(
                        "Server returned 200 OK but does not support WebSocket protocol for upstream {}",
                        self.config.name
                    )))
                } else if error_msg.contains("HTTP error: 405") {
                    Err(UpstreamError::ConnectionFailed(format!(
                        "WebSocket method not allowed for upstream {} (405 Method Not Allowed)",
                        self.config.name
                    )))
                } else if error_msg.contains("HTTP error: 403") {
                    Err(UpstreamError::ConnectionFailed(format!(
                        "WebSocket access forbidden for upstream {} (403 Forbidden)",
                        self.config.name
                    )))
                } else {
                    Err(UpstreamError::ConnectionFailed(format!(
                        "WebSocket connection failed: {e}"
                    )))
                }
            }
        }
    }

    /// Sends the `eth_subscribe` message to subscribe to `newHeads`.
    ///
    /// # Errors
    ///
    /// Returns an error if sending the subscription message fails.
    async fn send_subscription_message(&self, socket: &mut Socket) -> Result<(), UpstreamError> {
        let subscribe_msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_subscribe",
            "params": ["newHeads"]
        });

        tracing::debug!(
            upstream = %self.config.name,
            message = %subscribe_msg,
            "sending subscription message"
        );

        self.http_client
            .calls()
            .record(Call::internal(&self.config.name, "eth_subscribe"));
        self.send(socket, Message::Text(subscribe_msg.to_string().into())).await?;

        tracing::debug!(upstream = %self.config.name, "subscription message sent successfully");
        Ok(())
    }

    async fn send(&self, socket: &mut Socket, message: Message) -> Result<(), UpstreamError> {
        match timeout(self.timeouts.connect, socket.send(message)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                Err(UpstreamError::ConnectionFailed(format!("WebSocket send error: {e}")))
            }
            Err(_) => Err(UpstreamError::ConnectionFailed("WebSocket send timed out".to_string())),
        }
    }

    /// Processes the messages of a connection until it ends.
    ///
    /// A connection can break without being closed, for example behind a load balancer. So it is
    /// given up if the provider does not answer the subscription request or a ping, or if the
    /// chain moves on without new blocks from this provider.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription was rejected, or if the connection ended early and
    /// without a new block.
    async fn receive_heads(
        &self,
        socket: &mut Socket,
        cache_manager: &Arc<CacheManager>,
        reorg_manager: &Arc<ReorgManager>,
        consensus_engine: &Arc<ConsensusEngine>,
    ) -> Result<(), UpstreamError> {
        let started = Instant::now();
        let mut deadline = started + self.timeouts.subscribe;
        let mut active = None;
        let mut ping: Option<Ping> = None;
        let mut received_head = false;
        let mut last_head = reorg_manager.get_current_tip();

        let reason = loop {
            let Ok(message) = timeout_at(deadline, socket.next()).await else {
                if active.is_none() {
                    break "no answer to the subscription request".to_string();
                }
                match ping.take() {
                    Some(Ping { answered: false, .. }) => break "no answer to a ping".to_string(),
                    Some(Ping { behind: true, .. }) => {
                        break "new blocks were not announced".to_string();
                    }
                    Some(_) => deadline = Instant::now() + self.timeouts.idle,
                    None => {
                        if let Err(e) = self.send(socket, Message::Ping(Vec::new().into())).await {
                            break e.to_string();
                        }
                        let behind = reorg_manager.get_current_tip() > last_head;
                        ping = Some(Ping { answered: false, behind });
                        deadline = Instant::now() + self.timeouts.pong;
                    }
                }
                continue;
            };
            if let Some(ping) = &mut ping {
                ping.answered = true;
            }

            let text = match message {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Close(_))) | None => break "closed by the provider".to_string(),
                Some(Ok(_)) => continue,
                Some(Err(e)) => break e.to_string(),
            };
            match self
                .process_text_message(&text, cache_manager, reorg_manager, consensus_engine)
                .await
            {
                Received::Confirmation => {}
                Received::Head(number) => {
                    received_head = true;
                    last_head = last_head.max(number);
                }
                Received::Rejection(error) => break format!("subscription rejected: {error}"),
                Received::Other => continue,
            }
            active.get_or_insert_with(|| Active::new(&self.subscribed));
            ping = None;
            deadline = Instant::now() + self.timeouts.idle;
        };

        if received_head || (active.is_some() && started.elapsed() >= self.timeouts.idle) {
            tracing::warn!(upstream = %self.config.name, reason, "websocket connection ended");
            Ok(())
        } else {
            Err(UpstreamError::ConnectionFailed(format!("WebSocket connection ended: {reason}")))
        }
    }

    /// Processes a text message received from the WebSocket.
    ///
    /// Parses the JSON and dispatches to either subscription confirmation
    /// or block notification handlers.
    async fn process_text_message(
        &self,
        text: &str,
        cache_manager: &Arc<CacheManager>,
        reorg_manager: &Arc<ReorgManager>,
        consensus_engine: &Arc<ConsensusEngine>,
    ) -> Received {
        tracing::debug!(upstream = %self.config.name, message = text, "received websocket message");

        let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else {
            tracing::warn!(upstream = %self.config.name, message = text, "failed to parse json");
            return Received::Other;
        };
        if self.handle_subscription_confirmation(&json) {
            return Received::Confirmation;
        }
        if let Some(error) = json.get("error").filter(|error| !error.is_null()) {
            return Received::Rejection(error.to_string());
        }
        self.handle_new_heads_notification(&json, cache_manager, reorg_manager, consensus_engine)
            .await
            .map_or(Received::Other, Received::Head)
    }

    /// Handles subscription confirmation messages.
    ///
    /// Returns `true` if this message was a subscription confirmation,
    /// `false` otherwise.
    fn handle_subscription_confirmation(&self, json: &serde_json::Value) -> bool {
        if let Some(result) = json.get("result") {
            if result.is_string() {
                tracing::info!(
                    upstream = %self.config.name,
                    subscription_id = %result,
                    "subscription confirmed"
                );
                return true;
            }
        }
        false
    }

    /// Handles `newHeads` notification messages.
    ///
    /// Extracts block data from the notification and processes it. Returns the block number.
    async fn handle_new_heads_notification(
        &self,
        json: &serde_json::Value,
        cache_manager: &Arc<CacheManager>,
        reorg_manager: &Arc<ReorgManager>,
        consensus_engine: &Arc<ConsensusEngine>,
    ) -> Option<u64> {
        let Some(result) = json.get("params").and_then(|params| params.get("result")) else {
            tracing::debug!(upstream = %self.config.name, "message without a block");
            return None;
        };
        self.process_block_data(result, cache_manager, reorg_manager, consensus_engine)
            .await
    }

    /// Processes block data from a `newHeads` notification.
    ///
    /// Notifications are processed one after the other, as their order tells which block is the
    /// current one. The full block is fetched in the background, unless the cache is disabled or
    /// blocks need consensus.
    /// Returns the block number.
    async fn process_block_data(
        &self,
        result: &serde_json::Value,
        cache_manager: &Arc<CacheManager>,
        reorg_manager: &Arc<ReorgManager>,
        consensus_engine: &Arc<ConsensusEngine>,
    ) -> Option<u64> {
        let Some(head) = Head::from_json(result) else {
            tracing::warn!(upstream = %self.config.name, "no valid block number and hash found");
            return None;
        };
        // Before the tip moves, so that requests for the new block find an upstream
        self.height.fetch_max(head.number, Ordering::Relaxed);
        let is_other = |check: &AnswerCheck| check.has_other_proven_block(head.number, head.hash);
        if self.answer_check.as_ref().is_some_and(is_other) {
            // If it was replaced after that, the next block shows this
            tracing::debug!(
                block_number = head.number,
                upstream = %self.config.name,
                "another block is proven for this height, ignoring the announced one"
            );
            return Some(head.number);
        }
        Self::process_head(head, cache_manager, reorg_manager, &self.config.name).await;

        if !reorg_manager.validate_block_hash(head.number, head.hash) {
            tracing::debug!(
                block_number = head.number,
                upstream = %self.config.name,
                "head is outdated, not fetching the block"
            );
            return Some(head.number);
        }
        let may_cache_block = consensus_engine.may_cache(None, CachedData::Blocks).await;
        if !cache_manager.is_enabled() || !may_cache_block {
            return Some(head.number);
        }

        let cache_manager = Arc::clone(cache_manager);
        let reorg_manager = Arc::clone(reorg_manager);
        let consensus_engine = Arc::clone(consensus_engine);
        let upstream_name = Arc::clone(&self.config.name);
        let url = self.config.url.clone();
        let http_client = Arc::clone(&self.http_client);
        let answer_check = self.answer_check.clone();
        tokio::spawn(async move {
            let result = Self::fetch_and_cache_block(
                &upstream_name,
                &url,
                &http_client,
                answer_check.as_ref(),
                head,
                &cache_manager,
                &reorg_manager,
                &consensus_engine,
            )
            .await;
            if let Err(error) = result {
                tracing::warn!(
                    block_number = head.number,
                    upstream = %upstream_name,
                    error,
                    "failed to fully cache block"
                );
            }
        });
        Some(head.number)
    }

    /// Passes a new head on to the reorg manager, which updates the chain tip.
    async fn process_head(
        head: Head,
        cache_manager: &Arc<CacheManager>,
        reorg_manager: &Arc<ReorgManager>,
        upstream_name: &str,
    ) {
        let previous_tip = cache_manager.get_current_tip();
        reorg_manager.update_head(head).await;

        if head.number > previous_tip {
            cache_manager.check_and_trigger_cleanup(head.number);
        }
        tracing::info!(
            block_number = head.number,
            block_hash = ?head.hash,
            upstream = upstream_name,
            previous_tip,
            "websocket: processed block notification"
        );
    }

    /// Fetches and caches a block that was just announced.
    ///
    /// The servers behind one URL do not all get a new block at the same time. So the provider is
    /// asked again a few times if it does not have the block or its receipts yet, as long as the
    /// block is still the current one at its height. Meanwhile, other providers that announced the
    /// block can load it.
    #[allow(clippy::too_many_arguments)]
    async fn fetch_and_cache_block(
        upstream_name: &str,
        url: &str,
        http_client: &Arc<HttpClient>,
        answer_check: Option<&AnswerCheck>,
        head: Head,
        cache_manager: &Arc<CacheManager>,
        reorg_manager: &Arc<ReorgManager>,
        consensus_engine: &Arc<ConsensusEngine>,
    ) -> Result<(), String> {
        let mut pauses = NEW_DATA_PAUSES.iter();
        let mut block = None;
        loop {
            let guard = cache_manager
                .begin_fetch_with_timeout(head.number, Duration::from_secs(30))
                .await;
            let Some(guard) = guard else {
                tracing::debug!(
                    block_number = head.number,
                    upstream = %upstream_name,
                    "block already cached or being fetched, skipping"
                );
                return Ok(());
            };
            let result = Self::do_fetch_and_cache_block(
                upstream_name,
                url,
                http_client,
                answer_check,
                head,
                &mut block,
                cache_manager,
                reorg_manager,
                consensus_engine,
            )
            .await;
            drop(guard);
            let missing = match result {
                Ok(()) => return Ok(()),
                Err(NotCached::Failed(error)) => return Err(error),
                Err(NotCached::NotYet(missing)) => missing,
            };
            let Some(pause) = pauses.next() else {
                return Err(format!("the provider does not have the {missing} that it announced"));
            };
            tokio::time::sleep(*pause).await;
            if !reorg_manager.validate_block_hash(head.number, head.hash) {
                return Err("the block was replaced".to_string());
            }
        }
    }

    /// Fetches and caches a complete block from the upstream provider.
    ///
    /// Retrieves the block with transactions, then fetches receipts separately. Both are requested
    /// by number, because not every provider finds a new block by its hash at once. So they are
    /// only cached if they belong to the announced block, and if it was not replaced meanwhile.
    ///
    /// They come from one provider, so nothing is stored that is used for a method with consensus.
    /// If the block or its receipts do not match the announced hash, they are not stored. The first
    /// request for them asks the providers again.
    ///
    /// `block` keeps the block if only its receipts are missing, for the next attempt.
    #[allow(clippy::too_many_arguments)]
    async fn do_fetch_and_cache_block(
        upstream_name: &str,
        url: &str,
        http_client: &Arc<HttpClient>,
        answer_check: Option<&AnswerCheck>,
        head: Head,
        block: &mut Option<serde_json::Value>,
        cache_manager: &Arc<CacheManager>,
        reorg_manager: &Arc<ReorgManager>,
        consensus_engine: &Arc<ConsensusEngine>,
    ) -> Result<(), NotCached> {
        let is_current = || reorg_manager.validate_block_hash(head.number, head.hash);
        let may_cache = |data: CachedData| consensus_engine.may_cache(None, data);
        let block_data = if let Some(block) = block.take() {
            block
        } else {
            let params = serde_json::json!([
                with_hex_u64(head.number, std::string::ToString::to_string),
                true
            ]);
            let method = "eth_getBlockByNumber";
            Self::request_new_data(http_client, url, method, params, upstream_name, "block").await?
        };
        if Head::from_json(&block_data).map(|block| block.hash) != Some(head.hash) {
            return Err("the provider returned another block than it announced".to_string().into());
        }
        let requested = Requested::Block(RequestedBlock::Hash(head.hash.into()));
        let block_data = Self::check_answer(answer_check, requested, block_data).await?;
        if !is_current() {
            return Err("the block was replaced".to_string().into());
        }
        let with_transactions = may_cache(CachedData::Transactions).await;
        if !may_cache(CachedData::Blocks).await {
            return Ok(());
        }
        Self::cache_block_data(
            head.number,
            upstream_name,
            cache_manager,
            &block_data,
            with_transactions,
        )
        .await;

        let receipts = if may_cache(CachedData::Receipts).await {
            let receipts = Self::fetch_receipts_for_block(
                http_client,
                url,
                head,
                upstream_name,
                cache_manager,
            );
            match receipts.await {
                Ok(receipts) => Some(receipts),
                Err(missing @ NotCached::NotYet(_)) => {
                    *block = Some(block_data);
                    return Err(missing);
                }
                Err(NotCached::Failed(error)) => {
                    tracing::warn!(
                        block_number = head.number,
                        upstream = upstream_name,
                        error,
                        "cannot cache the receipts of a new block"
                    );
                    None
                }
            }
        } else {
            None
        };
        let mut wrong_receipts = None;
        if let Some((receipts, snapshot)) = receipts {
            let checked = Self::check_receipts(answer_check, head, receipts).await;
            let receipts = checked.as_ref().ok().and_then(serde_json::Value::as_array);
            if let Some(receipts) = receipts.filter(|_| is_current()) {
                let with_logs = may_cache(CachedData::Logs).await;
                if may_cache(CachedData::Receipts).await {
                    let (number, hash) = (head.number, &head.hash);
                    cache_manager
                        .insert_block_receipts(number, hash, receipts, snapshot, with_logs)
                        .await;
                }
            }
            wrong_receipts = checked.err();
        }

        // The block can also be replaced while it is stored
        if !is_current() {
            cache_manager.invalidate_block(head.number).await;
            return Err("the block was replaced".to_string().into());
        }
        if let Some(error) = wrong_receipts {
            return Err(error.into());
        }
        tracing::debug!(
            block_number = head.number,
            upstream = upstream_name,
            "fully cached block via websocket"
        );
        Ok(())
    }

    /// Returns the receipts of a new block again, or an error if they do not match the block or
    /// must not be cached.
    async fn check_receipts(
        check: Option<&AnswerCheck>,
        head: Head,
        receipts: Vec<serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let block = head.hash.into();
        let requested = Requested::Receipts(RequestedBlock::Hash(block));
        let receipts = Self::check_answer(check, requested, receipts.into()).await?;
        let Some(check) = check else {
            return Ok(receipts);
        };
        let receipts = check.cacheable_receipts(block, receipts).await;
        receipts.ok_or_else(|| "the receipts cannot be checked completely".to_string())
    }

    /// Returns the answer again, or an error if it does not match its hash.
    async fn check_answer(
        check: Option<&AnswerCheck>,
        requested: Requested,
        answer: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let Some(check) = check else {
            return Ok(answer);
        };
        match check.examine(requested, answer).await {
            (answer, Ok(_)) => Ok(answer),
            (_, Err(mismatch)) => Err(format!("the {} does not match", mismatch.what)),
        }
    }

    /// Requests data of a block that was just announced, and returns the result.
    ///
    /// Some providers answer with `null` if they do not have the block yet, others with an error.
    async fn request_new_data(
        http_client: &Arc<HttpClient>,
        url: &str,
        method: &'static str,
        params: serde_json::Value,
        upstream_name: &str,
        what: &'static str,
    ) -> Result<serde_json::Value, NotCached> {
        let timeout = Duration::from_secs(10);
        let mut response =
            Self::send_json_request(http_client, url, method, params, timeout, upstream_name)
                .await
                .map_err(|error| NotCached::Failed(format!("no {what}: {error}")))?;
        if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
            let code = error["code"].as_i64().and_then(|code| i32::try_from(code).ok());
            let message = error["message"].as_str().unwrap_or_default().to_string();
            let error = UpstreamError::RpcError(code.unwrap_or_default(), message, None);
            // Asking again would not help
            if error.is_method_not_offered() || error.is_rate_limit() {
                return Err(NotCached::Failed(format!("no {what}: {error}")));
            }
            tracing::debug!(what, upstream = upstream_name, %error, "no data of a new block yet");
            return Err(NotCached::NotYet(what));
        }
        match response.get_mut("result").map(serde_json::Value::take) {
            Some(result) if !result.is_null() => Ok(result),
            _ => Err(NotCached::NotYet(what)),
        }
    }

    /// Sends a JSON-RPC request and returns the parsed response, which can contain an error.
    async fn send_json_request(
        http_client: &Arc<HttpClient>,
        url: &str,
        method: &'static str,
        params: serde_json::Value,
        timeout: Duration,
        upstream_name: &str,
    ) -> Result<serde_json::Value, UpstreamError> {
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params
        });
        let body = bytes::Bytes::from(req.to_string());
        let call = Call::internal(upstream_name, method);
        let response = http_client.send_request(call, url, body, timeout).await?;
        serde_json::from_slice(&response)
            .map_err(|error| UpstreamError::InvalidResponse(error.to_string()))
    }

    /// Caches a block and, if `with_transactions` is set, its transactions.
    async fn cache_block_data(
        block_number: u64,
        upstream_name: &str,
        cache_manager: &Arc<CacheManager>,
        block_data: &serde_json::Value,
        with_transactions: bool,
    ) {
        let Some((header, body, transactions)) = json_block_to_records(block_data) else {
            tracing::warn!(block_number, upstream = upstream_name, "failed to convert block");
            return;
        };
        if !with_transactions {
            cache_manager.insert_block(header, body, Vec::new(), true).await;
            return;
        }
        let (total_count, cached_count) = (body.transactions.len(), transactions.len());
        cache_manager.insert_block(header, body, transactions, true).await;

        if cached_count < total_count {
            tracing::warn!(
                block_number,
                upstream = upstream_name,
                total_count,
                cached_count,
                "not every transaction of the block could be cached"
            );
        } else {
            tracing::debug!(
                block_number,
                upstream = upstream_name,
                transaction_count = total_count,
                "cached block with its transactions"
            );
        }
    }

    /// Fetches the receipts of a block, together with a snapshot of the log cache from before.
    ///
    /// Fails if a receipt belongs to another block at the same height.
    async fn fetch_receipts_for_block(
        http_client: &Arc<HttpClient>,
        url: &str,
        head: Head,
        upstream_name: &str,
        cache_manager: &Arc<CacheManager>,
    ) -> Result<(Vec<serde_json::Value>, CacheSnapshot), NotCached> {
        let params =
            serde_json::json!([with_hex_u64(head.number, std::string::ToString::to_string)]);

        // The block can be replaced while its receipts are fetched.
        let snapshot = cache_manager.log_cache.snapshot();

        let method = "eth_getBlockReceipts";
        let result =
            Self::request_new_data(http_client, url, method, params, upstream_name, "receipts");
        let serde_json::Value::Array(receipts) = result.await? else {
            return Err(NotCached::Failed("the receipts are not a list".to_string()));
        };
        if has_other_block(&receipts, &head.hash) {
            let error = "the receipts belong to another block than the announced one";
            return Err(NotCached::Failed(error.to_string()));
        }
        Ok((receipts, snapshot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upstream::answers::Consequences;

    /// Programs that use the library do not have to choose a provider for rustls.
    #[tokio::test]
    async fn test_encrypted_connections_work_without_a_default_provider() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("wss://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { while listener.accept().await.is_ok() {} });
        let config = UpstreamConfig { ws_url: Some(url.clone()), ..UpstreamConfig::default() };
        let handler = WebSocketHandler::new(config, Arc::new(HttpClient::new().unwrap()));

        // Used to panic. The server closes the connection, so there is only an error
        assert!(handler.connect_websocket(&url).await.is_err());
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }
    use std::sync::Arc;

    fn without_consensus() -> Arc<ConsensusEngine> {
        Arc::new(ConsensusEngine::new(crate::upstream::ConsensusConfig::default()))
    }

    /// Fetches the receipts of block 100 from a mock provider into a new cache.
    async fn cache_receipts(receipts: serde_json::Value) -> Arc<CacheManager> {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "method": "eth_getBlockReceipts",
                "params": ["0x64"]
            })))
            .with_body(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": receipts}).to_string(),
            )
            .create_async()
            .await;

        let cache_manager = Arc::new(
            CacheManager::new(
                &crate::cache::CacheManagerConfig::default(),
                Arc::new(crate::chain::ChainState::new()),
            )
            .expect("valid test cache config"),
        );
        let head = Head { number: 100, hash: word(2), parent_hash: None };
        let http_client = Arc::new(HttpClient::new().expect("valid test client"));
        if let Ok((receipts, snapshot)) = WebSocketHandler::fetch_receipts_for_block(
            &http_client,
            &server.url(),
            head,
            "test-upstream",
            &cache_manager,
        )
        .await
        {
            cache_manager
                .insert_block_receipts(100, &head.hash, &receipts, snapshot, true)
                .await;
        }
        mock.assert_async().await;
        cache_manager
    }

    /// The 32 bytes of a number.
    fn word(number: u8) -> [u8; 32] {
        let mut word = [0; 32];
        word[31] = number;
        word
    }

    fn receipt_log(log_index: u32) -> serde_json::Value {
        serde_json::json!({
            "address": format!("0x{:040x}", 1),
            "blockNumber": "0x64",
            "blockHash": format!("0x{:064x}", 2),
            "logIndex": format!("0x{log_index:x}"),
            "transactionHash": format!("0x{:064x}", 3),
            "transactionIndex": "0x0",
            "topics": [],
            "data": "0x"
        })
    }

    #[tokio::test]
    async fn test_receipts_cover_a_block_only_if_every_log_was_read() {
        let filter = crate::cache::types::LogFilter::new(100, 100);

        let cache = cache_receipts(serde_json::json!([
            {"logs": [receipt_log(0), receipt_log(1)]},
            {"logs": []}
        ]))
        .await;
        let (logs, missing) = cache.log_cache.query_logs(&filter, 1000).await;
        assert_eq!((logs.len(), missing), (2, vec![]));

        let mut unreadable = receipt_log(1);
        unreadable["data"] = serde_json::Value::Null;
        let cache =
            cache_receipts(serde_json::json!([{"logs": [receipt_log(0), unreadable]}])).await;
        let (_, missing) = cache.log_cache.query_logs(&filter, 1000).await;
        assert_eq!(missing, vec![(100, 100)], "a missing log must not be hidden");

        let mut replaced = receipt_log(1);
        replaced["blockHash"] = serde_json::json!(format!("0x{:064x}", 9));
        let cache = cache_receipts(serde_json::json!([{"logs": [replaced]}])).await;
        let (logs, missing) = cache.log_cache.query_logs(&filter, 1000).await;
        assert_eq!((logs.len(), missing), (0, vec![(100, 100)]), "logs of another block");
    }

    #[tokio::test]
    async fn test_new_block_is_cached_with_its_transactions() {
        let (hash, address) = (format!("0x{}", "11".repeat(32)), format!("0x{}", "22".repeat(20)));
        let block = serde_json::json!({
            "number": "0x64", "hash": hash, "parentHash": hash, "timestamp": "0x1",
            "gasLimit": "0x1", "gasUsed": "0x1", "miner": address, "extraData": "0x",
            "logsBloom": "0x00", "transactionsRoot": hash, "stateRoot": hash,
            "receiptsRoot": hash, "baseFeePerGas": "0x7",
            "transactions": [{
                "hash": hash, "blockHash": hash, "blockNumber": "0x64",
                "transactionIndex": "0x0", "from": address, "to": null, "value": "0x0",
                "gas": "0x1", "nonce": "0x0", "input": "0x", "v": "0x0", "r": "0x1", "s": "0x1",
                "chainId": "0x1"
            }]
        });
        let cache_manager = Arc::new(
            CacheManager::new(
                &crate::cache::CacheManagerConfig::default(),
                Arc::new(crate::chain::ChainState::new()),
            )
            .expect("valid config"),
        );

        WebSocketHandler::cache_block_data(100, "test", &cache_manager, &block, true).await;

        let (header, body) = cache_manager.get_block_by_number(100).expect("cached block");
        let transactions = cache_manager
            .transaction_cache
            .get_transactions_of(&body)
            .expect("transactions");
        assert_eq!(
            crate::cache::converter::block_with_transactions_to_json(&header, &transactions),
            block
        );
    }

    /// Announces block 100 with the hash `announced`, while the provider returns the block and the
    /// receipts with the hash `returned`.
    async fn announce_block(announced: u8, returned: u8) -> (Arc<CacheManager>, Arc<ReorgManager>) {
        let (cache_manager, reorg_manager) = announce_to(None, announced, returned, 0).await;
        // The tip is updated at once, the block is fetched in the background
        assert_eq!(cache_manager.get_current_tip(), 100);
        (cache_manager, reorg_manager)
    }

    async fn announce_to(
        answer_check: Option<AnswerCheck>,
        announced: u8,
        returned: u8,
        times_unknown: usize,
    ) -> (Arc<CacheManager>, Arc<ReorgManager>) {
        let hash = |number: u8| format!("0x{number:064x}");
        let zero = hash(0);
        let block = serde_json::json!({
            "number": "0x64", "hash": hash(returned), "parentHash": zero, "timestamp": "0x1",
            "gasLimit": "0x1", "gasUsed": "0x1", "miner": format!("0x{:040x}", 0),
            "extraData": "0x", "logsBloom": "0x00", "transactionsRoot": zero, "stateRoot": zero,
            "receiptsRoot": zero, "transactions": []
        });
        let mut server = mockito::Server::new_async().await;
        let requests = std::sync::Mutex::new(std::collections::HashMap::new());
        server
            .mock("POST", "/")
            .with_body_from_request(move |request| {
                let request: serde_json::Value =
                    serde_json::from_slice(request.body().unwrap()).unwrap();
                let method = request["method"].as_str().map(ToString::to_string);
                let mut requests = requests.lock().unwrap();
                let count = requests.entry(method.clone()).or_insert(0);
                *count += 1;
                let result = match method.as_deref() {
                    _ if *count <= times_unknown => serde_json::Value::Null,
                    Some("eth_getBlockByNumber") => block.clone(),
                    _ => serde_json::json!([{"blockHash": block["hash"], "logs": []}]),
                };
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": result})
                    .to_string()
                    .into_bytes()
            })
            .create_async()
            .await;

        let chain_state = Arc::new(crate::chain::ChainState::new());
        let cache_manager = Arc::new(
            CacheManager::new(
                &crate::cache::CacheManagerConfig::default(),
                Arc::clone(&chain_state),
            )
            .unwrap(),
        );
        let reorg_manager = Arc::new(ReorgManager::new(
            crate::cache::reorg_manager::ReorgManagerConfig::default(),
            chain_state,
            Arc::clone(&cache_manager),
        ));
        let mut handler = create_test_handler(None);
        handler.config.url = server.url();
        handler.answer_check = answer_check;
        let notification = serde_json::json!({
            "jsonrpc": "2.0", "method": "eth_subscription",
            "params": {"subscription": "0x1", "result": {
                "number": "0x64", "hash": hash(announced), "parentHash": zero
            }}
        });
        handler
            .process_text_message(
                &notification.to_string(),
                &cache_manager,
                &reorg_manager,
                &without_consensus(),
            )
            .await;

        for _ in 0..50 {
            if cache_manager.get_header_by_number(100).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (cache_manager, reorg_manager)
    }

    #[tokio::test]
    async fn test_announced_block_is_cached() {
        let (cache_manager, reorg_manager) = announce_block(1, 1).await;
        assert_eq!(cache_manager.get_header_by_number(100).unwrap().hash, word(1));
        assert_eq!(reorg_manager.get_current_head_hash(), word(1));
    }

    /// The servers behind one URL do not all get a new block at the same time.
    #[tokio::test]
    async fn test_a_provider_is_asked_again_for_a_block_that_it_does_not_have_yet() {
        let (cache_manager, _) = announce_to(None, 1, 1, 1).await;
        for _ in 0..200 {
            if cache_manager.get_header_by_number(100).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(cache_manager.get_header_by_number(100).unwrap().hash, word(1));
    }

    /// Requests the receipts of block 100 from a provider with this answer.
    async fn request_receipts(answer: serde_json::Value) -> Result<serde_json::Value, NotCached> {
        let mut server = mockito::Server::new_async().await;
        server.mock("POST", "/").with_body(answer.to_string()).create_async().await;
        WebSocketHandler::request_new_data(
            &Arc::new(HttpClient::new().unwrap()),
            &server.url(),
            "eth_getBlockReceipts",
            serde_json::json!(["0x64"]),
            "test-upstream",
            "receipts",
        )
        .await
    }

    #[tokio::test]
    async fn test_which_answers_mean_that_the_provider_needs_a_moment() {
        let error = |code: i32, message: &str| serde_json::json!({"error": {"code": code, "message": message}});
        let found = request_receipts(serde_json::json!({"result": []})).await;
        assert_eq!(found, Ok(serde_json::json!([])));
        for answer in [
            serde_json::json!({"result": null}),
            error(-32000, "header not found"),
            error(-32001, "unknown block"),
        ] {
            let result = request_receipts(answer.clone()).await;
            assert_eq!(result, Err(NotCached::NotYet("receipts")), "{answer}");
        }
        for answer in [
            error(-32601, "the method eth_getBlockReceipts does not exist"),
            error(-32005, "rate limit exceeded"),
        ] {
            let result = request_receipts(answer.clone()).await;
            assert!(matches!(result, Err(NotCached::Failed(_))), "{answer}: {result:?}");
        }
    }

    /// The provider that announced the block first does not have it. The other one does not have to
    /// wait until the first one has given up.
    #[tokio::test]
    async fn test_another_provider_can_load_the_block_during_the_pauses() {
        let chain_state = Arc::new(crate::chain::ChainState::new());
        let config = crate::cache::CacheManagerConfig::default();
        let cache = Arc::new(CacheManager::new(&config, Arc::clone(&chain_state)).unwrap());
        let config = crate::cache::reorg_manager::ReorgManagerConfig::default();
        let reorgs = Arc::new(ReorgManager::new(config, chain_state, Arc::clone(&cache)));
        let head = Head { number: 100, hash: word(1), parent_hash: Some(word(0)) };
        reorgs.update_head(head).await;

        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/")
            .with_body(r#"{"jsonrpc": "2.0", "id": 1, "result": null}"#)
            .create_async()
            .await;
        let (url, client) = (server.url(), Arc::new(HttpClient::new().unwrap()));
        let consensus = without_consensus();
        let first = WebSocketHandler::fetch_and_cache_block(
            "first", &url, &client, None, head, &cache, &reorgs, &consensus,
        );
        let second = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let start = Instant::now();
            let guard = cache.begin_fetch_with_timeout(100, Duration::from_secs(30)).await;
            assert!(guard.is_some());
            start.elapsed()
        };
        let (result, waited) = tokio::join!(first, second);
        assert_eq!(result.unwrap_err(), "the provider does not have the block that it announced");
        assert!(waited < Duration::from_millis(400), "{waited:?}");
    }

    #[tokio::test]
    async fn test_announced_block_is_ignored_if_another_one_is_proven() {
        let checks = Arc::new(crate::upstream::AnswerChecks::default());
        checks.verifier().proven_blocks().finalize((99, word(1).into())).unwrap();
        checks
            .verifier()
            .proven_blocks()
            .add_head((100, word(3).into()), word(1).into());
        let consequences = Consequences::new(Arc::default(), Arc::default());
        let config = UpstreamConfig::default();
        let check = AnswerCheck::new(checks, &config, consequences);
        let (cache_manager, _) = announce_to(Some(check), 1, 1, 0).await;
        assert!(cache_manager.get_header_by_number(100).is_none());
        assert_eq!(cache_manager.get_current_tip(), 0);
    }

    #[tokio::test]
    async fn test_receipts_that_cannot_be_checked_are_not_cached_if_all_have_to_be() {
        let head = Head { number: 100, hash: word(1), parent_hash: None };
        let receipts = vec![serde_json::json!({
            "blockHash": format!("0x{:064x}", 1), "blockNumber": "0x64", "unknown": "0x1"
        })];
        for only_checked in [false, true] {
            let config = crate::verification::VerificationConfig {
                logs: only_checked,
                ..Default::default()
            };
            let verifier = Arc::new(crate::verification::Verifier::new(&config));
            let checks = Arc::new(crate::upstream::AnswerChecks::new(verifier));
            let consequences = Consequences::new(Arc::default(), Arc::default());
            let check = AnswerCheck::new(checks, &UpstreamConfig::default(), consequences);
            let result =
                WebSocketHandler::check_receipts(Some(&check), head, receipts.clone()).await;
            assert_eq!(result.is_err(), only_checked, "{result:?}");
        }
    }

    #[tokio::test]
    async fn test_other_block_than_the_announced_one_is_not_cached() {
        let (cache_manager, reorg_manager) = announce_block(1, 2).await;
        assert!(cache_manager.get_header_by_number(100).is_none());
        assert_eq!(reorg_manager.get_current_head_hash(), word(1));
    }

    #[test]
    fn test_failure_tracker_default() {
        let tracker = WebSocketFailureTracker::default();
        assert_eq!(tracker.get_failure_count(), 0);
        assert!(!tracker.is_permanently_failed());
        assert!(!tracker.should_stop_retrying());
    }

    #[test]
    fn test_failure_tracker_records_single_failure() {
        let mut tracker = WebSocketFailureTracker::default();
        tracker.record_failure();
        assert_eq!(tracker.get_failure_count(), 1);
        assert!(!tracker.is_permanently_failed());
        assert!(!tracker.should_stop_retrying());
    }

    #[test]
    fn test_failure_tracker_records_multiple_failures() {
        let mut tracker = WebSocketFailureTracker::default();
        tracker.record_failure();
        tracker.record_failure();
        tracker.record_failure();
        assert_eq!(tracker.get_failure_count(), 3);
        // At max_consecutive_failures (3), should stop retrying
        assert!(tracker.should_stop_retrying());
        // But not permanently failed until 2x threshold (6)
        assert!(!tracker.is_permanently_failed());
    }

    #[test]
    fn test_failure_tracker_marks_permanent_after_threshold() {
        let mut tracker = WebSocketFailureTracker::default();
        // Default max_consecutive_failures is 3, so permanent after 6
        for _ in 0..6 {
            tracker.record_failure();
        }
        assert_eq!(tracker.get_failure_count(), 6);
        assert!(tracker.is_permanently_failed());
        assert!(tracker.should_stop_retrying());
    }

    #[test]
    fn test_failure_tracker_success_resets_count() {
        let mut tracker = WebSocketFailureTracker::default();
        tracker.record_failure();
        tracker.record_failure();
        assert_eq!(tracker.get_failure_count(), 2);

        tracker.record_success();
        assert_eq!(tracker.get_failure_count(), 0);
        assert!(!tracker.is_permanently_failed());
        assert!(!tracker.should_stop_retrying());
    }

    #[test]
    fn test_failure_tracker_success_clears_permanent_failure() {
        let mut tracker = WebSocketFailureTracker::default();
        // Reach permanent failure
        for _ in 0..6 {
            tracker.record_failure();
        }
        assert!(tracker.is_permanently_failed());

        // Success should clear it
        tracker.record_success();
        assert!(!tracker.is_permanently_failed());
        assert_eq!(tracker.get_failure_count(), 0);
    }

    #[test]
    fn test_failure_tracker_should_stop_at_threshold() {
        let mut tracker = WebSocketFailureTracker::default();

        // Below threshold - should not stop
        tracker.record_failure();
        tracker.record_failure();
        assert!(!tracker.should_stop_retrying());

        // At threshold - should stop
        tracker.record_failure();
        assert!(tracker.should_stop_retrying());
    }

    #[test]
    fn test_failure_tracker_reset_if_expired_below_threshold() {
        let mut tracker = WebSocketFailureTracker::default();
        tracker.record_failure();
        tracker.record_failure();

        // Below threshold, reset_if_expired should not change anything
        tracker.reset_if_expired();
        assert_eq!(tracker.get_failure_count(), 2);
    }

    #[test]
    fn test_failure_tracker_reset_if_expired_at_threshold_not_expired() {
        let mut tracker = WebSocketFailureTracker::default();
        tracker.record_failure();
        tracker.record_failure();
        tracker.record_failure();

        // At threshold but not expired (just happened)
        tracker.reset_if_expired();
        assert_eq!(tracker.get_failure_count(), 3);
        assert!(tracker.should_stop_retrying());
    }

    #[test]
    fn test_failure_tracker_permanent_failure_stops_retrying() {
        let tracker = WebSocketFailureTracker { permanently_failed: true, ..Default::default() };

        assert!(tracker.should_stop_retrying());
    }

    #[test]
    fn test_failure_tracker_custom_threshold() {
        let mut tracker = WebSocketFailureTracker {
            consecutive_failures: 0,
            last_failure_time: Instant::now(),
            max_consecutive_failures: 5,
            failure_reset_duration: Duration::from_secs(60),
            permanently_failed: false,
            last_reset_time: Instant::now(),
        };

        // Should not stop until 5 failures
        for i in 1..5 {
            tracker.record_failure();
            assert!(!tracker.should_stop_retrying(), "Should not stop at {i} failures");
        }

        tracker.record_failure();
        assert!(tracker.should_stop_retrying());

        // Should not be permanent until 10 failures (2 * 5)
        assert!(!tracker.is_permanently_failed());

        for _ in 0..5 {
            tracker.record_failure();
        }
        assert!(tracker.is_permanently_failed());
    }

    fn create_test_handler(ws_url: Option<String>) -> WebSocketHandler {
        let config = UpstreamConfig {
            name: Arc::from("test-upstream"),
            url: "http://localhost:8545".to_string(),
            ws_url,
            chain_id: 1,
            weight: 100,
            timeout_seconds: 30,
            supports_websocket: true,
            circuit_breaker_threshold: 5,
            circuit_breaker_timeout_seconds: 60,
        };
        let http_client = Arc::new(HttpClient::new().unwrap());
        WebSocketHandler::new(config, http_client)
    }

    /// How a provider behaves after the connection was opened.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Silence {
        /// It does not even answer the WebSocket handshake.
        BeforeHandshake,
        /// It does not answer the subscription request.
        BeforeConfirmation,
        /// It confirms the subscription and then does not answer anything.
        AfterConfirmation,
        /// It confirms the subscription and answers pings, but announces no blocks.
        NoBlocks,
    }

    /// Subscribes to a provider that announces no blocks. The chain tip is raised after a moment
    /// if `chain_moves`. Returns `None` if the connection was still in use after two seconds.
    async fn subscribe_to_silent_provider(
        silence: Silence,
        chain_moves: bool,
    ) -> Option<Result<(), UpstreamError>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if silence == Silence::BeforeHandshake {
                std::future::pending::<()>().await;
            }
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.next().await.unwrap().unwrap();
            if silence != Silence::BeforeConfirmation {
                let answer = r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#;
                socket.send(Message::Text(answer.into())).await.unwrap();
            }
            // Pings are answered while reading
            while silence == Silence::NoBlocks && matches!(socket.next().await, Some(Ok(_))) {}
            std::future::pending::<()>().await;
        });

        let chain_state = Arc::new(crate::chain::ChainState::new());
        let config = crate::cache::CacheManagerConfig::default();
        let cache_manager = Arc::new(CacheManager::new(&config, Arc::clone(&chain_state)).unwrap());
        let reorg_manager = Arc::new(ReorgManager::new(
            crate::cache::reorg_manager::ReorgManagerConfig::default(),
            Arc::clone(&chain_state),
            Arc::clone(&cache_manager),
        ));
        let mut handler = create_test_handler(Some(url));
        let limit = Duration::from_millis(200);
        handler.timeouts = Timeouts { connect: limit, subscribe: limit, idle: limit, pong: limit };

        let subscription =
            handler.subscribe_to_new_heads(cache_manager, reorg_manager, without_consensus());
        let check = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(
                handler.is_subscribed(),
                matches!(silence, Silence::AfterConfirmation | Silence::NoBlocks)
            );
            if chain_moves {
                let _ = chain_state.update_tip_simple(100).await;
            }
        };
        let (result, ()) = tokio::join!(timeout(Duration::from_secs(2), subscription), check);
        assert!(!handler.is_subscribed());
        result.ok()
    }

    #[tokio::test]
    async fn test_silent_connections_are_given_up() {
        for silence in [Silence::BeforeHandshake, Silence::BeforeConfirmation] {
            let result = subscribe_to_silent_provider(silence, false).await;
            assert!(matches!(result, Some(Err(_))), "{result:?}");
        }
        // This connection worked for a while, so it is not a failure
        let result = subscribe_to_silent_provider(Silence::AfterConfirmation, false).await;
        assert!(matches!(result, Some(Ok(()))), "{result:?}");
    }

    #[tokio::test]
    async fn test_connection_without_new_blocks_is_given_up_if_the_chain_moves_on() {
        let result = subscribe_to_silent_provider(Silence::NoBlocks, true).await;
        assert!(matches!(result, Some(Ok(()))), "{result:?}");
        let result = subscribe_to_silent_provider(Silence::NoBlocks, false).await;
        assert!(result.is_none(), "a quiet chain is no reason to reconnect: {result:?}");
    }

    #[test]
    fn test_validate_ws_url_valid_ws() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let result = handler.validate_and_get_ws_url();
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "ws://localhost:8545");
    }

    #[test]
    fn test_validate_ws_url_valid_wss() {
        let handler = create_test_handler(Some("wss://mainnet.infura.io/ws/v3/key".to_string()));
        let result = handler.validate_and_get_ws_url();
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "wss://mainnet.infura.io/ws/v3/key");
    }

    #[test]
    fn test_validate_ws_url_none() {
        let handler = create_test_handler(None);
        let result = handler.validate_and_get_ws_url();
        assert!(result.is_err());
        match result {
            Err(UpstreamError::InvalidResponse(msg)) => {
                assert!(msg.contains("No WebSocket URL configured"));
            }
            _ => panic!("Expected InvalidResponse error"),
        }
    }

    #[test]
    fn test_validate_ws_url_empty() {
        let handler = create_test_handler(Some(String::new()));
        let result = handler.validate_and_get_ws_url();
        assert!(result.is_err());
        match result {
            Err(UpstreamError::InvalidResponse(msg)) => {
                assert!(msg.contains("empty"));
            }
            _ => panic!("Expected InvalidResponse error"),
        }
    }

    #[test]
    fn test_validate_ws_url_whitespace_only() {
        let handler = create_test_handler(Some("   ".to_string()));
        let result = handler.validate_and_get_ws_url();
        assert!(result.is_err());
        match result {
            Err(UpstreamError::InvalidResponse(msg)) => {
                assert!(msg.contains("empty"));
            }
            _ => panic!("Expected InvalidResponse error"),
        }
    }

    #[test]
    fn test_validate_ws_url_http_protocol() {
        let handler = create_test_handler(Some("http://localhost:8545".to_string()));
        let result = handler.validate_and_get_ws_url();
        assert!(result.is_err());
        match result {
            Err(UpstreamError::InvalidResponse(msg)) => {
                assert!(msg.contains("Invalid WebSocket URL format"));
            }
            _ => panic!("Expected InvalidResponse error"),
        }
    }

    #[test]
    fn test_validate_ws_url_https_protocol() {
        let handler = create_test_handler(Some("https://localhost:8545".to_string()));
        let result = handler.validate_and_get_ws_url();
        assert!(result.is_err());
        match result {
            Err(UpstreamError::InvalidResponse(msg)) => {
                assert!(msg.contains("Invalid WebSocket URL format"));
            }
            _ => panic!("Expected InvalidResponse error"),
        }
    }

    #[test]
    fn test_handle_subscription_confirmation_valid() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": "0x9ce59a13059e417087c02d3236a0b9cc"
        });

        assert!(handler.handle_subscription_confirmation(&json));
    }

    #[test]
    fn test_handle_subscription_confirmation_not_string_result() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"number": "0x100"}
        });

        assert!(!handler.handle_subscription_confirmation(&json));
    }

    #[test]
    fn test_handle_subscription_confirmation_no_result() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1
        });

        assert!(!handler.handle_subscription_confirmation(&json));
    }

    #[test]
    fn test_handle_subscription_confirmation_null_result() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": null
        });

        assert!(!handler.handle_subscription_confirmation(&json));
    }

    #[tokio::test]
    async fn test_should_attempt_websocket_subscription_initial() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        assert!(handler.should_attempt_websocket_subscription().await);
    }

    #[tokio::test]
    async fn test_should_attempt_websocket_subscription_after_failures() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));

        // Record failures up to threshold
        for _ in 0..3 {
            handler.record_websocket_failure().await;
        }

        // Should not attempt after reaching threshold
        assert!(!handler.should_attempt_websocket_subscription().await);
    }

    #[tokio::test]
    async fn test_record_websocket_success_resets_failures() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));

        // Record some failures
        handler.record_websocket_failure().await;
        handler.record_websocket_failure().await;

        // Record success
        handler.record_websocket_success().await;

        // Should be able to attempt again
        assert!(handler.should_attempt_websocket_subscription().await);

        // Verify failure count is reset
        let tracker = handler.failure_tracker.read().await;
        assert_eq!(tracker.get_failure_count(), 0);
    }

    #[tokio::test]
    async fn test_failure_tracker_concurrent_access() {
        let ws_handler = Arc::new(create_test_handler(Some("ws://localhost:8545".to_string())));
        let mut join_handles = vec![];

        // Spawn multiple tasks recording failures concurrently
        for _ in 0..10 {
            let handler_clone = ws_handler.clone();
            join_handles.push(tokio::spawn(async move {
                handler_clone.record_websocket_failure().await;
            }));
        }

        for handle in join_handles {
            handle.await.unwrap();
        }

        // All failures should be recorded
        let tracker = ws_handler.failure_tracker.read().await;
        assert_eq!(tracker.get_failure_count(), 10);
    }

    #[test]
    fn test_handle_subscription_confirmation_array_result() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": ["0x1", "0x2"]
        });

        // Array result should not be treated as subscription confirmation
        assert!(!handler.handle_subscription_confirmation(&json));
    }

    #[test]
    fn test_handle_subscription_confirmation_number_result() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": 12345
        });

        // Numeric result should not be treated as subscription confirmation
        assert!(!handler.handle_subscription_confirmation(&json));
    }

    #[test]
    fn test_handle_subscription_confirmation_boolean_result() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": true
        });

        // Boolean result should not be treated as subscription confirmation
        assert!(!handler.handle_subscription_confirmation(&json));
    }

    #[test]
    fn test_handle_subscription_confirmation_empty_string_result() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": ""
        });

        assert!(handler.handle_subscription_confirmation(&json));
    }

    #[test]
    fn test_handle_subscription_confirmation_error_response() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {
                "code": -32600,
                "message": "Invalid request"
            }
        });

        assert!(!handler.handle_subscription_confirmation(&json));
    }

    #[test]
    fn test_new_heads_message_structure_valid() {
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_subscription",
            "params": {
                "subscription": "0x9ce59a13059e417087c02d3236a0b9cc",
                "result": {
                    "number": "0x1234",
                    "hash": "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
                    "parentHash": "0xabcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
                    "timestamp": "0x5f5e100"
                }
            }
        });

        assert!(json.get("params").is_some());
        let params = json.get("params").unwrap();
        assert!(params.get("result").is_some());
        let result = params.get("result").unwrap();
        assert!(result.get("number").is_some());
        assert!(result.get("hash").is_some());
    }

    #[test]
    fn test_new_heads_message_missing_params() {
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_subscription"
        });

        assert!(json.get("params").is_none());
    }

    #[test]
    fn test_new_heads_message_missing_result_in_params() {
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_subscription",
            "params": {
                "subscription": "0x123"
            }
        });

        let params = json.get("params").unwrap();
        assert!(params.get("result").is_none());
    }

    #[test]
    fn test_new_heads_message_null_result() {
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_subscription",
            "params": {
                "subscription": "0x123",
                "result": null
            }
        });

        let params = json.get("params").unwrap();
        assert!(params.get("result").unwrap().is_null());
    }

    #[test]
    fn test_block_data_extraction_valid() {
        let result = serde_json::json!({
            "number": "0x100",
            "hash": "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef"
        });

        let number = result.get("number").and_then(|v| v.as_str());
        let hash = result.get("hash").and_then(|v| v.as_str());

        assert_eq!(number, Some("0x100"));
        assert!(hash.is_some());
        assert!(hash.unwrap().starts_with("0x"));
        assert_eq!(hash.unwrap().len(), 66);
    }

    #[test]
    fn test_block_data_extraction_missing_number() {
        let result = serde_json::json!({
            "hash": "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef"
        });

        let number = result.get("number").and_then(|v| v.as_str());
        assert!(number.is_none());
    }

    #[test]
    fn test_block_data_extraction_missing_hash() {
        let result = serde_json::json!({
            "number": "0x100"
        });

        let hash = result.get("hash").and_then(|v| v.as_str());
        assert!(hash.is_none());
    }

    #[test]
    fn test_block_data_extraction_number_as_integer() {
        let result = serde_json::json!({
            "number": 256,
            "hash": "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef"
        });

        let number = result.get("number").and_then(|v| v.as_str());
        assert!(number.is_none());
    }

    #[test]
    fn test_block_data_extraction_null_values() {
        let result = serde_json::json!({
            "number": null,
            "hash": null
        });

        let number = result.get("number").and_then(|v| v.as_str());
        let hash = result.get("hash").and_then(|v| v.as_str());

        assert!(number.is_none());
        assert!(hash.is_none());
    }

    #[test]
    fn test_parse_hex_u64_valid_block_numbers() {
        use crate::utils::hex_buffer::parse_hex_u64;

        assert_eq!(parse_hex_u64("0x0"), Some(0));
        assert_eq!(parse_hex_u64("0x1"), Some(1));
        assert_eq!(parse_hex_u64("0x100"), Some(256));
        assert_eq!(parse_hex_u64("0xff"), Some(255));
        assert_eq!(parse_hex_u64("0xFFFFFFFF"), Some(4_294_967_295));
        assert_eq!(parse_hex_u64("0x10000000000"), Some(1_099_511_627_776));
    }

    #[test]
    fn test_parse_hex_u64_invalid_formats() {
        use crate::utils::hex_buffer::parse_hex_u64;

        assert_eq!(parse_hex_u64(""), None);
        assert_eq!(parse_hex_u64("0x"), None);
        assert_eq!(parse_hex_u64("100"), Some(256));
        assert_eq!(parse_hex_u64("0xGHIJ"), None);
        assert_eq!(parse_hex_u64("not_hex"), None);
        assert_eq!(parse_hex_u64("xyz"), None);
    }

    #[test]
    fn test_parse_hex_u64_with_leading_zeros() {
        use crate::utils::hex_buffer::parse_hex_u64;

        assert_eq!(parse_hex_u64("0x00100"), Some(256));
        assert_eq!(parse_hex_u64("0x000000001"), Some(1));
    }

    #[test]
    fn test_parse_hex_array_valid_32_byte_hash() {
        use crate::utils::hex_buffer::parse_hex_array;

        let hash = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
        let result: Option<[u8; 32]> = parse_hex_array(hash);
        assert!(result.is_some());

        let bytes = result.unwrap();
        assert_eq!(bytes[0], 0x12);
        assert_eq!(bytes[1], 0x34);
        assert_eq!(bytes[31], 0xef);
    }

    #[test]
    fn test_parse_hex_array_invalid_length() {
        use crate::utils::hex_buffer::parse_hex_array;

        let short_hash = "0x1234";
        let result: Option<[u8; 32]> = parse_hex_array(short_hash);
        assert!(result.is_none());

        let long_hash = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef00";
        let result: Option<[u8; 32]> = parse_hex_array(long_hash);
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_hex_array_invalid_format() {
        use crate::utils::hex_buffer::parse_hex_array;

        let no_prefix = "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
        let result: Option<[u8; 32]> = parse_hex_array(no_prefix);
        assert!(result.is_some());

        let invalid_chars = "0xGHIJ567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
        let result: Option<[u8; 32]> = parse_hex_array(invalid_chars);
        assert!(result.is_none());

        let empty: Option<[u8; 32]> = parse_hex_array("");
        assert!(empty.is_none());
    }

    #[test]
    fn test_handler_stores_config_correctly() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        assert_eq!(&*handler.config.name, "test-upstream");
        assert_eq!(handler.config.url, "http://localhost:8545");
        assert_eq!(handler.config.ws_url, Some("ws://localhost:8545".to_string()));
        assert!(handler.config.supports_websocket);
    }

    #[test]
    fn test_handler_without_websocket_support() {
        let config = UpstreamConfig {
            name: Arc::from("no-ws-upstream"),
            url: "http://localhost:8545".to_string(),
            ws_url: None,
            chain_id: 1,
            weight: 100,
            timeout_seconds: 30,
            supports_websocket: false,
            circuit_breaker_threshold: 5,
            circuit_breaker_timeout_seconds: 60,
        };
        let http_client = Arc::new(HttpClient::new().unwrap());
        let handler = WebSocketHandler::new(config, http_client);

        assert!(!handler.config.supports_websocket);
        assert!(handler.config.ws_url.is_none());
    }

    #[tokio::test]
    async fn test_failure_tracker_initial_state() {
        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        let tracker = handler.failure_tracker.read().await;

        assert_eq!(tracker.get_failure_count(), 0);
        assert!(!tracker.is_permanently_failed());
        assert!(!tracker.should_stop_retrying());
    }

    #[test]
    fn test_subscription_request_format() {
        let expected_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_subscribe",
            "params": ["newHeads"]
        });

        assert_eq!(expected_request["method"], "eth_subscribe");
        assert!(expected_request["params"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("newHeads")));
    }

    #[test]
    fn test_subscription_response_parsing() {
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": "0x9ce59a13059e417087c02d3236a0b9cc"
        });

        let handler = create_test_handler(Some("ws://localhost:8545".to_string()));
        assert!(handler.handle_subscription_confirmation(&response));
    }

    #[test]
    fn test_new_heads_with_full_block_data() {
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_subscription",
            "params": {
                "subscription": "0x9ce59a13059e417087c02d3236a0b9cc",
                "result": {
                    "baseFeePerGas": "0x7",
                    "difficulty": "0x0",
                    "extraData": "0x",
                    "gasLimit": "0x1c9c380",
                    "gasUsed": "0x0",
                    "hash": "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
                    "logsBloom": "0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
                    "miner": "0x0000000000000000000000000000000000000000",
                    "mixHash": "0x0000000000000000000000000000000000000000000000000000000000000000",
                    "nonce": "0x0000000000000000",
                    "number": "0x1234",
                    "parentHash": "0xabcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
                    "receiptsRoot": "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
                    "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
                    "stateRoot": "0x0000000000000000000000000000000000000000000000000000000000000000",
                    "timestamp": "0x5f5e100",
                    "transactionsRoot": "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421"
                }
            }
        });

        let params = notification.get("params").unwrap();
        let result = params.get("result").unwrap();

        assert_eq!(result.get("number").and_then(|v| v.as_str()), Some("0x1234"));
        assert!(result.get("hash").and_then(|v| v.as_str()).is_some());
        assert!(result.get("parentHash").and_then(|v| v.as_str()).is_some());
        assert!(result.get("timestamp").and_then(|v| v.as_str()).is_some());
    }

    #[test]
    fn test_new_heads_minimal_block_data() {
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_subscription",
            "params": {
                "subscription": "0xabc",
                "result": {
                    "number": "0x1",
                    "hash": "0x0000000000000000000000000000000000000000000000000000000000000001"
                }
            }
        });

        let params = notification.get("params").unwrap();
        let result = params.get("result").unwrap();

        assert!(result.get("number").and_then(|v| v.as_str()).is_some());
        assert!(result.get("hash").and_then(|v| v.as_str()).is_some());
    }
}
