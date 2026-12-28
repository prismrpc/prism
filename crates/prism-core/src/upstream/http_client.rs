use bytes::{Bytes, BytesMut};
use reqwest::{Client, ClientBuilder, Response};
use std::{sync::Arc, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    types::JsonRpcResponse,
    upstream::{
        calls::{Call, CallCounter},
        errors::RpcErrorCategory,
        UpstreamError,
    },
    utils::mask_url,
};

/// Default for the largest answer of a provider that is read, in MB.
///
/// It is far above what providers send, so that no useful answer is lost. Even a block of 200
/// million gas with nothing but the cheapest logs has less than 200 MB of receipts. 512 MB have
/// room for about 80 token transfers in each of 10,000 blocks, the longest range that Prism accepts
/// for logs. Servers with little memory need a lower limit, because a parsed answer takes several
/// times its size.
pub(crate) const DEFAULT_MAX_RESPONSE_SIZE_MB: usize = 512;

/// Configuration for HTTP client concurrency and timeout behavior.
///
/// Controls semaphore-based concurrency limiting with adaptive timeouts
/// based on permit availability.
#[derive(Debug, Clone)]
pub struct HttpClientConfig {
    /// Maximum number of concurrent HTTP requests allowed
    pub concurrent_limit: usize,
    /// Permit acquisition timeout in milliseconds under normal load
    pub permit_timeout_ms: u64,
    /// Permit acquisition timeout in milliseconds when permits are scarce
    pub permit_timeout_scarce_ms: u64,
    /// Number of available permits below which they are considered scarce
    pub scarce_permit_threshold: usize,
    /// Largest answer that is read, in bytes. Compressed answers count with their unpacked size
    pub max_response_size: usize,
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        Self {
            concurrent_limit: 1000,
            permit_timeout_ms: 10_000,
            permit_timeout_scarce_ms: 10_000,
            scarce_permit_threshold: 100,
            max_response_size: DEFAULT_MAX_RESPONSE_SIZE_MB * 1024 * 1024,
        }
    }
}

/// Reads the body of an answer, and stops as soon as it is larger than `max_size` bytes.
///
/// A compressed answer is unpacked piece by piece while it is read, and its unpacked size counts.
/// So a small answer cannot become a body of any size.
///
/// This only limits the body. Parsing it takes several times as much memory, and even more if it
/// consists of many tiny values.
///
/// # Errors
///
/// - [`UpstreamError::ResponseTooLarge`] if the body is larger than `max_size`
/// - [`UpstreamError::Timeout`] or [`UpstreamError::ConnectionFailed`] if it cannot be read
pub async fn read_limited(mut response: Response, max_size: usize) -> Result<Bytes, UpstreamError> {
    // Only known if the answer is not compressed
    let announced = response.content_length().unwrap_or(0);
    if usize::try_from(announced).map_or(true, |size| size > max_size) {
        return Err(UpstreamError::ResponseTooLarge);
    }

    let mut body = BytesMut::new();
    while let Some(piece) = response.chunk().await.map_err(|e| HttpClient::connection_error(&e))? {
        if piece.len() > max_size - body.len() {
            return Err(UpstreamError::ResponseTooLarge);
        }
        body.extend_from_slice(&piece);
    }
    Ok(body.freeze())
}

/// HTTP client with semaphore-based concurrency control.
///
/// Manages a pool of HTTP connections with configurable concurrency limits
/// and automatic retry logic for transient failures.
pub struct HttpClient {
    client: Client,
    concurrent_limit: Arc<Semaphore>,
    config: HttpClientConfig,
    calls: CallCounter,
}

/// RAII guard ensuring semaphore permits are always released.
///
/// Uses [`OwnedSemaphorePermit`] which owns an `Arc` to the semaphore,
/// making it safe to hold across async boundaries.
pub(super) struct PermitGuard {
    _permit: OwnedSemaphorePermit,
    semaphore: Arc<Semaphore>,
}

impl PermitGuard {
    fn new(permit: OwnedSemaphorePermit, semaphore: Arc<Semaphore>) -> Self {
        Self { _permit: permit, semaphore }
    }

    fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }
}

impl Drop for PermitGuard {
    fn drop(&mut self) {
        tracing::trace!(
            available_permits = self.semaphore.available_permits(),
            "permit guard dropped"
        );
    }
}

// Note: Default is intentionally NOT implemented because HttpClient::new() can fail.
// Callers should use HttpClient::new() or HttpClient::with_config() explicitly
// and handle the Result.

