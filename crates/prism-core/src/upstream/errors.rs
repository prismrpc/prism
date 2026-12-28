use super::answers::SetAside;
use thiserror::Error;

/// Classification of JSON-RPC errors for intelligent handling.
///
/// Different error categories require different handling strategies:
/// - Client errors don't penalize upstreams
/// - Provider errors trigger circuit breakers and retries
/// - Rate limits trigger backoff without penalties
/// - Execution errors are forwarded to clients without upstream penalties
/// - Request errors are forwarded to clients without upstream penalties
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RpcErrorCategory {
    /// Client errors: invalid request, invalid params.
    /// These are NOT the upstream's fault - don't penalize.
    ClientError,
    /// Provider/server errors: internal error, server error.
    /// These ARE the upstream's fault - should penalize.
    ProviderError,
    /// Rate limiting at JSON-RPC level (-32005).
    /// Transient, don't penalize, should retry on different upstream.
    RateLimit,
    /// Parse error from upstream - malformed response.
    ParseError,
    /// Execution errors (reverts, out of gas, etc.) - client's transaction issue.
    ExecutionError,
    /// Errors that depend on what was requested: a block or state the upstream does not have, a
    /// range or result that is too large, a method the upstream does not offer, and server errors
    /// that Prism does not recognize.
    /// Clients can cause them at will, so they must not penalize the upstream.
    RequestError,
}

/// Parts of messages of transactions and calls that failed in the EVM or were rejected.
const EXECUTION_MESSAGES: &[&str] = &[
    "revert",
    "out of gas",
    "gas too low",
    "insufficient funds",
    "insufficientfunds",
    "less than block base fee",
    "max fee per blob gas less than",
    "missing blob hashes",
    "blob transaction has too many blobs",
    "blob transaction of type create",
    "has invalid hash version",
    "eip-7702 transaction with empty auth list",
    "eip-7702 transaction cannot be used to create",
    "insufficient gas for floor data",
    "nonce has max value",
    "exceeds block gas limit",
    "replacement transaction",
    "replacementnotallowed",
];

/// Parts of messages about a transaction with a nonce that the account has already used.
const NONCE_TOO_LOW_MESSAGES: &[&str] = &["nonce too low", "nonce is too low", "oldnonce"];

/// Parts of messages about a transaction that the upstream already has.
const ALREADY_KNOWN_MESSAGES: &[&str] = &["already known", "alreadyknown", "already imported"];

/// Checks if a message in lower case says that the upstream already has the transaction.
fn is_already_known_message(message: &str) -> bool {
    // Not `contains`, because of "unknown transaction type"
    message.starts_with("known transaction") ||
        ALREADY_KNOWN_MESSAGES.iter().any(|part| message.contains(part))
}

/// Parts of messages about old data that the upstream does not have, or not for this plan.
const OLD_DATA_MESSAGES: &[&str] = &[
    "archive",
    "historical state",
    "missing trie node",
    "pruned",
    "state unavailable",
    "state is not available",
];

/// Parts of messages about data that the upstream does not have, and about its limits for a
/// single request.
const REQUEST_MESSAGES: &[&str] = &[
    "resource unavailable",
    "data unavailable",
    "header not found",
    "block not found",
    "beyond head block",
    "unknown block",
    "not available",
    "block range",
    "range is too",
    "range too",
    "more than",
    "too many results",
    "too many logs",
    "too large",
    "response size",
    "execution aborted",
    "proof window",
    "too many storage keys",
    "transaction type not supported",
    "transaction gas limit too high",
];

/// Parts of messages about a method that the upstream does not offer, or not for this plan.
const METHOD_MESSAGES: &[&str] = &[
    "method not found",
    "method not supported",
    "method is not supported",
    "method not available",
    "method is not available",
    "method not whitelisted",
    "method is not whitelisted",
    "unsupported method",
    "is not available on",
];

/// Parts of messages of upstreams that limit the number of requests.
const RATE_LIMIT_MESSAGES: &[&str] =
    &["rate limit", "too many requests", "request count exceeded", "compute units per second"];

/// Parts of messages about a failure of the upstream itself.
const PROVIDER_MESSAGES: &[&str] = &[
    "internal error",
    "server error",
    "unavailable",
    "overloaded",
    "bad gateway",
    "gateway timeout",
    "no backend",
];

/// End of the message for a block that exists, but that no upstream has at the moment.
pub(super) const NOT_YET_AVAILABLE: &str = "is not available from any provider yet, try again";

impl RpcErrorCategory {
    /// Classifies a JSON-RPC error code into a category.
    ///
    /// Standard JSON-RPC error codes:
    /// - -32700: Parse error
    /// - -32600: Invalid Request
    /// - -32601: Method not found
    /// - -32602: Invalid params
    /// - -32603: Internal error
    /// - -32000 to -32099: Server errors (varies by message content)
    /// - -32005: Limit exceeded (rate limiting)
    ///
    /// For the -32000 to -32099 range, we inspect the error message to distinguish
    /// between execution errors (client's fault) and provider errors (upstream's fault).
    #[must_use]
    pub fn from_code(code: i32) -> Self {
        match code {
            -32700 => Self::ParseError,
            -32602..=-32600 => Self::ClientError,
            -32603 => Self::ProviderError,
            -32005 => Self::RateLimit,
            // Server error range and unknown errors default to provider error
            _ => Self::ProviderError,
        }
    }

