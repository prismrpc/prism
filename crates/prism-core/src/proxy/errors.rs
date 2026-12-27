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
}

impl From<ValidationError> for ProxyError {
    fn from(err: ValidationError) -> Self {
        Self::Validation(err)
    }
}