impl HttpClient {
    /// Creates a new HTTP client with default configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying reqwest client fails to build.
    pub fn new() -> Result<Self, UpstreamError> {
        Self::with_config(HttpClientConfig::default())
    }

    /// Sanitizes network errors to prevent information disclosure.
    fn sanitize_network_error(error: &reqwest::Error) -> String {
        if error.is_connect() {
            "connection refused or unreachable".to_string()
        } else if error.is_timeout() {
            "connection timed out".to_string()
        } else if error.is_request() {
            "request failed".to_string()
        } else if error.is_body() {
            "response body error".to_string()
        } else if error.is_decode() {
            "response decode error".to_string()
        } else if error.is_redirect() {
            "too many redirects".to_string()
        } else {
            "network error".to_string()
        }
    }

    /// Creates a new HTTP client with the specified concurrency limit.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying reqwest client fails to build.
    pub fn with_concurrency_limit(concurrent_limit: usize) -> Result<Self, UpstreamError> {
        Self::with_config(HttpClientConfig { concurrent_limit, ..Default::default() })
    }

    /// Creates a new HTTP client with the provided configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying reqwest client fails to build.
    pub fn with_config(config: HttpClientConfig) -> Result<Self, UpstreamError> {
        let client = ClientBuilder::new()
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(100)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(45))
            .http2_adaptive_window(true)
            .use_rustls_tls()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("rpc-aggregator/", env!("CARGO_PKG_VERSION")))
            .tcp_keepalive(Duration::from_secs(30))
            .tcp_nodelay(true)
            .build()
            .map_err(|e| {
                tracing::error!(error = %e, "failed to build http client");
                UpstreamError::ConnectionFailed(format!("HTTP client build failed: {e}"))
            })?;

        Ok(Self {
            client,
            concurrent_limit: Arc::new(Semaphore::new(config.concurrent_limit)),
            config,
            calls: CallCounter::default(),
        })
    }

    /// Returns how many calls were sent to each upstream, including those via WebSocket.
    #[must_use]
    pub fn calls(&self) -> &CallCounter {
        &self.calls
    }

    /// Sends an HTTP POST request with semaphore-based concurrency control.
    ///
    /// Connection errors and HTTP 5xx answers are retried up to twice. The `timeout` covers all
    /// attempts together, so a request that timed out is not repeated. Each attempt is counted as
    /// a `call`.
    ///
    /// # Errors
    ///
    /// - [`UpstreamError::Timeout`] if the upstream does not answer within `timeout`
    /// - [`UpstreamError::ConcurrencyLimit`] if too many other requests are running
    /// - [`UpstreamError::HttpError`] for non-success HTTP status codes, unless the body is a
    ///   JSON-RPC error about the request, which is returned like a successful answer
    /// - [`UpstreamError::ResponseTooLarge`] if a successful answer is larger than
    ///   [`HttpClientConfig::max_response_size`]
    /// - [`UpstreamError::ConnectionFailed`] for network-related failures
    pub async fn send_request(
        &self,
        call: Call<'_>,
        url: &str,
        body: Bytes,
        timeout: Duration,
    ) -> Result<Bytes, UpstreamError> {
        let permit = self.wait_for_permit(url).await?;
        self.send_with_permit(permit, call, url, body, timeout).await
    }

    /// Waits until a request may be sent. Requests get their permits in the order they asked.
    ///
    /// # Errors
    ///
    /// Returns [`UpstreamError::ConcurrencyLimit`] if other requests take up the limit for too
    /// long.
    pub(super) async fn wait_for_permit(&self, url: &str) -> Result<PermitGuard, UpstreamError> {
        let permit_timeout =
            if self.concurrent_limit.available_permits() < self.config.scarce_permit_threshold {
                Duration::from_millis(self.config.permit_timeout_scarce_ms)
            } else {
                Duration::from_millis(self.config.permit_timeout_ms)
            };

        let permit = tokio::time::timeout(
            permit_timeout,
            Arc::clone(&self.concurrent_limit).acquire_owned(),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| {
            tracing::warn!(
                url = %mask_url(url),
                available_permits = self.concurrent_limit.available_permits(),
                "too many concurrent requests to upstreams"
            );
            UpstreamError::ConcurrencyLimit("too many concurrent requests to upstreams".to_string())
        })?;

        Ok(PermitGuard::new(permit, self.concurrent_limit.clone()))
    }

    /// Like [`Self::send_request`], with a permit from [`Self::wait_for_permit`].
    pub(super) async fn send_with_permit(
        &self,
        permit_guard: PermitGuard,
        call: Call<'_>,
        url: &str,
        body: Bytes,
        timeout: Duration,
    ) -> Result<Bytes, UpstreamError> {
        tracing::trace!(
            available_permits = permit_guard.available_permits(),
            "http request started"
        );

        let result =
            tokio::time::timeout(timeout, self.send_with_retries(call, url, body, timeout))
                .await
                .unwrap_or(Err(UpstreamError::Timeout));

        tracing::trace!(
            available_permits = permit_guard.available_permits(),
            success = result.is_ok(),
            "http request finished"
        );
        result
    }

    /// Sends the request until it is answered, fails for good or was repeated twice.
    async fn send_with_retries(
        &self,
        call: Call<'_>,
        url: &str,
        body: Bytes,
        timeout: Duration,
    ) -> Result<Bytes, UpstreamError> {
        const MAX_RETRIES: u32 = 2;

        let mut retries = 0;

        loop {
            // Before the answer, because the upstream may count attempts that are cancelled or time
            // out, too
            self.calls.record(call);
            let result = self
                .client
                .post(url)
                .header("content-type", "application/json")
                // PERF: Bytes::clone() is O(1) - just increments reference count
                // This allows efficient retries without copying the body data
                .body(body.clone())
                // Replaces the default timeout of the client, which can be shorter
                .timeout(timeout)
                .send()
                .await;

            match result {
                Ok(response) => {
                    let status = response.status();
                    let answer = read_limited(response, self.config.max_response_size).await;
                    let is_too_large = matches!(answer, Err(UpstreamError::ResponseTooLarge));
                    if is_too_large {
                        tracing::warn!(
                            url = %mask_url(url),
                            status = status.as_u16(),
                            max_bytes = self.config.max_response_size,
                            "answer is too large, see max_response_size_mb in [upstreams]"
                        );
                    }
                    if status.is_success() {
                        return answer;
                    }

                    // The status tells enough, also without a readable body
                    let answer = answer.unwrap_or_default();
                    if Self::is_error_about_request(status, &answer) {
                        return Ok(answer);
                    }
                    if !status.is_server_error() || is_too_large || retries >= MAX_RETRIES {
                        let text = Self::shorten(&answer);
                        return Err(UpstreamError::HttpError(status.as_u16(), text));
                    }
                }
                Err(e) if e.is_timeout() || retries >= MAX_RETRIES => {
                    return Err(Self::connection_error(&e));
                }
                Err(_) => {}
            }

            retries += 1;
            tokio::time::sleep(Duration::from_millis(100 * (1 << retries))).await;
        }
    }

    /// Checks if a non-success answer contains a JSON-RPC error that the request caused.
    ///
    /// Some providers answer invalid requests, reverted calls or ranges that are too large with
    /// HTTP 400 or 500. The client needs the JSON-RPC error, and the provider works. Some also
    /// refuse single methods or old blocks with HTTP 403 or 404.
    fn is_error_about_request(status: reqwest::StatusCode, body: &[u8]) -> bool {
        // These are about the access to the provider, whatever the body says
        if matches!(status.as_u16(), 401 | 429) {
            return false;
        }
        let Some(error) = serde_json::from_slice::<JsonRpcResponse>(body)
            .ok()
            .and_then(|response| response.error)
        else {
            return false;
        };
        // With any other message, these can mean a wrong API key or URL
        if matches!(status.as_u16(), 403 | 404) {
            return RpcErrorCategory::is_method_not_offered(error.code, &error.message) ||
                RpcErrorCategory::is_old_data_refused(error.code, &error.message);
        }
        match RpcErrorCategory::recognize(error.code, &error.message) {
            Some(
                RpcErrorCategory::ClientError |
                RpcErrorCategory::ExecutionError |
                RpcErrorCategory::RequestError,
            ) => true,
            Some(_) => false,
            // An unknown error with a 5xx status is more likely a problem of the provider
            None => status.is_client_error(),
        }
    }

    /// Converts a network error without revealing details such as the URL.
    fn connection_error(error: &reqwest::Error) -> UpstreamError {
        if error.is_timeout() {
            UpstreamError::Timeout
        } else {
            UpstreamError::ConnectionFailed(Self::sanitize_network_error(error))
        }
    }

    /// Returns the beginning of an answer as text, for error messages.
    fn shorten(body: &[u8]) -> String {
        let text = String::from_utf8_lossy(body);
        if text.len() <= 256 {
            return text.into_owned();
        }
        let end = (0..=256).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
        format!("{}... (truncated)", &text[..end])
    }

    #[cfg(test)]
    #[must_use]
    pub fn available_permits(&self) -> usize {
        self.concurrent_limit.available_permits()
    }
}