    /// Classifies a JSON-RPC error code and message into a category.
    ///
    /// Providers use the server error range (-32000 to -32099) and codes of their own for very
    /// different errors, so the message decides. It also does for invalid requests (-32600 and
    /// -32602), because some providers report their limits with these codes. Errors that are not
    /// recognized count as [`Self::RequestError`]: many of them can be caused by a client on
    /// purpose, which must not take an upstream out of rotation. An upstream that only returns
    /// errors is still noticed by its health checks.
    #[must_use]
    pub fn from_code_and_message(code: i32, message: &str) -> Self {
        Self::recognize(code, message).unwrap_or(Self::RequestError)
    }

    /// Classifies an error, or returns `None` if neither code nor message are known.
    pub(super) fn recognize(code: i32, message: &str) -> Option<Self> {
        match code {
            -32700 => return Some(Self::ParseError),
            // Prism only sends methods that it knows, so this upstream does not offer one of them
            -32601 => return Some(Self::RequestError),
            // Geth uses code 3 for reverts that contain data
            3 => return Some(Self::ExecutionError),
            // eth_simulateV1: limits of the upstream, and a nonce that is too high, because an
            // upstream that lags behind does not know the last transaction yet
            -38026 | -38011 => return Some(Self::RequestError),
            // eth_simulateV1: the simulated blocks or transactions are not valid
            -38025..=-38010 => return Some(Self::ExecutionError),
            429 => return Some(Self::RateLimit),
            _ => {}
        }

        let message = message.to_lowercase();
        let contains = |parts: &[&str]| parts.iter().any(|part| message.contains(part));

        // The order matters: the reason of a revert is chosen by the contract, and some
        // providers use the codes for rate limits (-32005) and invalid requests also for ranges
        // and results that are too large
        if contains(EXECUTION_MESSAGES) ||
            contains(NONCE_TOO_LOW_MESSAGES) ||
            is_already_known_message(&message)
        {
            Some(Self::ExecutionError)
        } else if contains(RATE_LIMIT_MESSAGES) {
            Some(Self::RateLimit)
        } else if contains(OLD_DATA_MESSAGES) ||
            contains(REQUEST_MESSAGES) ||
            contains(METHOD_MESSAGES)
        {
            Some(Self::RequestError)
        } else if matches!(code, -32602 | -32600) {
            Some(Self::ClientError)
        } else if code == -32005 {
            Some(Self::RateLimit)
        } else if code == -32603 || contains(PROVIDER_MESSAGES) {
            Some(Self::ProviderError)
        } else {
            None
        }
    }

    /// Returns `true` if an error in an answer means that Prism or its upstreams failed. Otherwise
    /// the request itself caused it.
    pub(crate) fn is_failure(code: i32, message: &str) -> bool {
        match Self::from_code_and_message(code, message) {
            Self::ProviderError | Self::ParseError | Self::RateLimit => true,
            Self::RequestError => message.ends_with(NOT_YET_AVAILABLE),
            Self::ClientError | Self::ExecutionError => false,
        }
    }

    /// Checks if an error says that the upstream does not offer the method.
    pub(super) fn is_method_not_offered(code: i32, message: &str) -> bool {
        let message = message.to_lowercase();
        code == -32601 ||
            (METHOD_MESSAGES.iter().any(|part| message.contains(part)) &&
                Self::recognize(code, &message) == Some(Self::RequestError))
    }

    /// Checks if an error says that the upstream does not have, or does not offer, old data.
    pub(super) fn is_old_data_refused(code: i32, message: &str) -> bool {
        let message = message.to_lowercase();
        OLD_DATA_MESSAGES.iter().any(|part| message.contains(part)) &&
            Self::recognize(code, &message) == Some(Self::RequestError)
    }

    /// Returns `true` if this error category represents a transient error.
    ///
    /// Transient errors can be retried on a different upstream or after a delay.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::RateLimit | Self::ProviderError)
    }

    /// Returns `true` if this error should penalize the upstream's health score.
    ///
    /// Only provider errors and parse errors indicate upstream issues.
    #[must_use]
    pub fn should_penalize_upstream(&self) -> bool {
        matches!(self, Self::ProviderError | Self::ParseError)
    }

    /// Returns `true` if this error should trigger the circuit breaker.
    ///
    /// Only provider errors and parse errors indicate systemic upstream issues
    /// that warrant circuit breaker protection.
    #[must_use]
    pub fn should_trigger_circuit_breaker(&self) -> bool {
        matches!(self, Self::ProviderError | Self::ParseError)
    }

    /// Returns a static string representation for metrics labels.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ClientError => "client_error",
            Self::ProviderError => "provider_error",
            Self::RateLimit => "rate_limit",
            Self::ParseError => "parse_error",
            Self::ExecutionError => "execution_error",
            Self::RequestError => "request_error",
        }
    }
}

