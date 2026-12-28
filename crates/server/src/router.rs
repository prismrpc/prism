use axum::{
    extract::{rejection::JsonRejection, FromRef, FromRequest, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use futures::{stream, StreamExt};
use prism_core::{
    auth::AuthError,
    metrics::UNANSWERED_AFTER,
    middleware::KeySession,
    proxy::{ProxyEngine, ProxyError},
    types::{CacheStatus, JsonRpcRequest, JsonRpcResponse},
};
use serde_json::Value;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::timeout,
};
use tracing::{info, warn};

/// Maximum number of requests in a batch.
pub const MAX_BATCH_ITEMS: usize = 1000;

/// How long a client may take to send the body of a request.
const BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// What [`handle_rpc`] needs: the engine and the limits for requests.
#[derive(Clone)]
pub struct RpcState {
    proxy_engine: Arc<ProxyEngine>,
    permits: Arc<Semaphore>,
    /// How many requests of the same batch are processed at the same time.
    batch_concurrency: usize,
    request_timeout: Duration,
    /// How many bytes the answers of one batch can have together.
    max_batch_size: usize,
}

/// The default of [`RpcState::with_max_batch_size`], 512 MB.
const MAX_BATCH_SIZE: usize = 512 * 1024 * 1024;

impl RpcState {
    /// Creates the state for the RPC route.
    ///
    /// At most `max_concurrent_requests` requests are processed at the same time, and others wait.
    /// Each request of a batch counts, and one batch uses at most half of them.
    /// A request that is not finished after `request_timeout` is answered with an error.
    #[must_use]
    pub fn new(
        proxy_engine: Arc<ProxyEngine>,
        max_concurrent_requests: usize,
        request_timeout: Duration,
    ) -> Self {
        let permits = Semaphore::new(max_concurrent_requests.min(Semaphore::MAX_PERMITS));
        Self {
            proxy_engine,
            permits: Arc::new(permits),
            batch_concurrency: (max_concurrent_requests / 2).max(1),
            request_timeout,
            max_batch_size: MAX_BATCH_SIZE,
        }
    }

    /// Sets how many bytes the answers of one batch can have together. The requests after that are
    /// answered with an error.
    #[must_use]
    pub fn with_max_batch_size(self, max_batch_size: usize) -> Self {
        Self { max_batch_size, ..self }
    }
}

impl FromRef<RpcState> for Arc<ProxyEngine> {
    fn from_ref(state: &RpcState) -> Self {
        state.proxy_engine.clone()
    }
}

/// The time by which a request has to be answered.
#[derive(Clone, Copy)]
struct Deadline {
    received: Instant,
    limit: Duration,
}

impl Deadline {
    fn remaining(self) -> Duration {
        self.limit.saturating_sub(self.received.elapsed())
    }
}

/// Attempts to extract the "id" field from a JSON value.
/// Per JSON-RPC 2.0 spec, the ID should be preserved in error responses when possible.
/// Returns Null if the ID cannot be extracted (e.g., malformed request).
fn extract_request_id(payload: &Value) -> Arc<Value> {
    Arc::new(payload.get("id").cloned().unwrap_or(Value::Null))
}

/// Returns `true` for a valid request without an id. The client does not want an answer to it.
///
/// Without a version and a method it is an invalid request, which is answered with an error.
fn is_notification(payload: &Value) -> bool {
    payload.is_object() &&
        payload.get("id").is_none() &&
        payload.get("jsonrpc").is_some_and(|version| version == "2.0") &&
        payload.get("method").is_some_and(Value::is_string)
}

/// Returns `true` if a client that does not want an answer still expects something to happen.
///
/// All other methods only read data, so there is nothing to do for them without an answer.
fn has_effect(notification: &Value) -> bool {
    notification
        .get("method")
        .is_some_and(|method| method == "eth_sendRawTransaction")
}

/// Processes a request that must not be answered.
async fn process_notification(
    state: &RpcState,
    session: Option<&KeySession>,
    deadline: Deadline,
    mut payload: Value,
) {
    payload["id"] = Value::Null;
    if let Err(e) = process_request(state, session, deadline, payload).await {
        let response = e.into_response(Arc::default());
        warn!(error = ?response.error, "a transaction without an id was not sent");
    }
}

/// Why a request has no result.
enum RequestFailure {
    /// The body is not JSON, or could not be read.
    Unreadable(JsonRejection),
    /// The body did not arrive in time.
    BodyTimedOut,
    /// The body is JSON, but not a JSON-RPC request.
    Invalid(String),
    /// The other answers of the batch are too large already.
    BatchTooLarge(usize),
    /// The API key may not make this request now.
    Denied(AuthError),
    /// The request was not finished in time.
    TimedOut,
    /// Prism could not process the request.
    Failed(ProxyError),
}

impl RequestFailure {
    fn status(&self) -> StatusCode {
        match self {
            Self::Unreadable(rejection) => rejection.status(),
            Self::BodyTimedOut => StatusCode::REQUEST_TIMEOUT,
            Self::Denied(AuthError::MethodNotAllowed(_)) => StatusCode::FORBIDDEN,
            Self::Denied(AuthError::RateLimitExceeded | AuthError::QuotaExceeded) => {
                StatusCode::TOO_MANY_REQUESTS
            }
            Self::Denied(_) => StatusCode::UNAUTHORIZED,
            Self::TimedOut => StatusCode::GATEWAY_TIMEOUT,
            Self::Invalid(_) | Self::BatchTooLarge(_) => StatusCode::BAD_REQUEST,
            Self::Failed(e) => {
                StatusCode::from_u16(e.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
    }

    fn into_response(self, id: Arc<Value>) -> JsonRpcResponse {
        let (code, message) = match self {
            Self::Unreadable(JsonRejection::JsonSyntaxError(e)) => {
                (-32700, format!("Parse error: {}", e.body_text()))
            }
            Self::Unreadable(e) => (-32600, format!("Invalid request: {}", e.body_text())),
            Self::BodyTimedOut => {
                (-32600, "Invalid request: the body did not arrive in time".to_string())
            }
            Self::Invalid(reason) => (-32600, format!("Invalid request: {reason}")),
            Self::BatchTooLarge(limit) => (
                -32602,
                format!(
                    "The answers of this batch are larger than {} MB, send fewer requests at once",
                    limit / 1024 / 1024
                ),
            ),
            Self::Denied(e @ (AuthError::RateLimitExceeded | AuthError::QuotaExceeded)) => {
                (-32005, e.to_string())
            }
            Self::Denied(e) => (-32001, e.to_string()),
            Self::TimedOut => (-32002, "Request timed out".to_string()),
            Self::Failed(e) => (e.json_rpc_code(), e.to_string()),
        };
        JsonRpcResponse::error(code, message, id)
    }

    /// Answers a request, or a batch as a whole, with only this error.
    fn into_answer(self, id: Arc<Value>) -> Response {
        let status = self.status();
        answer(status, "MISS".to_string(), &self.into_response(id))
    }
}

fn answer(status: StatusCode, cache_status: String, body: &impl serde::Serialize) -> Response {
    (status, [("x-cache-status", cache_status)], Json(body)).into_response()
}

/// Processes one request, within the limits of the server and of the API key it was made with.
async fn process_request(
    state: &RpcState,
    session: Option<&KeySession>,
    deadline: Deadline,
    payload: Value,
) -> Result<JsonRpcResponse, RequestFailure> {
    let _permit = match state.permits.try_acquire() {
        Ok(permit) => permit,
        Err(_) => wait_for_permit(state, deadline, &payload).await?,
    };

    let proxy_engine = &state.proxy_engine;
    let request: JsonRpcRequest =
        serde_json::from_value(payload).map_err(|e| RequestFailure::Invalid(e.to_string()))?;
    if !matches!(*request.id, Value::String(_) | Value::Number(_) | Value::Null) {
        let reason = "the id must be a string, a number or null".to_string();
        return Err(RequestFailure::Invalid(reason));
    }
    let method = request.method.clone();

    if let Some(session) = session {
        if let Err(e) = session.authorize(&method) {
            proxy_engine
                .get_metrics_collector()
                .record_auth_error(&e, Some(&session.key().name));
            return Err(RequestFailure::Denied(e));
        }
    }

    let usage = session.map(|session| KeyUsage {
        session,
        method: &method,
        start: tokio::time::Instant::now(),
        success: None,
    });
    let processed = proxy_engine.process_request_within(request, deadline.remaining()).await;
    let result = if let Some(result) = processed {
        result.map_err(RequestFailure::Failed)
    } else {
        warn!(method = %method, "request timed out");
        Err(RequestFailure::TimedOut)
    };
    if let Some(mut usage) = usage {
        usage.success = Some(result.as_ref().is_ok_and(|response| response.error.is_none()));
    }
    result
}

/// Waits until fewer requests are processed. If this takes too long, or if the client closes the
/// connection, the request counts as failed.
async fn wait_for_permit<'a>(
    state: &'a RpcState,
    deadline: Deadline,
    payload: &Value,
) -> Result<SemaphorePermit<'a>, RequestFailure> {
    // Requests that would be rejected are not counted
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .filter(|method| ProxyEngine::is_method_supported(method));
    let metrics = state.proxy_engine.get_metrics_collector();
    let running = method.map(|method| metrics.start_request(method));

    let permit = timeout(deadline.remaining(), state.permits.acquire()).await;
    let permit = permit.ok().and_then(Result::ok);
    match running {
        // Counted by the engine from here on
        Some(running) if permit.is_some() => running.ignore(),
        Some(running) => running.finish("upstream", false),
        None => {}
    }
    permit.ok_or_else(|| {
        warn!("request timed out while waiting for other requests to finish");
        RequestFailure::TimedOut
    })
}

/// Adds a request to the statistics of its API key when it ends, also if the client closes the
/// connection before the answer. It counts for the limits of the key in any case.
struct KeyUsage<'a> {
    session: &'a KeySession,
    method: &'a str,
    start: tokio::time::Instant,
    /// `None` until there is an answer.
    success: Option<bool>,
}

impl Drop for KeyUsage<'_> {
    fn drop(&mut self) {
        let duration = self.start.elapsed();
        let success = self.success.unwrap_or(duration < UNANSWERED_AFTER);
        self.session.record(self.method, duration, success);
    }
}

