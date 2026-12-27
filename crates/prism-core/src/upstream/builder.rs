//! Builder pattern for constructing `UpstreamManager` with flexible configuration.

use super::{
    answers::AnswerChecks,
    consensus::{ConsensusConfig, ConsensusEngine},
    dynamic_registry::DynamicUpstreamRegistry,
    hedging::{HedgeConfig, HedgeExecutor},
    http_client::{HttpClient, HttpClientConfig},
    load_balancer::LoadBalancer,
    manager::{UpstreamManager, UpstreamManagerConfig},
    router::{RoutingContext, SmartRouter},
    scoring::{ScoringConfig, ScoringEngine},
};
use crate::{
    chain::ChainState,
    config::AppConfig,
    verification::{VerificationConfig, Verifier},
};
use std::{path::PathBuf, sync::Arc};
use thiserror::Error;
use tokio::sync::RwLock;

/// Errors that can occur during upstream manager construction.
#[derive(Debug, Error)]
pub enum BuilderError {
    /// HTTP client initialization failed
    #[error("Failed to initialize HTTP client: {0}")]
    HttpClientInit(String),

    /// `ChainState` is required but was not provided
    #[error("`ChainState` is required but was not provided")]
    MissingChainState,
}

/// Builder for constructing an `UpstreamManager`.
///
/// Provides a fluent API for configuring upstream management with
/// various routing strategies, concurrency limits, and features.
///
/// # Examples
///
/// ```no_run
/// # use prism_core::{upstream::UpstreamManagerBuilder, chain::ChainState};
/// # use std::sync::Arc;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let chain_state = Arc::new(ChainState::new());
///
/// let manager = UpstreamManagerBuilder::new()
///     .chain_state(chain_state)
///     .concurrency_limit(1000)
///     .enable_scoring()
///     .enable_hedging()
///     .build()?;
/// # Ok(())
/// # }
/// ```
pub struct UpstreamManagerBuilder {
    chain_state: Option<Arc<ChainState>>,
    http_client_config: HttpClientConfig,
    config: UpstreamManagerConfig,
    scoring_config: ScoringConfig,
    hedge_config: HedgeConfig,
    consensus_config: ConsensusConfig,
    verification_config: VerificationConfig,
    router: Option<Arc<SmartRouter>>,
    dynamic_storage_path: Option<PathBuf>,
}