/// Returns `true` for methods whose result is far below the lowest limit for the size of an answer,
/// 1 MB, whatever the client asks for.
fn has_small_result(method: &str) -> bool {
    matches!(
        method,
        "net_version" |
            "web3_clientVersion" |
            "eth_blobBaseFee" |
            "eth_blockNumber" |
            "eth_chainId" |
            "eth_estimateGas" |
            "eth_gasPrice" |
            "eth_getBalance" |
            "eth_getCode" |
            "eth_getStorageAt" |
            "eth_getTransactionCount" |
            "eth_maxPriorityFeePerGas" |
            "eth_sendRawTransaction"
    )
}

/// Errors that can occur when interacting with upstream RPC providers.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum UpstreamError {
    /// Request exceeded the configured timeout duration.
    #[error("Request timeout")]
    Timeout,

    /// Failed to establish a connection to the upstream endpoint.
    #[error("Connection failed: {0}")]
    ConnectionFailed(String),

    /// HTTP-level error occurred (non-2xx status code).
    ///
    /// First field is the HTTP status code, second is the error message.
    #[error("HTTP error: {0}")]
    HttpError(u16, String),

    /// JSON-RPC error returned by the upstream provider.
    ///
    /// The fields are the error code, the message and the optional `data` of the error.
    #[error("RPC error: {0}")]
    RpcError(i32, String, Option<serde_json::Value>),

    /// Network-level error from the underlying HTTP client.
    #[error("Network error: {0}")]
    Network(#[from] reqwest::Error),

    /// Response from upstream could not be parsed or was malformed.
    #[error("Invalid response: {0}")]
    InvalidResponse(String),

    /// The answer is larger than Prism accepts, so it was not read to the end.
    #[error(
        "Response size exceeded: the answer is larger than Prism accepts. Ask for less, for \
         example for a smaller block range"
    )]
    ResponseTooLarge,

    /// All configured upstream endpoints are unhealthy or unavailable.
    #[error("No healthy upstreams available")]
    NoHealthyUpstreams,

    /// Circuit breaker is open, blocking requests to protect the upstream.
    #[error("Circuit breaker is open")]
    CircuitBreakerOpen,

    /// Request validation failed before being sent to upstream.
    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    /// Maximum concurrent requests limit has been reached.
    #[error("Concurrency limit reached: {0}")]
    ConcurrencyLimit(String),

    /// Consensus failure - upstreams could not agree on a response.
    #[error("Consensus failure: {0}")]
    ConsensusFailure(String),

    /// The content of a block, transaction or receipt does not match its hash, and there is no
    /// answer that does.
    #[error("Answer does not match its hash: {0}")]
    HashMismatch(Box<SetAside>),

    /// The content that the providers sent does not match this block.
    #[error("No provider has an answer that matches block {0}")]
    NoMatchingAnswer(u64),
}

impl UpstreamError {
    /// Returns the RPC error category if this is an RPC error.
    ///
    /// Used to determine how to handle JSON-RPC errors from upstreams.
    #[must_use]
    pub fn rpc_category(&self) -> Option<RpcErrorCategory> {
        match self {
            Self::RpcError(code, message, _) => {
                Some(RpcErrorCategory::from_code_and_message(*code, message))
            }
            _ => None,
        }
    }