/// Handles JSON-RPC requests (single or batched).
///
/// Per JSON-RPC 2.0 spec, a batch request is an array of request objects.
/// This handler detects arrays vs objects and processes accordingly.
///
/// Requests without an id are notifications, which must not be answered. Only transactions are
/// processed then, because all other methods only read data.
///
/// If API keys are enabled, the middleware provides the [`KeySession`] of the client.
pub async fn handle_rpc(
    State(state): State<RpcState>,
    session: Option<Extension<KeySession>>,
    request: Request,
) -> Response {
    let deadline = Deadline { received: Instant::now(), limit: state.request_timeout };

    // Read the body before taking a permit, so that slow clients cannot use them all up
    let body = Json::<Value>::from_request(request, &());
    let payload = match timeout(BODY_TIMEOUT.min(deadline.remaining()), body).await {
        Ok(Ok(Json(payload))) => payload,
        Ok(Err(e)) => return RequestFailure::Unreadable(e).into_answer(Arc::default()),
        Err(_) => return RequestFailure::BodyTimedOut.into_answer(Arc::default()),
    };

    let id = extract_request_id(&payload);
    let session = session.as_ref().map(|Extension(session)| session);
    match payload {
        payload if is_notification(&payload) => {
            if has_effect(&payload) {
                process_notification(&state, session, deadline, payload).await;
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Value::Array(items) => handle_batch_request(&state, session, deadline, items).await,
        payload => match process_request(&state, session, deadline, payload).await {
            Ok(response) => {
                let cache_status =
                    response.cache_status.as_ref().unwrap_or(&CacheStatus::Miss).to_string();
                answer(StatusCode::OK, cache_status, &response)
            }
            Err(e) => e.into_answer(id),
        },
    }
}

async fn handle_batch_request(
    state: &RpcState,
    session: Option<&KeySession>,
    deadline: Deadline,
    mut items: Vec<Value>,
) -> Response {
    let start_time = Instant::now();
    let batch_size = items.len();
    info!("Received batched RPC request with {} items", batch_size);

    if batch_size == 0 {
        return RequestFailure::Invalid("empty batch".to_string()).into_answer(Arc::default());
    }
    if batch_size > MAX_BATCH_ITEMS {
        let reason = format!("batch size {batch_size} exceeds maximum of {MAX_BATCH_ITEMS}");
        return RequestFailure::Invalid(reason).into_answer(Arc::default());
    }
    items.retain(|item| !is_notification(item) || has_effect(item));
    if items.is_empty() {
        return StatusCode::NO_CONTENT.into_response();
    }

    // The answers are kept as text, which needs much less memory than the parsed ones
    let size = AtomicUsize::new(0);
    let limit = state.max_batch_size;
    let size = &size;
    // Runs several requests concurrently and keeps their order
    let answers: Vec<_> = stream::iter(items)
        .map(|item| async move {
            if is_notification(&item) {
                process_notification(state, session, deadline, item).await;
                return None;
            }
            let id = extract_request_id(&item);
            let too_large = || {
                let error = RequestFailure::BatchTooLarge(limit).into_response(Arc::clone(&id));
                (false, serde_json::to_vec(&error).unwrap_or_default())
            };
            if size.load(Ordering::Relaxed) > limit {
                return Some(too_large());
            }
            let response = process_request(state, session, deadline, item)
                .await
                .unwrap_or_else(|e| e.into_response(Arc::clone(&id)));
            let is_cache_hit = matches!(
                response.cache_status,
                Some(CacheStatus::Full | CacheStatus::Partial | CacheStatus::Empty)
            );
            let answer = serde_json::to_vec(&response).unwrap_or_default();
            // It can have become too large while this request was running
            if size.fetch_add(answer.len(), Ordering::Relaxed) + answer.len() > limit {
                return Some(too_large());
            }
            Some((is_cache_hit, answer))
        })
        .buffered(state.batch_concurrency)
        .filter_map(|answer| async { answer })
        .collect()
        .await;

    let has_cache_hit = answers.iter().any(|(is_cache_hit, _)| *is_cache_hit);
    if size.load(Ordering::Relaxed) > limit {
        warn!(limit_mb = limit / 1024 / 1024, "the answers of a batch were too large");
    }

    #[allow(clippy::cast_possible_truncation)]
    let duration_ms = start_time.elapsed().as_millis() as u64;
    state
        .proxy_engine
        .get_metrics_collector()
        .record_batch_request(batch_size, duration_ms);

    let cache_status = if has_cache_hit { "PARTIAL" } else { "MISS" };
    if answers.is_empty() {
        return StatusCode::NO_CONTENT.into_response();
    }
    let mut body = Vec::with_capacity(answers.iter().map(|(_, answer)| answer.len() + 1).sum());
    for (index, (_, answer)) in answers.into_iter().enumerate() {
        body.push(if index == 0 { b'[' } else { b',' });
        body.extend(answer);
    }
    body.push(b']');
    let headers = [("x-cache-status", cache_status), ("content-type", "application/json")];
    (StatusCode::OK, headers, body).into_response()
}

#[allow(clippy::unused_async)]
pub async fn handle_metrics(State(proxy_engine): State<Arc<ProxyEngine>>) -> impl IntoResponse {
    let upstreams = proxy_engine.get_upstream_manager().get_all_upstreams();
    let names: Vec<&str> = upstreams.iter().map(|u| u.config().name.as_ref()).collect();
    let prometheus_metrics = proxy_engine.get_metrics_collector().get_prometheus_metrics_of(&names);

    (
        StatusCode::OK,
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        prometheus_metrics,
    )
}

pub async fn handle_health(State(proxy_engine): State<Arc<ProxyEngine>>) -> impl IntoResponse {
    let upstream_stats = proxy_engine.get_upstream_stats().await;
    let cache_stats = proxy_engine.get_cache_stats().await;

    let health_status = serde_json::json!({
        "status": if upstream_stats.healthy_upstreams > 0 { "healthy" } else { "unhealthy" },
        "upstreams": {
            "total": upstream_stats.total_upstreams,
            "healthy": upstream_stats.healthy_upstreams,
            "average_response_time_ms": upstream_stats.average_response_time_ms
        },
        "cache": {
            "block_entries": cache_stats.block_cache_entries,
            "transaction_entries": cache_stats.transaction_cache_entries,
            "logs_entries": cache_stats.logs_cache_entries
        },
        "timestamp": chrono::Utc::now().to_rfc3339()
    });

    (
        if upstream_stats.healthy_upstreams > 0 {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        [("content-type", "application/json")],
        serde_json::to_string(&health_status).unwrap_or_default(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use axum::{body::Body, extract::State, http::StatusCode};
    use prism_core::{
        cache::CacheManager,
        chain::ChainState,
        metrics::MetricsCollector,
        proxy::ProxyEngine,
        types::{JsonRpcRequest, UpstreamConfig, ALLOWED_METHODS},
    };
    use serde_json::Value;
    use std::sync::Arc;

    fn create_test_proxy_engine() -> Arc<ProxyEngine> {
        let cache_config = prism_core::cache::manager::CacheManagerConfig::default();
        let chain_state = Arc::new(ChainState::new());
        let cache_manager = Arc::new(
            CacheManager::new(&cache_config, chain_state.clone()).expect("valid test cache config"),
        );
        let upstream_manager = Arc::new(
            prism_core::upstream::UpstreamManagerBuilder::new()
                .chain_state(chain_state)
                .build()
                .expect("valid test upstream config"),
        );
        let metrics_collector = Arc::new(MetricsCollector::new().expect("valid test metrics"));
        let alert_manager = Arc::new(prism_core::alerts::AlertManager::new());

        Arc::new(ProxyEngine::new(
            cache_manager,
            upstream_manager,
            metrics_collector,
            alert_manager,
        ))
    }

    async fn post(proxy_engine: Arc<ProxyEngine>, body: &Value) -> Response {
        let request = Request::post("/")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let state = RpcState::new(proxy_engine, 10, Duration::from_secs(30));
        handle_rpc(State(state), None, request).await
    }

    async fn body_to_bytes(body: Body) -> Vec<u8> {
        use axum::body::to_bytes;
        to_bytes(body, usize::MAX).await.unwrap().to_vec()
    }

    async fn body_to_json(body: Body) -> Value {
        let bytes = body_to_bytes(body).await;
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn test_json_rpc_parsing() {
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_getBlockByNumber",
            "params": ["0x123"],
            "id": 1
        });

        let request: Result<JsonRpcRequest, _> = serde_json::from_value(payload);
        assert!(request.is_ok());

        let request = request.unwrap();
        assert_eq!(request.method, "eth_getBlockByNumber");
        assert_eq!(request.jsonrpc, "2.0");
    }

    #[tokio::test]
    async fn test_handle_rpc_invalid_request() {
        let proxy_engine = create_test_proxy_engine();

        // Invalid jsonrpc version (not "2.0")
        let request = serde_json::json!({
            "jsonrpc": "",
            "method": "eth_blockNumber",
            "id": 1
        });

        let response = post(proxy_engine, &request).await;
        let (parts, body) = response.into_response().into_parts();

        assert_eq!(parts.status, StatusCode::BAD_REQUEST);

        let cache_header =
            parts.headers.get("x-cache-status").and_then(|v| v.to_str().ok()).unwrap();
        assert_eq!(cache_header, "MISS");

        let body_json = body_to_json(body).await;
        assert!(body_json.get("error").is_some());

        let error_code = body_json["error"]["code"].as_i64().unwrap();
        assert_eq!(error_code, -32600);
    }

    #[tokio::test]
    async fn test_notifications_are_not_answered() {
        let notification = serde_json::json!({"jsonrpc": "2.0", "method": "eth_chainId"});
        for body in [notification.clone(), serde_json::json!([notification, notification])] {
            let response = post(create_test_proxy_engine(), &body).await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{body}");
            assert_eq!(body_to_bytes(response.into_body()).await, b"");
        }

        let unsupported = |id: Value| {
            let method = "eth_unsupportedMethod";
            serde_json::json!({"jsonrpc": "2.0", "method": method, "id": id})
        };
        let without_method = serde_json::json!({"jsonrpc": "2.0"});
        let batch = serde_json::json!([
            unsupported(1.into()),
            notification,
            without_method,
            unsupported(Value::Null)
        ]);
        let response = post(create_test_proxy_engine(), &batch).await;
        assert_eq!(response.status(), StatusCode::OK);
        let answers = body_to_json(response.into_body()).await;
        let answers: Vec<_> = answers
            .as_array()
            .unwrap()
            .iter()
            .map(|answer| (answer["id"].clone(), answer["error"]["code"].as_i64().unwrap()))
            .collect();
        assert_eq!(answers, [(1.into(), -32601), (Value::Null, -32600), (Value::Null, -32601)]);

        for invalid in [without_method, serde_json::json!({"method": "eth_chainId"})] {
            let response = post(create_test_proxy_engine(), &invalid).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{invalid}");
        }
    }

    #[tokio::test]
    async fn test_handle_rpc_method_not_supported() {
        let proxy_engine = create_test_proxy_engine();

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_unsupportedMethod",
            "id": 1
        });

        let response = post(proxy_engine, &request).await;
        let (parts, body) = response.into_response().into_parts();

        assert_eq!(parts.status, StatusCode::BAD_REQUEST);

        let cache_header =
            parts.headers.get("x-cache-status").and_then(|v| v.to_str().ok()).unwrap();
        assert_eq!(cache_header, "MISS");

        let body_json = body_to_json(body).await;
        let error_code = body_json["error"]["code"].as_i64().unwrap();
        assert_eq!(error_code, -32601);
    }

    #[tokio::test]
    async fn test_handle_rpc_cache_status_headers() {
        let proxy_engine = create_test_proxy_engine();

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_blockNumber",
            "id": 1
        });

        let response = post(proxy_engine, &request).await;
        let (parts, _) = response.into_response().into_parts();

        assert!(parts.headers.contains_key("x-cache-status"));
        let cache_header =
            parts.headers.get("x-cache-status").and_then(|v| v.to_str().ok()).unwrap();

        assert!(
            cache_header == "MISS" ||
                cache_header == "FULL" ||
                cache_header == "PARTIAL" ||
                cache_header == "EMPTY"
        );
    }

    #[tokio::test]
    async fn test_handle_metrics_returns_ok() {
        let proxy_engine = create_test_proxy_engine();

        let response = handle_metrics(State(proxy_engine)).await;
        let (parts, _) = response.into_response().into_parts();

        assert_eq!(parts.status, StatusCode::OK);

        let content_type = parts.headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap();
        assert_eq!(content_type, "text/plain; version=0.0.4; charset=utf-8");
    }

    #[tokio::test]
    async fn test_metrics_do_not_show_the_state_of_removed_upstreams() {
        let proxy_engine = create_test_proxy_engine();
        let manager = proxy_engine.get_upstream_manager();
        for name in ["metrics-kept", "metrics-removed"] {
            manager.add_upstream(UpstreamConfig {
                name: Arc::from(name),
                url: "http://127.0.0.1:1".to_string(),
                ..UpstreamConfig::default()
            });
            let metrics = proxy_engine.get_metrics_collector();
            metrics.record_upstream_health(name, true);
            metrics.record_request("eth_chainId", name, true, 5).await;
        }
        let lines_of = |name: &'static str| {
            let proxy_engine = Arc::clone(&proxy_engine);
            async move {
                let body = handle_metrics(State(proxy_engine)).await.into_response().into_body();
                let output = String::from_utf8(body_to_bytes(body).await).unwrap();
                let label = format!("upstream=\"{name}\"");
                let has = |metric: &str| {
                    output.lines().any(|line| line.starts_with(metric) && line.contains(&label))
                };
                (has("rpc_upstream_health"), has("rpc_requests_total"))
            }
        };
        assert_eq!(lines_of("metrics-removed").await, (true, true));

        manager.remove_upstream("metrics-removed");
        // The counters stay, because they still count for rates and totals
        assert_eq!(lines_of("metrics-removed").await, (false, true));
        assert_eq!(lines_of("metrics-kept").await, (true, true));
    }

    #[tokio::test]
    async fn test_handle_metrics_prometheus_format() {
        let proxy_engine = create_test_proxy_engine();

        let response = handle_metrics(State(proxy_engine)).await;
        let (parts, body) = response.into_response().into_parts();

        assert_eq!(parts.status, StatusCode::OK);

        let body_bytes = body_to_bytes(body).await;
        let body_str = String::from_utf8(body_bytes).unwrap();

        let _ = body_str;
    }

    #[tokio::test]
    async fn test_handle_health_no_upstreams() {
        let proxy_engine = create_test_proxy_engine();

        let response = handle_health(State(proxy_engine)).await;
        let (parts, body) = response.into_response().into_parts();

        assert_eq!(parts.status, StatusCode::SERVICE_UNAVAILABLE);

        let content_type = parts.headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap();
        assert_eq!(content_type, "application/json");

        let body_bytes = body_to_bytes(body).await;
        let body_str = String::from_utf8(body_bytes).unwrap();
        let health_json: Value = serde_json::from_str(&body_str).unwrap();

        assert_eq!(health_json["status"], "unhealthy");
        assert_eq!(health_json["upstreams"]["healthy"], 0);
        assert!(health_json.get("timestamp").is_some());
    }

    #[tokio::test]
    async fn test_handle_health_response_structure() {
        let proxy_engine = create_test_proxy_engine();

        let response = handle_health(State(proxy_engine)).await;
        let (_, body) = response.into_response().into_parts();

        let health_json = body_to_json(body).await;

        assert!(health_json.get("status").is_some());
        assert!(health_json.get("upstreams").is_some());
        assert!(health_json.get("cache").is_some());
        assert!(health_json.get("timestamp").is_some());

        let upstreams = &health_json["upstreams"];
        assert!(upstreams.get("total").is_some());
        assert!(upstreams.get("healthy").is_some());
        assert!(upstreams.get("average_response_time_ms").is_some());

        let cache = &health_json["cache"];
        assert!(cache.get("block_entries").is_some());
        assert!(cache.get("transaction_entries").is_some());
        assert!(cache.get("logs_entries").is_some());
    }

    #[tokio::test]
    async fn test_handle_rpc_batched_multiple_requests() {
        let proxy_engine = create_test_proxy_engine();

        let batch = serde_json::json!([
            {
                "jsonrpc": "2.0",
                "method": "eth_blockNumber",
                "params": [],
                "id": 1
            },
            {
                "jsonrpc": "2.0",
                "method": "eth_chainId",
                "params": [],
                "id": 2
            }
        ]);

        let response = post(proxy_engine, &batch).await;
        let (parts, body) = response.into_response().into_parts();

        assert_eq!(parts.status, StatusCode::OK);

        assert!(parts.headers.contains_key("x-cache-status"));

        let responses: Vec<Value> = body_to_json(body).await.as_array().unwrap().clone();
        assert_eq!(responses.len(), 2);
    }

    #[tokio::test]
    async fn test_handle_rpc_batched_preserves_request_ids() {
        let proxy_engine = create_test_proxy_engine();

        let batch = serde_json::json!([
            {
                "jsonrpc": "2.0",
                "method": "eth_blockNumber",
                "params": [],
                "id": 42
            },
            {
                "jsonrpc": "2.0",
                "method": "eth_chainId",
                "params": [],
                "id": "test-id"
            }
        ]);

        let response = post(proxy_engine, &batch).await;
        let (_, body) = response.into_response().into_parts();

        let responses: Vec<Value> = body_to_json(body).await.as_array().unwrap().clone();

        assert!(responses.iter().any(|r| r["id"] == 42 || r["id"] == "test-id"));
    }

    #[tokio::test]
    async fn test_handle_rpc_batched_invalid_request_in_batch() {
        let proxy_engine = create_test_proxy_engine();

        let batch = serde_json::json!([
            {
                "jsonrpc": "2.0",
                "method": "eth_blockNumber",
                "params": [],
                "id": 1
            },
            {
                "invalid": "request",
                "id": 2
            }
        ]);

        let response = post(proxy_engine, &batch).await;
        let (parts, body) = response.into_response().into_parts();

        assert_eq!(parts.status, StatusCode::OK);

        let responses: Vec<Value> = body_to_json(body).await.as_array().unwrap().clone();
        assert_eq!(responses.len(), 2);

        let second_response = &responses[1];
        assert!(second_response.get("error").is_some());
        assert_eq!(second_response["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn test_handle_rpc_batched_cache_status_aggregation() {
        let proxy_engine = create_test_proxy_engine();

        let batch = serde_json::json!([{
            "jsonrpc": "2.0",
            "method": "eth_blockNumber",
            "params": [],
            "id": 1
        }]);

        let response = post(proxy_engine, &batch).await;
        let (parts, _) = response.into_response().into_parts();

        let cache_header =
            parts.headers.get("x-cache-status").and_then(|v| v.to_str().ok()).unwrap();

        assert!(cache_header == "MISS" || cache_header == "PARTIAL");
    }

    #[tokio::test]
    async fn test_error_codes_tell_what_is_wrong() {
        let engine = create_test_proxy_engine();
        let call = |method: &str, params: Value| serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
        let five_topics = serde_json::json!([{"topics": [null, null, null, null, null]}]);
        let reversed = serde_json::json!([{"fromBlock": "0x2", "toBlock": "0x1"}]);
        let cases = [
            (call("eth_sendTransaction", Value::Null), -32601),
            (call("rpc.discover", Value::Null), -32601),
            (call("eth_getLogs", five_topics), -32602),
            (call("eth_getLogs", reversed), -32602),
            (call("eth_getBlockByNumber", serde_json::json!(["first"])), -32602),
            (call("eth_getBlockByHash", Value::Null), -32602),
            (call("eth_getTransactionByHash", serde_json::json!(["\u{20ac}"])), -32602),
            (serde_json::json!({"jsonrpc": "2.0", "id": 7}), -32600),
            (serde_json::json!({"id": 7, "method": "eth_chainId"}), -32600),
            // There is no provider in this test
            (call("eth_chainId", Value::Null), -32603),
        ];

        for (request, code) in &cases {
            let (parts, body) = post(engine.clone(), request).await.into_parts();
            // Load balancers try another server for these
            let is_outage = *code == -32603;
            let status = if is_outage {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_REQUEST
            };
            assert_eq!(parts.status, status, "{request}");
            let answer = body_to_json(body).await;
            assert_eq!(answer["error"]["code"], *code, "{request}");
            assert_eq!(answer["id"], 7, "{request}");
        }

        let batch = cases.iter().map(|(request, _)| request.clone()).collect();
        let answers = body_to_json(post(engine, &Value::Array(batch)).await.into_body()).await;
        let codes = answers.as_array().unwrap().iter().map(|answer| &answer["error"]["code"]);
        assert!(codes.eq(cases.iter().map(|(_, code)| code)), "{answers}");
    }

    /// A provider that answers after 20 ms, and an engine that sends it at most `limit` requests
    /// at the same time.
    async fn slow_provider(limit: usize) -> Arc<ProxyEngine> {
        let app = axum::Router::new().route(
            "/",
            axum::routing::post(|Json(request): Json<Value>| async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                // As some providers do with ids that they do not support
                if request["id"] != 1 {
                    let error = serde_json::json!({"code": -32700, "message": "Parse error"});
                    return Json(serde_json::json!({"jsonrpc": "2.0", "id": null, "error": error}));
                }
                let result = &request["params"][0];
                Json(serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let chain_state = Arc::new(ChainState::new());
        let cache_config = prism_core::cache::manager::CacheManagerConfig::default();
        let cache = CacheManager::new(&cache_config, chain_state.clone()).unwrap();
        let upstreams = prism_core::upstream::UpstreamManagerBuilder::new()
            .chain_state(chain_state)
            .concurrency_limit(limit)
            .build()
            .unwrap();
        upstreams.add_upstream(UpstreamConfig { url, ..UpstreamConfig::default() });
        Arc::new(ProxyEngine::new(
            Arc::new(cache),
            Arc::new(upstreams),
            Arc::new(MetricsCollector::new().unwrap()),
            Arc::new(prism_core::alerts::AlertManager::new()),
        ))
    }

    fn balance_request(address: &str, id: &Value) -> Value {
        let params = serde_json::json!([address, "latest"]);
        serde_json::json!({"jsonrpc": "2.0", "method": "eth_getBalance", "params": params, "id": id})
    }

    #[tokio::test]
    async fn test_ids_of_clients_do_not_reach_the_provider() {
        let engine = slow_provider(4).await;
        for id in [serde_json::json!(1.5), (-1).into(), "a".into(), Value::Null, 7.into()] {
            let response = post(engine.clone(), &balance_request("0xaa", &id)).await;
            let answer = body_to_json(response.into_body()).await;
            assert_eq!((&answer["id"], &answer["result"]), (&id, &"0xaa".into()));
        }
        assert_eq!(engine.get_upstream_manager().get_all_upstreams()[0].failed_requests(), 0);
        for id in [serde_json::json!([1]), serde_json::json!({}), true.into()] {
            let response = post(engine.clone(), &balance_request("0xaa", &id)).await;
            assert_eq!(body_to_json(response.into_body()).await["error"]["code"], -32600);
        }
    }

    #[tokio::test]
    async fn test_the_answers_of_a_batch_have_a_limit() {
        const COUNT: usize = 40;
        let engine = slow_provider(100).await;
        let state = RpcState::new(engine.clone(), 4, Duration::from_secs(30));
        let address = "a".repeat(1000);
        let batch = (0..COUNT).map(|id| balance_request(&address, &id.into())).collect();
        let deadline = Deadline { received: Instant::now(), limit: Duration::from_secs(30) };
        let state = state.with_max_batch_size(10_000);
        let response = handle_batch_request(&state, None, deadline, batch).await;
        assert_eq!(response.headers()["content-type"], "application/json");
        let answers = body_to_json(response.into_body()).await;
        let answers = answers.as_array().unwrap();
        assert!((0..COUNT).eq(answers
            .iter()
            .map(|answer| { usize::try_from(answer["id"].as_u64().unwrap()).unwrap() })));
        assert_eq!(answers.iter().filter(|answer| answer["result"].is_string()).count(), 9);
        assert_eq!(answers[COUNT - 1]["error"]["code"], -32602);
        // The rest was not even requested
        let http_client = engine.get_upstream_manager().get_http_client();
        let name = engine.get_upstream_manager().get_all_upstreams()[0].config().name.clone();
        assert!(http_client.calls().of_upstream(&name).client < 15);
    }

    #[tokio::test]
    async fn test_transactions_without_an_id_are_sent() {
        let transaction = serde_json::json!({
            "jsonrpc": "2.0", "method": "eth_sendRawTransaction", "params": ["0x02c0"]
        });
        for body in [transaction.clone(), serde_json::json!([transaction])] {
            let engine = slow_provider(4).await;
            let response = post(engine.clone(), &body).await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            let http_client = engine.get_upstream_manager().get_http_client();
            let name = engine.get_upstream_manager().get_all_upstreams()[0].config().name.clone();
            assert!(http_client.calls().of_upstream(&name).client > 0, "{body}");
        }
    }

    #[tokio::test]
    async fn test_batch_larger_than_the_concurrency_limit_is_answered() {
        const LIMIT: usize = 4;

        let state = RpcState::new(slow_provider(LIMIT).await, LIMIT, Duration::from_secs(60));
        let balance = |i: usize| {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": i,
                "method": "eth_getBalance",
                "params": [format!("0x{i:040x}"), "latest"]
            })
        };
        let send = |body: Value| {
            let request = Request::post("/")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            handle_rpc(State(state.clone()), None, request)
        };

        let batch = tokio::spawn(send((0..200).map(balance).collect()));
        while state.permits.available_permits() == LIMIT {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let other = body_to_json(send(balance(1000)).await.into_body()).await;
        assert!(other["error"].is_null(), "{other}");
        assert!(!batch.is_finished(), "other clients do not wait for the whole batch");

        let answers = body_to_json(batch.await.unwrap().into_body()).await;
        let answers = answers.as_array().unwrap();
        assert_eq!(answers.len(), 200);
        for (i, answer) in answers.iter().enumerate() {
            assert_eq!(answer["id"], i);
            assert_eq!(answer["result"], format!("0x{i:040x}"), "{answer}");
        }
    }

    #[tokio::test]
    async fn test_empty_batch_is_one_invalid_request() {
        let response = post(create_test_proxy_engine(), &serde_json::json!([])).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let answer = body_to_json(response.into_body()).await;
        assert_eq!(answer["error"]["code"], -32600);
        assert_eq!(answer["id"], Value::Null);
    }

    #[tokio::test]
    async fn test_unreadable_bodies_get_json_rpc_errors() {
        for (content_type, body, status, code) in [
            ("application/json", "{", StatusCode::BAD_REQUEST, -32700),
            ("application/json", "", StatusCode::BAD_REQUEST, -32700),
            ("text/plain", "{}", StatusCode::UNSUPPORTED_MEDIA_TYPE, -32600),
        ] {
            let request = Request::post("/").header("content-type", content_type);
            let state = RpcState::new(create_test_proxy_engine(), 10, Duration::from_secs(30));
            let response =
                handle_rpc(State(state), None, request.body(Body::from(body)).unwrap()).await;
            assert_eq!(response.status(), status, "{body:?}");
            let answer = body_to_json(response.into_body()).await;
            assert_eq!(answer["error"]["code"], code, "{answer}");
        }
    }

    /// A request whose body never arrives.
    fn stuck_request() -> Request {
        Request::post("/")
            .header("content-type", "application/json")
            .body(Body::from_stream(futures::stream::pending::<Result<Vec<u8>, std::io::Error>>()))
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn test_slow_clients_do_not_block_others() {
        let state = RpcState::new(create_test_proxy_engine(), 1, Duration::from_secs(60));
        let stuck: Vec<_> = (0..5)
            .map(|_| tokio::spawn(handle_rpc(State(state.clone()), None, stuck_request())))
            .collect();
        tokio::task::yield_now().await;

        let request = Request::post("/")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":7,"method":"eth_sendTransaction"}"#))
            .unwrap();
        let answer = timeout(Duration::from_secs(1), handle_rpc(State(state), None, request)).await;
        assert!(answer.is_ok(), "requests without a body block other requests");

        for request in stuck {
            let response = timeout(BODY_TIMEOUT * 2, request).await.unwrap().unwrap();
            assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        }
    }

    #[tokio::test]
    async fn test_request_timeout_keeps_finished_answers_of_a_batch() {
        // Accepts connections, but never answers
        let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let engine = create_test_proxy_engine();
        engine.get_upstream_manager().add_upstream(UpstreamConfig {
            url: format!("http://{}/", provider.local_addr().unwrap()),
            ..UpstreamConfig::default()
        });
        let batch = serde_json::json!([
            {"jsonrpc": "2.0", "id": 1, "method": "eth_chainId"},
            {"jsonrpc": "2.0", "id": 2, "method": "eth_sendTransaction"}
        ]);

        let request = Request::post("/")
            .header("content-type", "application/json")
            .body(Body::from(batch.to_string()))
            .unwrap();
        let state = RpcState::new(engine, 10, Duration::from_millis(300));
        let response = timeout(Duration::from_secs(3), handle_rpc(State(state), None, request))
            .await
            .expect("the request timeout applies");

        assert_eq!(response.status(), StatusCode::OK);
        let answers = body_to_json(response.into_body()).await;
        assert_eq!(answers[0]["error"]["code"], -32002);
        assert_eq!(answers[0]["id"], 1);
        assert_eq!(answers[1]["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn test_requests_that_time_out_are_counted() {
        let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let engine = create_test_proxy_engine();
        engine.get_upstream_manager().add_upstream(UpstreamConfig {
            url: format!("http://{}/", provider.local_addr().unwrap()),
            ..UpstreamConfig::default()
        });
        let request = Request::post("/")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":7,"method":"eth_chainId"}"#))
            .unwrap();
        let state = RpcState::new(engine.clone(), 10, Duration::from_millis(300));

        let response = handle_rpc(State(state), None, request).await;

        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let summary = engine.get_metrics_collector().get_metrics_summary().await;
        assert_eq!((summary.total_requests, summary.failed_requests), (1, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn test_waiting_for_other_requests_ends_after_the_request_timeout() {
        let engine = create_test_proxy_engine();
        let state = RpcState::new(engine.clone(), 1, Duration::from_secs(5));
        let _running = state.permits.clone().try_acquire_owned().unwrap();
        let request = Request::post("/")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":7,"method":"eth_chainId"}"#))
            .unwrap();

        let response =
            timeout(Duration::from_secs(6), handle_rpc(State(state.clone()), None, request))
                .await
                .expect("the request timeout applies");
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let answer = body_to_json(response.into_body()).await;
        assert_eq!(answer["error"]["code"], -32002);
        assert_eq!(answer["id"], 7);
        let totals = engine.get_metrics_collector().request_totals();
        assert_eq!((totals.requests, totals.failed, totals.latency_ms), (1, 1, 5000));

        // Invalid requests are not counted if they are processed either
        let invalid = Request::post("/")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":7,"method":"unknown"}"#))
            .unwrap();
        let response = handle_rpc(State(state), None, invalid).await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(engine.get_metrics_collector().request_totals(), totals);
    }

    #[tokio::test]
    async fn test_handle_rpc_batch_size_limit() {
        // Unsupported methods, so that no item needs an upstream.
        let batch = |size: usize| {
            let item = serde_json::json!({"jsonrpc": "2.0", "method": "unsupported", "id": 1});
            Value::Array(vec![item; size])
        };
        let proxy_engine = create_test_proxy_engine();

        let response = post(Arc::clone(&proxy_engine), &batch(MAX_BATCH_ITEMS)).await;
        let (parts, body) = response.into_response().into_parts();
        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(body_to_json(body).await.as_array().map(Vec::len), Some(MAX_BATCH_ITEMS));

        let response = post(proxy_engine, &batch(MAX_BATCH_ITEMS + 1)).await;
        let (parts, body) = response.into_response().into_parts();
        assert_eq!(parts.status, StatusCode::BAD_REQUEST);
        assert_eq!(parts.headers.get("x-cache-status").unwrap(), "MISS");
        let error = body_to_json(body).await;
        assert_eq!(error["error"]["code"], -32600);
        assert_eq!(
            error["error"]["message"],
            "Invalid request: batch size 1001 exceeds maximum of 1000"
        );
        assert_eq!(error["id"], Value::Null);
    }

    #[tokio::test]
    async fn test_error_response_json_structure() {
        let proxy_engine = create_test_proxy_engine();

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "invalid_method",
            "id": 123
        });

        let response = post(proxy_engine, &request).await;
        let (_, body) = response.into_response().into_parts();

        let body_json = body_to_json(body).await;

        assert_eq!(body_json["jsonrpc"], "2.0");
        assert!(body_json.get("result").is_none());
        assert!(body_json["error"].is_object());
        assert_eq!(body_json["id"], 123);

        let error = &body_json["error"];
        assert!(error.get("code").is_some());
        assert!(error.get("message").is_some());
    }

    #[tokio::test]
    async fn test_all_allowed_methods_are_valid() {
        for method in ALLOWED_METHODS {
            assert!(
                prism_core::types::is_method_allowed(method),
                "Method {method} should be allowed"
            );
        }
    }
}
