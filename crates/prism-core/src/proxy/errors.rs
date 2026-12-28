use crate::{middleware::validation::ValidationError, upstream::errors::UpstreamError};

#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    /// The parameters are missing or malformed.
    #[error("Invalid params: {0}")]
    InvalidParams(String),

    #[error("Method not supported: {0}")]
    MethodNotSupported(String),

    #[error("Rate limited")]
    RateLimited,

    #[error("Validation error: {0}")]
    Validation(ValidationError),

    /// Preserves concrete `UpstreamError` type for retry/fallback decisions.
    #[error("Upstream error: {0}")]
    Upstream(#[from] UpstreamError),

    #[error("Internal error: {0}")]
    Internal(String),
}

impl ProxyError {
    /// Returns the JSON-RPC error code that tells a client what went wrong.
    #[must_use]
    pub fn json_rpc_code(&self) -> i32 {
        match self {
            // As for a block range that is too large, the client has to ask for less
            Self::InvalidParams(_) | Self::Upstream(UpstreamError::ResponseTooLarge) => -32602,
            Self::MethodNotSupported(_) => -32601,
            Self::RateLimited => -32005,
            Self::Validation(e) => match e {
                ValidationError::InvalidVersion(_) => -32600,
                ValidationError::InvalidMethod(_) | ValidationError::MethodNotAllowed(_) => -32601,
                ValidationError::InvalidBlockParameter(_) |
                ValidationError::InvalidBlockRange { .. } |
                ValidationError::BlockRangeTooLarge(_) |
                ValidationError::TooManyTopics(_) |
                ValidationError::InvalidBlockHash => -32602,
            },
            Self::Upstream(_) | Self::Internal(_) => -32603,
        }
    }

    /// Returns the HTTP status for a single request that failed.
    ///
    /// Clients and load balancers repeat requests with a 5xx status, or send them to another
    /// server, but not those with a 4xx status.
    #[must_use]
    pub fn http_status(&self) -> u16 {
        match self {
            Self::InvalidParams(_) | Self::MethodNotSupported(_) | Self::Validation(_) => 400,
            Self::RateLimited => 429,
            Self::Internal(_) => 500,
            Self::Upstream(error) => match error {
                UpstreamError::NoHealthyUpstreams |
                UpstreamError::CircuitBreakerOpen |
                UpstreamError::ConcurrencyLimit(_) => 503,
                UpstreamError::ConsensusFailure(_) |
                UpstreamError::HashMismatch(_) |
                UpstreamError::NoMatchingAnswer(_) => 502,
                error if error.is_timeout() => 504,
                // The client has not sent too many requests, but Prism to the provider
                error if error.is_rate_limit() => 503,
                error if error.should_penalize_upstream() => 502,
                // The request itself is the reason, for example if the answer is too large
                _ => 400,
            },
        }
    }
}

impl From<ValidationError> for ProxyError {
    fn from(err: ValidationError) -> Self {
        Self::Validation(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_errors_of_the_request_have_a_4xx_status() {
        for (error, status) in [
            (UpstreamError::NoHealthyUpstreams, 503),
            (UpstreamError::CircuitBreakerOpen, 503),
            (UpstreamError::ConcurrencyLimit("too many".into()), 503),
            (UpstreamError::HttpError(429, String::new()), 503),
            (UpstreamError::Timeout, 504),
            (UpstreamError::HttpError(504, String::new()), 504),
            (UpstreamError::ConnectionFailed("refused".into()), 502),
            (UpstreamError::HttpError(401, String::new()), 502),
            (UpstreamError::InvalidResponse("no JSON".into()), 502),
            (UpstreamError::ConsensusFailure("no agreement".into()), 502),
            (UpstreamError::NoMatchingAnswer(5), 502),
            (UpstreamError::HttpError(400, String::new()), 400),
            (UpstreamError::ResponseTooLarge, 400),
        ] {
            let error = ProxyError::Upstream(error);
            assert_eq!(error.http_status(), status, "{error}");
        }
        assert_eq!(ProxyError::Internal(String::new()).http_status(), 500);
        assert_eq!(ProxyError::InvalidParams(String::new()).http_status(), 400);
    }
}