    /// Returns `true` if this error is transient and the request should be retried.
    ///
    /// Transient errors include:
    /// - Timeouts (network congestion, slow upstream)
    /// - Network errors (temporary connectivity issues)
    /// - HTTP 5xx server errors (upstream issues)
    /// - HTTP 429 rate limiting (should back off and retry)
    /// - RPC rate limit errors (-32005)
    /// - RPC provider errors (may work on different upstream)
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            // Transient network/connection errors and circuit breaker (will recover)
            Self::Timeout |
            Self::Network(_) |
            Self::ConnectionFailed(_) |
            Self::CircuitBreakerOpen => true,
            Self::HttpError(status, _) => {
                // 5xx server errors or 429 rate limit are transient
                (500..=599).contains(status) || *status == 429
            }
            // Check RPC error category for transient errors
            Self::RpcError(..) => self.rpc_category().is_some_and(|cat| cat.is_transient()),
            // All others are not transient
            _ => false,
        }
    }

    /// Returns `true` if this error is permanent and retrying won't help.
    ///
    /// Permanent errors include:
    /// - Invalid requests (bad input from client)
    /// - Invalid responses (parsing errors, likely protocol issues)
    /// - Responses that are too large
    /// - HTTP 4xx client errors (except 429 rate limit)
    /// - RPC client errors (invalid params, method not found, etc.)
    /// - RPC execution errors (transaction reverts, out of gas, etc.)
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        match self {
            Self::InvalidRequest(_) | Self::InvalidResponse(_) | Self::ResponseTooLarge => true,
            Self::HttpError(status, _) => {
                // 4xx client errors are permanent (except 429 which is transient)
                (400..=499).contains(status) && *status != 429
            }
            // Check RPC error category - client and execution errors are permanent
            Self::RpcError(..) => self.rpc_category().is_some_and(|cat| !cat.is_transient()),
            // Concurrency limit and consensus failures could be retried
            // NoHealthyUpstreams should trigger fallback, not retry
            _ => false,
        }
    }

    /// Returns `true` if the upstream refused the request because of a rate limit.
    #[must_use]
    pub fn is_rate_limit(&self) -> bool {
        matches!(self, Self::HttpError(429, _)) ||
            self.rpc_category() == Some(RpcErrorCategory::RateLimit)
    }

    /// Returns `true` if the upstream, or a gateway in front of it, took too long to answer.
    #[must_use]
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout | Self::HttpError(408 | 504 | 524, _))
    }

    /// Returns `true` if another upstream can probably answer the request.
    ///
    /// This is the case if the upstream failed, limits the requests, is blocked by its circuit
    /// breaker or does not serve this block, state or range. Invalid requests and reverts are the
    /// same everywhere, and [`Self::ConcurrencyLimit`] is a limit of Prism that all upstreams
    /// share.
    ///
    /// An answer to this `method` that is too large would be just as large everywhere, for example
    /// the logs of a long range. But if the result of the method is always small, something is
    /// wrong with this upstream.
    #[must_use]
    pub fn should_try_next_upstream(&self, method: &str) -> bool {
        self.should_penalize_upstream() ||
            self.is_rate_limit() ||
            self.is_request_error() ||
            matches!(self, Self::CircuitBreakerOpen | Self::HashMismatch(_)) ||
            (matches!(self, Self::ResponseTooLarge) && has_small_result(method))
    }

    /// Returns `true` if the upstream works but does not answer this particular request.
    #[must_use]
    pub fn is_request_error(&self) -> bool {
        self.rpc_category() == Some(RpcErrorCategory::RequestError)
    }

    /// Returns `true` if the upstream does not offer the method at all.
    pub(super) fn is_method_not_offered(&self) -> bool {
        matches!(self, Self::RpcError(code, message, _)
            if RpcErrorCategory::is_method_not_offered(*code, message))
    }

    /// Returns `true` if the upstream refused a transaction because it already has it.
    #[must_use]
    pub fn is_already_known(&self) -> bool {
        matches!(self, Self::RpcError(_, message, _)
            if is_already_known_message(&message.to_lowercase()))
    }

    /// Returns `true` if the upstream refused a transaction because its nonce is used. This may
    /// have been the same transaction.
    #[must_use]
    pub fn is_nonce_too_low(&self) -> bool {
        let Self::RpcError(_, message, _) = self else {
            return false;
        };
        let message = message.to_lowercase();
        NONCE_TOO_LOW_MESSAGES.iter().any(|part| message.contains(part))
    }

    /// Returns `true` if the upstream may have done what was requested although it failed, for
    /// example because the connection was lost before the answer.
    #[must_use]
    pub(crate) fn is_outcome_unknown(&self) -> bool {
        self.should_penalize_upstream() || matches!(self, Self::ResponseTooLarge)
    }

    /// Returns the error that tells a client more, or `other` if both are equally useful.
    ///
    /// Clients can react to a refusal, for example with a smaller range. Without a request being
    /// sent, there is the least to say.
    #[must_use]
    pub(crate) fn or_more_useful(self, other: Self) -> Self {
        let rank = |error: &Self| match error {
            Self::NoHealthyUpstreams => 0,
            Self::CircuitBreakerOpen => 1,
            Self::ResponseTooLarge => 3,
            _ if error.is_request_error() => 3,
            _ => 2,
        };
        if rank(&other) >= rank(&self) {
            other
        } else {
            self
        }
    }

    /// Returns `true` if this error is the upstream's fault. Such errors lower its score and
    /// count towards opening its circuit breaker.
    ///
    /// Errors that indicate upstream issues (not client issues) should penalize:
    /// - Timeouts (upstream is slow or unresponsive)
    /// - Network/connection errors (upstream unreachable)
    /// - HTTP errors, also 401, 403 and 404 (wrong API key or URL). If the body of a 403 or 404
    ///   says that the method or old data is not offered, the error is a [`Self::RpcError`] instead
    /// - Invalid responses (upstream returning malformed data)
    /// - RPC provider errors and parse errors (upstream issues)
    ///
    /// Errors that should NOT penalize:
    /// - Answers that do not match their hash, because the chain can have other rules. See
    ///   [`crate::verification`]
    /// - Client errors (bad request from client, also HTTP 400, 413 and 422)
    /// - Execution errors (transaction issues from client)
    /// - Request errors (block, state or range that the upstream cannot serve)
    /// - Rate limits (expected behavior, not an error)
    /// - Prism's own limits for concurrent requests and for the size of a response
    #[must_use]
    pub fn should_penalize_upstream(&self) -> bool {
        match self {
            Self::Timeout |
            Self::Network(_) |
            Self::ConnectionFailed(_) |
            Self::InvalidResponse(_) => true,
            Self::HttpError(status, _) => {
                // These depend on the request or on the number of requests
                !matches!(status, 400 | 413 | 422 | 429)
            }
            // Check RPC error category
            Self::RpcError(..) => {
                self.rpc_category().is_some_and(|cat| cat.should_penalize_upstream())
            }
            // Client errors, etc. are not the upstream's fault
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rpc_error_category_from_code() {
        // Parse error
        assert_eq!(RpcErrorCategory::from_code(-32700), RpcErrorCategory::ParseError);

        // Client errors
        assert_eq!(RpcErrorCategory::from_code(-32600), RpcErrorCategory::ClientError);
        assert_eq!(RpcErrorCategory::from_code(-32601), RpcErrorCategory::ClientError);
        assert_eq!(RpcErrorCategory::from_code(-32602), RpcErrorCategory::ClientError);

        // Provider errors
        assert_eq!(RpcErrorCategory::from_code(-32603), RpcErrorCategory::ProviderError);

        // Rate limit
        assert_eq!(RpcErrorCategory::from_code(-32005), RpcErrorCategory::RateLimit);

        // Server error range defaults to provider error
        assert_eq!(RpcErrorCategory::from_code(-32000), RpcErrorCategory::ProviderError);
        assert_eq!(RpcErrorCategory::from_code(-32050), RpcErrorCategory::ProviderError);
        assert_eq!(RpcErrorCategory::from_code(-32099), RpcErrorCategory::ProviderError);

        // Unknown codes default to provider error
        assert_eq!(RpcErrorCategory::from_code(-1), RpcErrorCategory::ProviderError);
        assert_eq!(RpcErrorCategory::from_code(100), RpcErrorCategory::ProviderError);
    }

    #[test]
    fn test_rpc_error_category_from_code_and_message_execution_errors() {
        // Execution reverted errors
        assert_eq!(
            RpcErrorCategory::from_code_and_message(-32000, "execution reverted"),
            RpcErrorCategory::ExecutionError
        );
        assert_eq!(
            RpcErrorCategory::from_code_and_message(-32000, "Execution Reverted: some reason"),
            RpcErrorCategory::ExecutionError
        );

        // Out of gas errors
        assert_eq!(
            RpcErrorCategory::from_code_and_message(-32000, "out of gas"),
            RpcErrorCategory::ExecutionError
        );
        assert_eq!(
            RpcErrorCategory::from_code_and_message(-32000, "Out of Gas"),
            RpcErrorCategory::ExecutionError
        );

        // Revert errors
        assert_eq!(
            RpcErrorCategory::from_code_and_message(
                -32000,
                "revert: SafeMath: subtraction overflow"
            ),
            RpcErrorCategory::ExecutionError
        );

        // Insufficient funds
        assert_eq!(
            RpcErrorCategory::from_code_and_message(-32000, "insufficient funds for transfer"),
            RpcErrorCategory::ExecutionError
        );

        // Nonce errors
        assert_eq!(
            RpcErrorCategory::from_code_and_message(-32000, "nonce too low"),
            RpcErrorCategory::ExecutionError
        );

        // Gas too low
        assert_eq!(
            RpcErrorCategory::from_code_and_message(-32000, "gas too low"),
            RpcErrorCategory::ExecutionError
        );
    }

    #[test]
    fn test_rpc_error_category_from_code_and_message_provider_errors() {
        // Non-execution errors in -32000 range should be provider errors
        assert_eq!(
            RpcErrorCategory::from_code_and_message(-32000, "server error"),
            RpcErrorCategory::ProviderError
        );
        assert_eq!(
            RpcErrorCategory::from_code_and_message(-32001, "internal server error"),
            RpcErrorCategory::ProviderError
        );

        // Standard provider errors
        assert_eq!(
            RpcErrorCategory::from_code_and_message(-32603, "Internal error"),
            RpcErrorCategory::ProviderError
        );
    }

    #[test]
    fn test_rpc_error_category_from_code_and_message_request_errors() {
        for (code, message) in [
            (-32000, "header not found"),
            (-32000, "Missing trie node 0f1c"),
            (-32602, "request beyond head block: requested 5, head 4"),
            (-32000, "Block range is too large"),
            (-32005, "query returned more than 10000 results"),
            (-32603, "state is not available"),
            (-32000, "World state unavailable"),
            (-32603, "world state unavailable"),
            (-32002, "Resource unavailable"),
            (-32600, "This request needs an archive node"),
            // Not recognized
            (-32000, "invalid opcode: INVALID"),
            (-32000, "invalid jump destination"),
            (1234, "something else"),
            // Limits for proofs and simulations, and an upstream that lags behind
            (-32602, "distance to target block exceeds maximum proof window"),
            (-32602, "too many storage keys requested (max 1024, got 2000)"),
            (4444, "pruned history unavailable"),
            // Depends on the forks and limits that the upstream knows
            (-32603, "transaction type not supported: blob tx (sender 0x12)"),
            (-32603, "transaction gas limit too high (cap: 5, tx: 6)"),
            // Methods that are not offered, with codes for other errors
            (-32600, "Unsupported method: eth_simulateV1"),
            (-32600, "eth_simulateV1 is not available on the Free tier"),
            (-32603, "method not supported"),
            (-38026, "too many blocks"),
            (-38011, "nonce too high: address 0x12, tx: 5 state: 4"),
        ] {
            let category = RpcErrorCategory::from_code_and_message(code, message);
            assert_eq!(category, RpcErrorCategory::RequestError, "{code} {message}");
            assert!(!category.should_penalize_upstream());
            assert!(!category.should_trigger_circuit_breaker());
            assert!(UpstreamError::RpcError(code, message.into(), None)
                .should_try_next_upstream("eth_call"));
        }

        // The contract chooses the reason of a revert
        for (code, message) in [
            (3, "execution reverted"),
            (-32000, "execution reverted: rate limit"),
            (-32603, "execution reverted: internal error"),
        ] {
            assert_eq!(
                RpcErrorCategory::from_code_and_message(code, message),
                RpcErrorCategory::ExecutionError
            );
        }
    }

    #[test]
    fn test_simulations_that_are_not_valid_are_execution_errors() {
        for (code, message) in [
            (-38010, "nonce too low: address 0x12, tx: 3 state: 4"),
            (-38012, "max fee per gas less than block base fee: address 0x12"),
            (-38015, "block gas limit reached: remaining: 5, required: 6"),
            (-38020, "block numbers must be in order: 5 <= 6"),
            (-38025, "max initcode size exceeded"),
            // Geth has no code of its own for these
            (-32603, "max fee per blob gas less than block blob gas fee: address 0x12"),
            (-32603, "blob transaction missing blob hashes"),
            (-32603, "blob transaction has too many blobs: have 9, max 6"),
            (-32603, "blob 0 has invalid hash version"),
            (-32603, "EIP-7702 transaction with empty auth list (sender 0x12)"),
            (-32603, "nonce has max value: address 0x12, nonce: 18446744073709551615"),
        ] {
            let error = UpstreamError::RpcError(code, message.into(), None);
            assert_eq!(error.rpc_category(), Some(RpcErrorCategory::ExecutionError), "{message}");
            assert!(!error.should_penalize_upstream(), "{message}");
            assert!(!error.should_try_next_upstream("eth_simulateV1"), "{message}");
        }
    }

    #[test]
    fn test_errors_about_transactions() {
        let error = |message: &str| UpstreamError::RpcError(-32000, message.to_string(), None);
        for message in ["already known", "AlreadyKnown", "Known transaction: 0x12"] {
            assert!(error(message).is_already_known(), "{message}");
            assert!(!error(message).should_try_next_upstream("eth_call"), "{message}");
        }
        for message in ["unknown transaction type", "nonce too low", "header not found"] {
            assert!(!error(message).is_already_known(), "{message}");
        }
        for message in ["Nonce too low", "OldNonce, Current nonce: 5", "nonce is too low"] {
            assert!(error(message).is_nonce_too_low(), "{message}");
            assert!(!error(message).should_try_next_upstream("eth_call"), "{message}");
        }
        assert!(!error("nonce too high").is_nonce_too_low());
        // Another provider can have a lower minimum price
        assert!(error("transaction underpriced").should_try_next_upstream("eth_call"));
    }

    #[test]
    fn test_should_try_next_upstream() {
        for error in [
            UpstreamError::Timeout,
            UpstreamError::ConnectionFailed("test".into()),
            UpstreamError::InvalidResponse("bad".into()),
            UpstreamError::CircuitBreakerOpen,
            UpstreamError::HttpError(503, String::new()),
            UpstreamError::HttpError(429, String::new()),
            UpstreamError::HttpError(401, String::new()),
            UpstreamError::RpcError(-32603, "Internal error".into(), None),
            UpstreamError::RpcError(-32005, "limit exceeded".into(), None),
            UpstreamError::RpcError(-32016, "over rate limit".into(), None),
            UpstreamError::RpcError(-32701, "Please specify an address".into(), None),
            UpstreamError::RpcError(-32602, "Log response size exceeded".into(), None),
            UpstreamError::RpcError(-32600, "limited to a 10 block range".into(), None),
            UpstreamError::RpcError(-32601, "method not found".into(), None),
        ] {
            assert!(error.should_try_next_upstream("eth_call"), "{error:?}");
        }
        for error in [
            UpstreamError::InvalidRequest("bad".into()),
            UpstreamError::ConcurrencyLimit("limit".into()),
            UpstreamError::ResponseTooLarge,
            UpstreamError::NoHealthyUpstreams,
            UpstreamError::HttpError(400, String::new()),
            UpstreamError::RpcError(-32600, "invalid request".into(), None),
            UpstreamError::RpcError(-32602, "invalid argument 0".into(), None),
            UpstreamError::RpcError(3, "execution reverted".into(), None),
        ] {
            assert!(!error.should_try_next_upstream("eth_call"), "{error:?}");
        }
    }

    #[test]
    fn test_next_upstream_after_an_answer_that_is_too_large() {
        for (method, expected) in [
            ("eth_getBalance", true),
            ("eth_sendRawTransaction", true),
            ("eth_blobBaseFee", true),
            ("eth_getBlockReceipts", false),
            ("eth_getLogs", false),
            ("eth_getBlockByNumber", false),
            ("eth_getTransactionReceipt", false),
        ] {
            let error = UpstreamError::ResponseTooLarge;
            assert_eq!(error.should_try_next_upstream(method), expected, "{method}");
        }
        assert!(
            !UpstreamError::InvalidRequest("bad".into()).should_try_next_upstream("eth_chainId")
        );
    }

    #[test]
    fn test_or_more_useful() {
        let refused = || UpstreamError::RpcError(-32000, "block range is too large".into(), None);
        for (first, second, expected) in [
            (UpstreamError::NoHealthyUpstreams, UpstreamError::CircuitBreakerOpen, "breaker"),
            (UpstreamError::Timeout, UpstreamError::CircuitBreakerOpen, "timeout"),
            (UpstreamError::Timeout, UpstreamError::HttpError(503, "down".into()), "down"),
            (UpstreamError::Timeout, refused(), "range"),
            (refused(), UpstreamError::Timeout, "range"),
            (UpstreamError::ResponseTooLarge, UpstreamError::Timeout, "toolarge"),
        ] {
            let error = format!("{:?}", first.or_more_useful(second)).to_lowercase();
            assert!(error.contains(expected), "{error} should contain {expected}");
        }
    }

    #[test]
    fn test_rpc_error_category_is_transient() {
        // Transient categories
        assert!(RpcErrorCategory::RateLimit.is_transient());
        assert!(RpcErrorCategory::ProviderError.is_transient());

        // Non-transient categories
        assert!(!RpcErrorCategory::ClientError.is_transient());
        assert!(!RpcErrorCategory::ParseError.is_transient());
        assert!(!RpcErrorCategory::ExecutionError.is_transient());
    }

    #[test]
    fn test_rpc_error_category_should_penalize_upstream() {
        // Should penalize
        assert!(RpcErrorCategory::ProviderError.should_penalize_upstream());
        assert!(RpcErrorCategory::ParseError.should_penalize_upstream());

        // Should not penalize
        assert!(!RpcErrorCategory::ClientError.should_penalize_upstream());
        assert!(!RpcErrorCategory::RateLimit.should_penalize_upstream());
        assert!(!RpcErrorCategory::ExecutionError.should_penalize_upstream());
    }

    #[test]
    fn test_rpc_error_category_should_trigger_circuit_breaker() {
        // Should trigger
        assert!(RpcErrorCategory::ProviderError.should_trigger_circuit_breaker());
        assert!(RpcErrorCategory::ParseError.should_trigger_circuit_breaker());

        // Should not trigger
        assert!(!RpcErrorCategory::ClientError.should_trigger_circuit_breaker());
        assert!(!RpcErrorCategory::RateLimit.should_trigger_circuit_breaker());
        assert!(!RpcErrorCategory::ExecutionError.should_trigger_circuit_breaker());
    }

    #[test]
    fn test_rpc_error_category_as_str() {
        assert_eq!(RpcErrorCategory::ClientError.as_str(), "client_error");
        assert_eq!(RpcErrorCategory::ProviderError.as_str(), "provider_error");
        assert_eq!(RpcErrorCategory::RateLimit.as_str(), "rate_limit");
        assert_eq!(RpcErrorCategory::ParseError.as_str(), "parse_error");
        assert_eq!(RpcErrorCategory::ExecutionError.as_str(), "execution_error");
        assert_eq!(RpcErrorCategory::RequestError.as_str(), "request_error");
    }

    #[test]
    fn test_upstream_error_rpc_category() {
        // Client error
        let err = UpstreamError::RpcError(-32600, "Invalid Request".to_string(), None);
        assert_eq!(err.rpc_category(), Some(RpcErrorCategory::ClientError));

        // Provider error
        let err = UpstreamError::RpcError(-32603, "Internal error".to_string(), None);
        assert_eq!(err.rpc_category(), Some(RpcErrorCategory::ProviderError));

        // Rate limit
        let err = UpstreamError::RpcError(-32005, "Limit exceeded".to_string(), None);
        assert_eq!(err.rpc_category(), Some(RpcErrorCategory::RateLimit));

        // Execution error
        let err = UpstreamError::RpcError(-32000, "execution reverted".to_string(), None);
        assert_eq!(err.rpc_category(), Some(RpcErrorCategory::ExecutionError));

        // Non-RPC error
        assert_eq!(UpstreamError::Timeout.rpc_category(), None);
    }

    #[test]
    fn test_transient_errors() {
        // Transient errors
        assert!(UpstreamError::Timeout.is_transient());
        assert!(UpstreamError::ConnectionFailed("test".into()).is_transient());
        assert!(UpstreamError::HttpError(500, "Internal Server Error".into()).is_transient());
        assert!(UpstreamError::HttpError(502, "Bad Gateway".into()).is_transient());
        assert!(UpstreamError::HttpError(503, "Service Unavailable".into()).is_transient());
        assert!(UpstreamError::HttpError(429, "Too Many Requests".into()).is_transient());
        assert!(UpstreamError::CircuitBreakerOpen.is_transient());

        // Non-transient errors
        assert!(!UpstreamError::InvalidRequest("bad".into()).is_transient());
        assert!(!UpstreamError::InvalidResponse("bad".into()).is_transient());
        assert!(!UpstreamError::HttpError(400, "Bad Request".into()).is_transient());
        assert!(!UpstreamError::HttpError(404, "Not Found".into()).is_transient());
        assert!(!UpstreamError::RpcError(-32600, "Invalid Request".into(), None).is_transient());

        // RPC errors - transient
        assert!(UpstreamError::RpcError(-32005, "Limit exceeded".into(), None).is_transient());
        assert!(UpstreamError::RpcError(-32603, "Internal error".into(), None).is_transient());

        // RPC errors - non-transient
        assert!(!UpstreamError::RpcError(-32600, "Invalid Request".into(), None).is_transient());
        assert!(!UpstreamError::RpcError(-32000, "execution reverted".into(), None).is_transient());
    }

    #[test]
    fn test_permanent_errors() {
        // Permanent errors
        assert!(UpstreamError::InvalidRequest("bad".into()).is_permanent());
        assert!(UpstreamError::InvalidResponse("bad".into()).is_permanent());
        assert!(UpstreamError::HttpError(400, "Bad Request".into()).is_permanent());
        assert!(UpstreamError::HttpError(401, "Unauthorized".into()).is_permanent());
        assert!(UpstreamError::HttpError(403, "Forbidden".into()).is_permanent());
        assert!(UpstreamError::HttpError(404, "Not Found".into()).is_permanent());
        assert!(UpstreamError::RpcError(-32600, "Invalid Request".into(), None).is_permanent());

        // Non-permanent errors
        assert!(!UpstreamError::Timeout.is_permanent());
        assert!(!UpstreamError::HttpError(500, "Internal Server Error".into()).is_permanent());
        assert!(!UpstreamError::HttpError(429, "Too Many Requests".into()).is_permanent());
        assert!(!UpstreamError::CircuitBreakerOpen.is_permanent());

        // RPC errors - permanent
        assert!(UpstreamError::RpcError(-32600, "Invalid Request".into(), None).is_permanent());
        assert!(UpstreamError::RpcError(-32601, "Method not found".into(), None).is_permanent());
        assert!(UpstreamError::RpcError(-32000, "execution reverted".into(), None).is_permanent());

        // RPC errors - non-permanent (transient)
        assert!(!UpstreamError::RpcError(-32005, "Limit exceeded".into(), None).is_permanent());
        assert!(!UpstreamError::RpcError(-32603, "Internal error".into(), None).is_permanent());
    }

    #[test]
    fn test_penalize_upstream() {
        // Should penalize
        assert!(UpstreamError::Timeout.should_penalize_upstream());
        assert!(UpstreamError::ConnectionFailed("test".into()).should_penalize_upstream());
        assert!(UpstreamError::InvalidResponse("bad".into()).should_penalize_upstream());
        assert!(UpstreamError::HttpError(500, "Internal Server Error".into())
            .should_penalize_upstream());
        assert!(UpstreamError::HttpError(502, "Bad Gateway".into()).should_penalize_upstream());

        // Should not penalize (client errors)
        assert!(!UpstreamError::InvalidRequest("bad".into()).should_penalize_upstream());
        assert!(!UpstreamError::ResponseTooLarge.should_penalize_upstream());
        assert!(!UpstreamError::HttpError(400, "Bad Request".into()).should_penalize_upstream());
        assert!(
            !UpstreamError::HttpError(429, "Too Many Requests".into()).should_penalize_upstream()
        );
        assert!(!UpstreamError::RpcError(-32600, "Invalid Request".into(), None)
            .should_penalize_upstream());

        // RPC errors - should penalize (provider errors)
        assert!(UpstreamError::RpcError(-32603, "Internal error".into(), None)
            .should_penalize_upstream());
        assert!(
            UpstreamError::RpcError(-32001, "Server error".into(), None).should_penalize_upstream()
        );

        // RPC errors - should not penalize (client/execution/rate limit)
        assert!(!UpstreamError::RpcError(-32600, "Invalid Request".into(), None)
            .should_penalize_upstream());
        assert!(!UpstreamError::RpcError(-32005, "Limit exceeded".into(), None)
            .should_penalize_upstream());
        assert!(!UpstreamError::RpcError(-32000, "execution reverted".into(), None)
            .should_penalize_upstream());
    }
}