impl UpstreamManagerBuilder {
    /// Creates a new builder with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            chain_state: None,
            http_client_config: HttpClientConfig::default(),
            config: UpstreamManagerConfig::default(),
            scoring_config: ScoringConfig::default(),
            hedge_config: HedgeConfig::default(),
            consensus_config: ConsensusConfig::default(),
            verification_config: VerificationConfig::default(),
            router: None,
            dynamic_storage_path: None,
        }
    }

    #[must_use]
    pub fn chain_state(mut self, chain_state: Arc<ChainState>) -> Self {
        self.chain_state = Some(chain_state);
        self
    }

    /// Sets HTTP client concurrency limit (default: 1000).
    #[must_use]
    pub fn concurrency_limit(mut self, limit: usize) -> Self {
        self.http_client_config.concurrent_limit = limit;
        self
    }

    /// Sets the largest answer of an upstream that is read, in bytes (default: 512 MB).
    #[must_use]
    pub fn max_response_size(mut self, bytes: usize) -> Self {
        self.http_client_config.max_response_size = bytes;
        self
    }

    #[must_use]
    pub fn config(mut self, config: UpstreamManagerConfig) -> Self {
        self.config = config;
        self
    }

    #[must_use]
    pub fn enable_scoring(mut self) -> Self {
        self.scoring_config.enabled = true;
        self
    }

    #[must_use]
    pub fn scoring_config(mut self, config: ScoringConfig) -> Self {
        self.scoring_config = config;
        self
    }

    #[must_use]
    pub fn enable_hedging(mut self) -> Self {
        self.hedge_config.enabled = true;
        self
    }

    #[must_use]
    pub fn hedge_config(mut self, config: HedgeConfig) -> Self {
        self.hedge_config = config;
        self
    }

    #[must_use]
    pub fn enable_consensus(mut self) -> Self {
        self.consensus_config.enabled = true;
        self
    }

    #[must_use]
    pub fn consensus_config(mut self, config: ConsensusConfig) -> Self {
        self.consensus_config = config;
        self
    }

    /// Sets whether answers are checked against their hashes (default: enabled).
    #[must_use]
    pub fn verification_config(mut self, config: VerificationConfig) -> Self {
        self.verification_config = config;
        self
    }

    /// Uses the hedging, scoring, consensus and verification settings of the application, and its
    /// limit for the size of responses.
    #[must_use]
    pub fn routing_config(self, config: &AppConfig) -> Self {
        self.hedge_config(config.hedging.clone())
            .scoring_config(config.scoring.clone())
            .consensus_config(config.consensus.clone())
            .verification_config(config.verification.clone())
            .max_response_size(config.max_response_size())
    }

    /// Sets custom `SmartRouter` instance (default: creates new `SmartRouter`).
    #[must_use]
    pub fn router(mut self, router: Arc<SmartRouter>) -> Self {
        self.router = Some(router);
        self
    }

    /// Sets the storage path for dynamic upstreams persistence.
    ///
    /// If set, dynamic upstreams are stored in this file after every change.
    /// `UpstreamManager::restore_dynamic_upstreams` loads them after a restart.
    #[must_use]
    pub fn dynamic_storage_path(mut self, path: PathBuf) -> Self {
        self.dynamic_storage_path = Some(path);
        self
    }

    /// Builds the `UpstreamManager`.
    ///
    /// # Errors
    ///
    /// Returns `BuilderError::MissingChainState` if chain state was not provided.
    /// Returns `BuilderError::HttpClientInit` if HTTP client initialization fails.
    pub fn build(self) -> Result<UpstreamManager, BuilderError> {
        let chain_state = self.chain_state.ok_or(BuilderError::MissingChainState)?;

        #[allow(clippy::expect_used)]
        let http_client = Arc::new(
            HttpClient::with_config(self.http_client_config)
                .map_err(|e| BuilderError::HttpClientInit(e.to_string()))?,
        );

        let verifier = Arc::new(Verifier::new(&self.verification_config));
        let scoring_engine = Arc::new(ScoringEngine::new(self.scoring_config, chain_state.clone()));
        let answer_checks = AnswerChecks::new(verifier).with_scoring(scoring_engine.clone());
        let load_balancer =
            Arc::new(LoadBalancer::new().with_answer_checks(Arc::new(answer_checks)));
        let hedge_executor = Arc::new(HedgeExecutor::new(self.hedge_config));
        let consensus_engine = Arc::new(ConsensusEngine::new(self.consensus_config));

        // Create dynamic upstream registry
        let dynamic_registry = Arc::new(DynamicUpstreamRegistry::new(self.dynamic_storage_path));

        // Create routing context
        let routing_context = Arc::new(RoutingContext::new(
            load_balancer.clone(),
            scoring_engine.clone(),
            consensus_engine.clone(),
            hedge_executor.clone(),
            chain_state,
        ));

        // Use provided router or default to SmartRouter
        let router = self.router.unwrap_or_else(|| Arc::new(SmartRouter::new()));

        Ok(UpstreamManager::new_with_router(
            load_balancer,
            Arc::new(RwLock::new(self.config)),
            http_client,
            hedge_executor,
            scoring_engine,
            consensus_engine,
            routing_context,
            router,
            dynamic_registry,
        ))
    }
}

impl Default for UpstreamManagerBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_builder_requires_chain_state() {
        let result = UpstreamManagerBuilder::new().build();
        assert!(result.is_err());
        assert!(matches!(result, Err(BuilderError::MissingChainState)));
    }

    #[test]
    fn test_builder_basic() {
        let chain_state = Arc::new(ChainState::new());
        let result = UpstreamManagerBuilder::new().chain_state(chain_state).build();
        assert!(result.is_ok());
    }

    #[test]
    fn test_builder_with_features() {
        let chain_state = Arc::new(ChainState::new());
        let result = UpstreamManagerBuilder::new()
            .chain_state(chain_state)
            .enable_scoring()
            .enable_hedging()
            .enable_consensus()
            .concurrency_limit(500)
            .build();
        assert!(result.is_ok());
    }

    #[test]
    fn test_builder_with_custom_configs() {
        let chain_state = Arc::new(ChainState::new());

        let scoring_config = ScoringConfig { enabled: true, ..Default::default() };
        let hedge_config = HedgeConfig { enabled: true, ..Default::default() };

        let result = UpstreamManagerBuilder::new()
            .chain_state(chain_state)
            .scoring_config(scoring_config)
            .hedge_config(hedge_config)
            .build();

        assert!(result.is_ok());
    }

    #[test]
    fn test_size_limit_of_the_application_is_used() {
        let mut config = AppConfig::default();
        config.upstreams.max_response_size_mb = 2;

        let builder = UpstreamManagerBuilder::new().routing_config(&config);
        assert_eq!(builder.http_client_config.max_response_size, 2 * 1024 * 1024);
    }
}