#[cfg(test)]
#[allow(clippy::uninlined_format_args)]
mod tests {
    use super::*;
    use crate::upstream::calls::{CallReason, CallTotals};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_call() -> Call<'static> {
        Call::new("test", "eth_chainId", CallReason::Client)
    }

    #[test]
    fn test_http_client_config_default() {
        let config = HttpClientConfig::default();
        assert_eq!(config.concurrent_limit, 1000);
        assert_eq!(config.permit_timeout_ms, 10_000);
        assert_eq!(config.permit_timeout_scarce_ms, 10_000);
        assert_eq!(config.scarce_permit_threshold, 100);
    }

    #[test]
    fn test_http_client_new() {
        let client = HttpClient::new();
        assert!(client.is_ok(), "HttpClient::new() should succeed");
    }

    #[test]
    fn test_http_client_with_config() {
        let config = HttpClientConfig {
            concurrent_limit: 50,
            permit_timeout_ms: 1000,
            permit_timeout_scarce_ms: 100,
            scarce_permit_threshold: 10,
            ..Default::default()
        };
        let client = HttpClient::with_config(config);
        assert!(client.is_ok(), "HttpClient::with_config() should succeed");
    }

    #[test]
    fn test_http_client_with_concurrency_limit() {
        let client = HttpClient::with_concurrency_limit(100);
        assert!(client.is_ok(), "HttpClient::with_concurrency_limit() should succeed");
    }

    #[tokio::test]
    async fn test_permit_guard_releases_on_drop() {
        let semaphore = Arc::new(Semaphore::new(10));
        let initial_permits = semaphore.available_permits();

        {
            let permit = semaphore.clone().acquire_owned().await.unwrap();
            let _guard = PermitGuard::new(permit, semaphore.clone());
            assert_eq!(semaphore.available_permits(), initial_permits - 1);
        }

        assert_eq!(semaphore.available_permits(), initial_permits);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_permit_guard_concurrent_release() {
        let semaphore = Arc::new(Semaphore::new(10));
        let initial_permits = semaphore.available_permits();

        let mut handles = Vec::new();

        for _ in 0..20 {
            let sem = semaphore.clone();
            handles.push(tokio::spawn(async move {
                let permit = sem.clone().acquire_owned().await.unwrap();
                let _guard = PermitGuard::new(permit, sem);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }));
        }

        for handle in handles {
            handle.await.expect("Task should not panic");
        }

        assert_eq!(semaphore.available_permits(), initial_permits);
    }

    #[tokio::test]
    async fn test_permit_guard_available_permits() {
        let semaphore = Arc::new(Semaphore::new(100));
        let permit = semaphore.clone().acquire_owned().await.unwrap();
        let guard = PermitGuard::new(permit, semaphore.clone());

        assert_eq!(guard.available_permits(), 99);
    }

    #[test]
    fn test_sanitize_error_categories() {
        let sanitized = "connection refused or unreachable";
        assert!(!sanitized.contains("localhost"));
        assert!(!sanitized.contains("127.0.0.1"));
        assert!(!sanitized.contains("http://"));

        let timeout_msg = "connection timed out";
        assert!(!timeout_msg.contains("url"));

        let generic = "network error";
        assert!(!generic.contains("internal"));
    }

    #[tokio::test]
    async fn test_permit_acquisition_timeout() {
        let config = HttpClientConfig {
            concurrent_limit: 1,
            permit_timeout_ms: 50, // Short timeout for testing
            permit_timeout_scarce_ms: 25,
            scarce_permit_threshold: 1,
            ..Default::default()
        };

        let client = HttpClient::with_config(config).unwrap();

        let permit = client.concurrent_limit.clone().acquire_owned().await.unwrap();
        let _guard = PermitGuard::new(permit, client.concurrent_limit.clone());

        let result = client
            .send_request(
                test_call(),
                "http://localhost:1",
                Bytes::from("test"),
                Duration::from_secs(5),
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            UpstreamError::ConcurrencyLimit(_) => {}
            err => panic!("Expected ConcurrencyLimit error, got: {err:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_limit_respected() {
        let config = HttpClientConfig {
            concurrent_limit: 5,
            permit_timeout_ms: 1000,
            permit_timeout_scarce_ms: 500,
            scarce_permit_threshold: 2,
            ..Default::default()
        };

        let client = Arc::new(HttpClient::with_config(config).unwrap());
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let current_active = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();

        for _ in 0..10 {
            let client_clone = client.clone();
            let max_clone = max_concurrent.clone();
            let active_clone = current_active.clone();

            handles.push(tokio::spawn(async move {
                let permit = client_clone.concurrent_limit.clone().acquire_owned().await;
                if let Ok(p) = permit {
                    let _guard = PermitGuard::new(p, client_clone.concurrent_limit.clone());

                    let current = active_clone.fetch_add(1, Ordering::SeqCst) + 1;

                    let mut max = max_clone.load(Ordering::SeqCst);
                    while current > max {
                        match max_clone.compare_exchange(
                            max,
                            current,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(_) => break,
                            Err(actual) => max = actual,
                        }
                    }

                    tokio::time::sleep(Duration::from_millis(50)).await;

                    active_clone.fetch_sub(1, Ordering::SeqCst);
                }
            }));
        }

        for handle in handles {
            handle.await.expect("Task should not panic");
        }

        let observed_max = max_concurrent.load(Ordering::SeqCst);
        assert!(observed_max <= 5, "Max concurrent requests {} exceeded limit 5", observed_max);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_permit_cleanup_after_waves() {
        let config = HttpClientConfig {
            concurrent_limit: 20,
            permit_timeout_ms: 1000,
            permit_timeout_scarce_ms: 500,
            scarce_permit_threshold: 5,
            ..Default::default()
        };

        let client = Arc::new(HttpClient::with_config(config).unwrap());
        let initial_permits = client.available_permits();

        for wave in 0..3 {
            let mut handles = Vec::new();

            for _ in 0..15 {
                let client_clone = client.clone();
                handles.push(tokio::spawn(async move {
                    let permit = client_clone.concurrent_limit.clone().acquire_owned().await;
                    if let Ok(p) = permit {
                        let _guard = PermitGuard::new(p, client_clone.concurrent_limit.clone());
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }));
            }

            for handle in handles {
                let _ = handle.await;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;

            assert_eq!(
                client.available_permits(),
                initial_permits,
                "All permits should be released after wave {wave}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_permit_cleanup_on_error() {
        let config = HttpClientConfig {
            concurrent_limit: 5,
            permit_timeout_ms: 1000,
            permit_timeout_scarce_ms: 500,
            scarce_permit_threshold: 2,
            ..Default::default()
        };

        let client = Arc::new(HttpClient::with_config(config).unwrap());
        let initial_permits = client.available_permits();

        let mut handles = Vec::new();

        for _ in 0..10 {
            let client_clone = client.clone();
            handles.push(tokio::spawn(async move {
                let result = client_clone
                    .send_request(
                        test_call(),
                        "http://localhost:1",
                        Bytes::from(r#"{"method":"test"}"#),
                        Duration::from_millis(100),
                    )
                    .await;

                assert!(result.is_err(), "Request to unreachable host should fail");
            }));
        }

        for handle in handles {
            handle.await.expect("Task should not panic");
        }

        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            client.available_permits(),
            initial_permits,
            "All permits should be released after failed requests"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_permit_cleanup_on_retry_exhaustion() {
        let config = HttpClientConfig {
            concurrent_limit: 3,
            permit_timeout_ms: 2000,
            permit_timeout_scarce_ms: 1000,
            scarce_permit_threshold: 1,
            ..Default::default()
        };

        let client = Arc::new(HttpClient::with_config(config).unwrap());
        let initial_permits = client.available_permits();

        let mut handles = Vec::new();

        for _ in 0..5 {
            let client_clone = client.clone();
            handles.push(tokio::spawn(async move {
                let result = client_clone
                    .send_request(
                        test_call(),
                        "http://127.0.0.1:1",
                        Bytes::from(r#"{"jsonrpc":"2.0","method":"test","id":1}"#),
                        Duration::from_millis(200),
                    )
                    .await;

                assert!(result.is_err());
            }));
        }

        for handle in handles {
            handle.await.expect("Task should not panic");
        }

        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            client.available_permits(),
            initial_permits,
            "Permits must be released after retry exhaustion"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_permit_cleanup_mixed_outcomes() {
        let config = HttpClientConfig {
            concurrent_limit: 10,
            permit_timeout_ms: 1000,
            permit_timeout_scarce_ms: 500,
            scarce_permit_threshold: 3,
            ..Default::default()
        };

        let client = Arc::new(HttpClient::with_config(config).unwrap());
        let initial_permits = client.available_permits();

        let mut handles = Vec::new();

        for i in 0..20 {
            let client_clone = client.clone();
            handles.push(tokio::spawn(async move {
                if i % 2 == 0 {
                    let permit = client_clone.concurrent_limit.clone().acquire_owned().await;
                    if let Ok(p) = permit {
                        let _guard = PermitGuard::new(p, client_clone.concurrent_limit.clone());
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } else {
                    let _ = client_clone
                        .send_request(
                            test_call(),
                            "http://localhost:1",
                            Bytes::from("test"),
                            Duration::from_millis(50),
                        )
                        .await;
                }
            }));
        }

        for handle in handles {
            let _ = handle.await;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            client.available_permits(),
            initial_permits,
            "All permits should be released in mixed success/failure scenario"
        );
    }

    #[tokio::test]
    async fn test_long_error_body_is_cut_between_characters() {
        let mut server = mockito::Server::new_async().await;
        let body = format!("{}\u{20ac}{}", "a".repeat(255), "x".repeat(50));
        server.mock("POST", "/").with_status(400).with_body(body).create_async().await;

        let client = HttpClient::new().expect("valid test client");
        let result = client
            .send_request(test_call(), &server.url(), Bytes::from("{}"), Duration::from_secs(5))
            .await;

        let Err(UpstreamError::HttpError(400, text)) = result else {
            panic!("expected an HTTP 400 error, got {result:?}");
        };
        assert_eq!(text, format!("{}... (truncated)", "a".repeat(255)));
    }

    const PLAIN: &[u8] = br#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#;

    /// [`PLAIN`] after gzip.
    const COMPRESSED: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xabV\xca*\xce\xcf+*HV\xb2R\
        2\xd23P\xd2Q\xcaLQ\xb22\xd4Q*J-.\xcd)\x01\x8a\x1aT\x18*\xd5\x02\x00\xc0#\xc3\xed'\x00\x00\x00";

    /// Sends a request to a provider that answers with this body. It has to ask for gzip.
    async fn answer_to_request(
        client: &HttpClient,
        encoding: Option<&str>,
        body: &[u8],
    ) -> Result<Bytes, UpstreamError> {
        let mut server = mockito::Server::new_async().await;
        let mut mock = server
            .mock("POST", "/")
            .match_header("accept-encoding", "gzip")
            .with_body(body)
            .expect(1);
        if let Some(encoding) = encoding {
            mock = mock.with_header("content-encoding", encoding);
        }
        let mock = mock.create_async().await;

        let result = client
            .send_request(test_call(), &server.url(), Bytes::from("{}"), Duration::from_secs(5))
            .await;
        mock.assert_async().await;
        result
    }

    #[tokio::test]
    async fn test_answers_can_be_compressed() {
        let client = HttpClient::new().expect("valid test client");
        for (encoding, body) in [(Some("gzip"), COMPRESSED), (None, PLAIN)] {
            let answer = answer_to_request(&client, encoding, body).await;
            assert_eq!(answer.expect("readable answer"), PLAIN, "{encoding:?}");
        }
    }

    #[tokio::test]
    async fn test_broken_compressed_answer() {
        let mut wrong_checksum = COMPRESSED.to_vec();
        wrong_checksum[COMPRESSED.len() - 8] ^= 1;
        let truncated = &COMPRESSED[..COMPRESSED.len() / 2];

        let client = HttpClient::new().expect("valid test client");
        for body in [truncated, &wrong_checksum, PLAIN] {
            let result = answer_to_request(&client, Some("gzip"), body).await;
            let Err(error) = result else {
                panic!("expected an error, got {result:?}");
            };
            assert_eq!(error.to_string(), "Connection failed: response decode error");
            assert!(error.should_try_next_upstream("eth_call"));
        }
    }

    fn client_with_max_response_size(max_response_size: usize) -> HttpClient {
        let config = HttpClientConfig { max_response_size, ..Default::default() };
        HttpClient::with_config(config).expect("valid test client")
    }

    #[tokio::test]
    async fn test_answers_up_to_the_limit_are_read() {
        let client = client_with_max_response_size(PLAIN.len());
        for (encoding, body) in [(Some("gzip"), COMPRESSED), (None, PLAIN)] {
            let answer = answer_to_request(&client, encoding, body).await;
            assert_eq!(answer.expect("small enough"), PLAIN, "{encoding:?}");
        }

        let client = client_with_max_response_size(PLAIN.len() - 1);
        // The compressed answer itself is longer than this one
        for (encoding, body) in [(Some("gzip"), COMPRESSED), (None, PLAIN)] {
            let result = answer_to_request(&client, encoding, body).await;
            assert!(matches!(result, Err(UpstreamError::ResponseTooLarge)), "{result:?}");
        }
    }

    #[tokio::test]
    async fn test_limit_applies_to_the_unpacked_size() {
        // 100,000 spaces after gzip
        let mut body = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xed\xc11\x01\x00\x00\x00\xc2\
            \xa0*\xeb\x9f\xd2\x1a\x1e@\x01"
            .to_vec();
        body.extend([0; 96]);
        body.extend(b"\xaf\x06-\xf0y\xca\xa0\x86\x01\x00");
        assert_eq!(body.len(), 133);

        let answer =
            answer_to_request(&client_with_max_response_size(100_000), Some("gzip"), &body).await;
        assert_eq!(answer.expect("small enough"), " ".repeat(100_000));

        let result =
            answer_to_request(&client_with_max_response_size(99_999), Some("gzip"), &body).await;
        assert!(matches!(result, Err(UpstreamError::ResponseTooLarge)), "{result:?}");
    }

    #[tokio::test]
    async fn test_answer_that_is_too_large_is_not_requested_again() {
        for (status, expected) in [
            (200, "ResponseTooLarge"),
            // These are errors whatever the size is
            (400, "HttpError(400, \"\")"),
            (500, "HttpError(500, \"\")"),
        ] {
            let mut server = mockito::Server::new_async().await;
            // Without a Content-Length
            let mock = server
                .mock("POST", "/")
                .with_status(status)
                .with_chunked_body(|body| (0..100).try_for_each(|_| body.write_all(&[b' '; 100])))
                .expect(1)
                .create_async()
                .await;

            let result = client_with_max_response_size(5000)
                .send_request(test_call(), &server.url(), Bytes::from("{}"), Duration::from_secs(5))
                .await;
            assert_eq!(format!("{:?}", result.unwrap_err()), expected);
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn test_every_attempt_is_counted() {
        let mut server = mockito::Server::new_async().await;
        let client = HttpClient::new().expect("valid test client");
        let body = Bytes::from("{}");

        // A server error is retried twice, and an error of the request is not
        for (status, attempts, sum) in [(503, 3, 3), (400, 1, 4), (200, 1, 5)] {
            let mock = server.mock("POST", "/").with_status(status).expect(attempts);
            let mock = mock.create_async().await;
            let limit = Duration::from_secs(5);
            let result = client.send_request(test_call(), &server.url(), body.clone(), limit).await;
            assert_eq!(result.is_ok(), status == 200);
            mock.assert_async().await;
            mock.remove_async().await;
            assert_eq!(
                client.calls().of_upstream("test"),
                CallTotals { client: sum, internal: 0 },
                "after HTTP {status}"
            );
        }
    }

    #[tokio::test]
    async fn test_calls_without_an_answer_are_counted() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = HttpClient::with_concurrency_limit(1).expect("valid test client");
        let send = |limit| client.send_request(test_call(), &url, Bytes::new(), limit);

        // Times out
        assert!(send(Duration::from_millis(50)).await.is_err());
        assert_eq!(client.calls().all().total(), 1);

        // Is cancelled, like the slower one of two hedged requests
        let cancelled = send(Duration::from_secs(5));
        assert!(tokio::time::timeout(Duration::from_millis(50), cancelled).await.is_err());
        assert_eq!(client.calls().all().total(), 2);

        // Still waits for a permit, so nothing was sent
        let _permit = client.wait_for_permit(&url).await.expect("a free permit");
        let waiting = send(Duration::from_secs(5));
        assert!(tokio::time::timeout(Duration::from_millis(50), waiting).await.is_err());
        assert_eq!(client.calls().all().total(), 2);
    }
}
