//! Application configuration with layered loading.
//!
//! # Configuration Hierarchy
//!
//! Configuration is loaded in this order (later overrides earlier):
//!
//! 1. **Compiled defaults**: Hardcoded in struct `Default` implementations
//! 2. **Config file**: TOML file specified by `PRISM_CONFIG` env var
//! 3. **Environment variables**: `PRISM_*` env vars override specific fields
//!
//! Text values in the file can contain other environment variables as `${NAME}`, so that secrets do
//! not have to be in it.
//!
//! # Configuration Sections
//!
//! - [`ServerConfig`]: HTTP server settings (bind address, concurrency)
//! - [`UpstreamProvider`]: RPC endpoint definitions with weights and timeouts
//! - [`CacheConfig`]: Cache sizing and TTL settings
//! - [`AuthConfig`]: API key authentication settings
//! - [`MetricsConfig`]: Prometheus metrics endpoint
//! - [`LoggingConfig`]: Log level and format
//!
//! # Validation
//!
//! Configuration is validated at load time. Invalid configurations (e.g.,
//! zero cache sizes, invalid URLs) return errors rather than failing silently. Settings in the file
//! that Prism does not know are kept in [`AppConfig::unknown_settings`] and cause a warning.
//!
//! # Example
//!
//! ```toml
//! [server]
//! bind_address = "0.0.0.0"
//! bind_port = 3030
//! max_concurrent_requests = 1000
//!
//! [[upstreams.providers]]
//! name = "infura"
//! chain_id = 1
//! https_url = "https://eth-mainnet.example.com"
//! weight = 100
//! timeout_seconds = 5
//! ```

mod unknown;
mod variables;

use crate::{
    cache::CacheManagerConfig,
    light_client::LightClientConfig,
    types::UpstreamConfig,
    upstream::{
        http_client::DEFAULT_MAX_RESPONSE_SIZE_MB, ConsensusConfig, HedgeConfig, ScoringConfig,
    },
    utils::{is_masked_url, MASKED},
    verification::{VerificationConfig, MAINNET},
};
use config::{Config, ConfigError, Environment, File};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};
use tracing::{error, info, warn};
pub use variables::escape as escape_variables;

/// HTTP server configuration settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// IP address to bind the server to. Defaults to `127.0.0.1`.
    #[serde(default = "default_bind_address")]
    pub bind_address: String,

    /// Port number to listen on. Must be greater than 0. Defaults to `3030`.
    pub bind_port: u16,

    /// Maximum number of concurrent RPC requests the server can handle. Defaults to `100`.
    #[serde(default = "default_max_concurrent_requests")]
    pub max_concurrent_requests: usize,

    /// Request timeout in seconds. Defaults to `90`, so that a request that times out at one
    /// provider can still be sent to another one.
    #[serde(default = "default_request_timeout_seconds")]
    pub request_timeout_seconds: u64,
}

fn default_bind_address() -> String {
    "127.0.0.1".to_string()
}

fn default_max_concurrent_requests() -> usize {
    1000
}

fn default_request_timeout_seconds() -> u64 {
    90
}

/// Configuration for a single upstream RPC provider.
///
/// Defines connection details, load balancing weight, timeouts, and circuit breaker settings
/// for an individual Ethereum RPC endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamProvider {
    /// Human-readable identifier for this provider (e.g., "infura", "alchemy").
    pub name: String,

    /// Ethereum chain ID this provider serves (e.g., `1` for mainnet, `11155111` for Sepolia).
    pub chain_id: u64,

    /// HTTPS endpoint URL. Must start with `http` or `https`.
    pub https_url: String,

    /// Optional WebSocket endpoint URL for subscriptions. Must start with `ws` or `wss` if
    /// provided.
    #[serde(default)]
    pub wss_url: Option<String>,

    /// Load balancing weight for this provider. The one with the lowest response time divided by
    /// its weight gets the requests. Defaults to `1`.
    #[serde(default = "default_weight")]
    pub weight: u32,

    /// Request timeout in seconds for this provider. Defaults to `30`.
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u64,

    /// Number of consecutive failures before opening the circuit breaker. Defaults to `2`.
    #[serde(default = "default_circuit_breaker_threshold")]
    pub circuit_breaker_threshold: u32,

    /// Seconds to wait before attempting to close an open circuit breaker. Defaults to `1`.
    #[serde(default = "default_circuit_breaker_timeout_seconds")]
    pub circuit_breaker_timeout_seconds: u64,
}

fn default_weight() -> u32 {
    1
}

fn default_timeout_seconds() -> u64 {
    30
}

fn default_circuit_breaker_threshold() -> u32 {
    2
}

fn default_circuit_breaker_timeout_seconds() -> u64 {
    1
}

/// Container for all upstream RPC provider configurations.
///
/// Must contain at least one provider for the application to function.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamsConfig {
    /// Largest answer of a provider that Prism reads, in MB. Compressed answers count with their
    /// unpacked size. The client gets an error instead of a larger one. Defaults to `512`.
    #[serde(default = "default_max_response_size_mb")]
    pub max_response_size_mb: usize,

    /// List of configured upstream RPC providers. Cannot be empty.
    pub providers: Vec<UpstreamProvider>,
}

fn default_max_response_size_mb() -> usize {
    DEFAULT_MAX_RESPONSE_SIZE_MB
}

/// Health check configuration for monitoring upstream provider availability.
///
/// Health checks use `eth_blockNumber` calls to verify upstream endpoints are responsive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthCheckConfig {
    /// Interval between health checks in seconds. Must be greater than 0. Defaults to `60`.
    pub interval_seconds: u64,
}

/// API key authentication configuration.
///
/// When enabled, requires valid API keys stored in the configured database
/// for all incoming RPC requests.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    /// Whether authentication is required. Defaults to `false`.
    pub enabled: bool,

    /// `SQLite` database URL for storing API keys. Defaults to `sqlite://./db/auth.db`.
    pub database_url: String,
}

/// Prometheus metrics export configuration.
///
/// When enabled, metrics are exposed at `/metrics` on the port of the RPC server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MetricsConfig {
    /// Whether `/metrics` is available. Defaults to `true`.
    pub enabled: bool,

    /// Has no effect. Only read to warn about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prometheus_port: Option<u16>,
}

/// Values that `logging.level` accepts.
const LOG_LEVELS: [&str; 6] = ["trace", "debug", "info", "warn", "error", "off"];

/// Application logging configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    /// Log level of Prism: `"trace"`, `"debug"`, `"info"`, `"warn"`, `"error"` or `"off"`.
    /// Defaults to `"info"`. The environment variable `RUST_LOG` has priority.
    pub level: String,

    /// Output format: `"json"` or `"pretty"`. Defaults to `"pretty"`.
    pub format: String,
}

/// Admin API server configuration.
///
/// The admin API runs on a separate HTTP server (different port) in the same process,
/// allowing monitoring and management of the Prism RPC server without affecting RPC traffic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminConfig {
    /// Whether the admin API is enabled. Defaults to `false`.
    #[serde(default)]
    pub enabled: bool,

    /// IP address to bind the admin server to. Defaults to `127.0.0.1` (localhost only).
    #[serde(default = "default_admin_bind_address")]
    pub bind_address: String,

    /// Port number for the admin server. Defaults to `3031`.
    #[serde(default = "default_admin_port")]
    pub port: u16,

    /// Instance name for identification in multi-instance deployments.
    #[serde(default = "default_instance_name")]
    pub instance_name: String,

    /// Optional Prometheus server URL for querying historical metrics.
    /// If not set, metrics endpoints will return empty data.
    /// Example: `http://localhost:9090`
    #[serde(default)]
    pub prometheus_url: Option<String>,

    /// Labels that this server has in Prometheus, for example `instance = "prism-1:3030"`.
    /// Necessary if Prometheus has the metrics of several Prism servers. Otherwise the admin API
    /// adds up their numbers.
    #[serde(default)]
    pub prometheus_labels: BTreeMap<String, String>,

    /// Whether the admin server also has the admin UI, at `/ui/`. Defaults to `true`.
    #[serde(default = "default_ui_enabled")]
    pub ui_enabled: bool,

    /// Optional admin authentication token.
    /// If `Some(token)`, admin API requests must include the `X-Admin-Token` header with a
    /// matching value, or an API key with admin scope if API keys are enabled.
    /// If `None` and API keys are disabled too, the admin API does not require authentication
    /// (development mode).
    #[serde(default)]
    pub admin_token: Option<String>,

    /// Maximum tokens per bucket for rate limiting (burst capacity).
    /// `0` disables rate limiting. Defaults to `100`.
    #[serde(default = "default_rate_limit_max_tokens")]
    pub rate_limit_max_tokens: Option<u32>,

    /// Tokens refilled per second for rate limiting (sustained rate).
    /// Not used if rate limiting is disabled. Defaults to `10`.
    #[serde(default = "default_rate_limit_refill_rate")]
    pub rate_limit_refill_rate: Option<u32>,

    /// File in which upstreams are stored that were added via the admin API. Defaults to
    /// `db/dynamic_upstreams.json`. If it is empty, these upstreams are lost on restart.
    #[serde(default = "default_dynamic_upstreams_file")]
    pub dynamic_upstreams_file: String,

    /// File in which alert rules are stored. Defaults to `db/alert_rules.json`. If it is empty,
    /// the rules are lost on restart.
    #[serde(default = "default_alert_rules_file")]
    pub alert_rules_file: String,
}

/// Reads settings from variables with a single underscore after `PRISM`, such as
/// `PRISM_ADMIN__ADMIN_TOKEN`. Other variables, such as `PRISM_CONFIG`, are not settings.
fn single_underscore_variables(variables: impl Iterator<Item = (String, String)>) -> Environment {
    let settings = variables
        .filter(|(name, _)| {
            name.strip_prefix("PRISM_")
                .is_some_and(|key| !key.starts_with('_') && key.contains("__"))
        })
        .collect();
    Environment::with_prefix("PRISM")
        .prefix_separator("_")
        .separator("__")
        .source(Some(settings))
}

fn default_admin_bind_address() -> String {
    "127.0.0.1".to_string()
}

fn default_admin_port() -> u16 {
    3031
}

fn default_ui_enabled() -> bool {
    true
}

fn default_instance_name() -> String {
    hostname::get().map_or_else(|_| "prism".to_string(), |h| h.to_string_lossy().into_owned())
}

#[allow(clippy::unnecessary_wraps)]
fn default_rate_limit_max_tokens() -> Option<u32> {
    Some(100)
}

fn default_dynamic_upstreams_file() -> String {
    "db/dynamic_upstreams.json".to_string()
}

fn default_alert_rules_file() -> String {
    "db/alert_rules.json".to_string()
}

#[allow(clippy::unnecessary_wraps)]
fn default_rate_limit_refill_rate() -> Option<u32> {
    Some(10)
}

/// Caching system configuration.
///
/// Contains the main switch and advanced caching options via [`CacheManagerConfig`].
/// Supports block caching, transaction caching, and partial-range fulfillment for `eth_getLogs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    /// Whether caching is enabled. Defaults to `true`. If not, every request is sent to a
    /// provider.
    pub enabled: bool,

    /// Has no effect. Only read to warn about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_ttl_seconds: Option<u64>,

    /// Advanced cache manager settings for fine-grained control.
    #[serde(default)]
    pub manager_config: CacheManagerConfig,
}

/// Root application configuration containing all subsystem settings.
///
/// This is the primary configuration structure loaded from TOML files and environment variables.
/// Configuration is loaded with the `PRISM_` prefix for environment overrides using `__` as a
/// separator.
///
/// # Example
///
/// ```toml
/// environment = "production"
///
/// [server]
/// bind_port = 8080
/// max_concurrent_requests = 200
///
/// [[upstreams.providers]]
/// name = "infura"
/// chain_id = 1
/// https_url = "https://mainnet.infura.io/v3/YOUR_KEY"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Deployment environment (e.g., "development", "production"). Defaults to `"development"`.
    #[serde(default = "default_environment")]
    pub environment: String,

    /// HTTP server configuration.
    #[serde(default)]
    pub server: ServerConfig,

    /// Upstream RPC provider configuration.
    #[serde(default)]
    pub upstreams: UpstreamsConfig,

    /// Cache system configuration.
    #[serde(default)]
    pub cache: CacheConfig,

    /// Health check configuration.
    #[serde(default)]
    pub health_check: HealthCheckConfig,

    /// API key authentication configuration.
    #[serde(default)]
    pub auth: AuthConfig,

    /// Prometheus metrics configuration.
    #[serde(default)]
    pub metrics: MetricsConfig,

    /// Logging configuration.
    #[serde(default)]
    pub logging: LoggingConfig,

    /// Admin API configuration.
    #[serde(default)]
    pub admin: AdminConfig,

    /// Request hedging configuration for improving tail latency.
    #[serde(default)]
    pub hedging: HedgeConfig,

    /// Multi-factor scoring configuration for upstream selection.
    #[serde(default)]
    pub scoring: ScoringConfig,

    /// Consensus and data validation configuration.
    #[serde(default)]
    pub consensus: ConsensusConfig,

    /// Whether answers are checked against their hashes.
    #[serde(default)]
    pub verification: VerificationConfig,

    /// Whether the blocks of Ethereum mainnet are proven with the signatures of its validators.
    #[serde(default)]
    pub light_client: LightClientConfig,

    /// Paths of the settings in the file that Prism does not know, for example
    /// `upstreams.providers[0].wieght`. [`Self::validate`] logs a warning for each.
    #[serde(skip)]
    pub unknown_settings: Vec<String>,
}

fn default_environment() -> String {
    "development".to_string()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_address: "127.0.0.1".to_string(),
            bind_port: 3030,
            max_concurrent_requests: default_max_concurrent_requests(),
            request_timeout_seconds: default_request_timeout_seconds(),
        }
    }
}

impl Default for UpstreamsConfig {
    fn default() -> Self {
        Self {
            max_response_size_mb: default_max_response_size_mb(),
            providers: vec![
                UpstreamProvider {
                    name: "infura".to_string(),
                    chain_id: 1,
                    https_url: "https://mainnet.infura.io/v3/YOUR_API_KEY".to_string(),
                    wss_url: None,
                    weight: 1,
                    timeout_seconds: 30,
                    circuit_breaker_threshold: 2,
                    circuit_breaker_timeout_seconds: 1,
                },
                UpstreamProvider {
                    name: "alchemy".to_string(),
                    chain_id: 1,
                    https_url: "https://eth-mainnet.g.alchemy.com/v2/YOUR_API_KEY".to_string(),
                    wss_url: None,
                    weight: 1,
                    timeout_seconds: 30,
                    circuit_breaker_threshold: 2,
                    circuit_breaker_timeout_seconds: 1,
                },
            ],
        }
    }
}

impl Default for HealthCheckConfig {
    fn default() -> Self {
        Self { interval_seconds: 60 }
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        let project_root = std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join("db")
            .join("auth.db");

        Self { enabled: false, database_url: format!("sqlite://{}", project_root.display()) }
    }
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self { enabled: true, prometheus_port: None }
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self { level: "info".to_string(), format: "pretty".to_string() }
    }
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_address: default_admin_bind_address(),
            port: default_admin_port(),
            instance_name: default_instance_name(),
            prometheus_url: None,
            prometheus_labels: BTreeMap::new(),
            ui_enabled: default_ui_enabled(),
            admin_token: None,
            rate_limit_max_tokens: default_rate_limit_max_tokens(),
            rate_limit_refill_rate: default_rate_limit_refill_rate(),
            dynamic_upstreams_file: default_dynamic_upstreams_file(),
            alert_rules_file: default_alert_rules_file(),
        }
    }
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cache_ttl_seconds: None,
            manager_config: CacheManagerConfig::default(),
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            environment: "development".to_string(),
            server: ServerConfig::default(),
            upstreams: UpstreamsConfig::default(),
            cache: CacheConfig::default(),
            health_check: HealthCheckConfig::default(),
            auth: AuthConfig::default(),
            metrics: MetricsConfig::default(),
            logging: LoggingConfig::default(),
            admin: AdminConfig::default(),
            hedging: HedgeConfig::default(),
            scoring: ScoringConfig::default(),
            consensus: ConsensusConfig::default(),
            verification: VerificationConfig::default(),
            light_client: LightClientConfig::default(),
            unknown_settings: Vec::new(),
        }
    }
}

/// Removes the line of the file from a syntax error, because it can contain an API key or the admin
/// token. The error still has the position.
fn without_source_line(error: ConfigError) -> ConfigError {
    let ConfigError::FileParse { uri, cause } = error else {
        return error;
    };
    // The line is shown as `14 | text`, with `|` in the lines around it
    let is_source = |line: &str| {
        line.trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ')
            .starts_with('|')
    };
    let cause = cause.to_string();
    let lines: Vec<_> = cause
        .lines()
        .filter(|line| !is_source(line) && !line.trim().is_empty())
        .collect();
    let file = uri.map_or_default(|uri| format!(" in {uri}"));
    ConfigError::Message(lines.join(": ") + &file)
}

impl AppConfig {
    /// Loads configuration from a TOML file with environment variable overrides.
    ///
    /// Environment variables with the `PRISM__` prefix can override any configuration value.
    /// Use `__` as a separator for nested fields (e.g., `PRISM__SERVER__BIND_PORT=8080`). A single
    /// underscore after `PRISM` works as well (e.g., `PRISM_SERVER__BIND_PORT=8080`).
    ///
    /// `${NAME}` in a text value of the file is replaced with the environment variable `NAME`, for
    /// example for API keys in provider URLs. `$${` is a literal `${`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if the file cannot be read, parsed, or deserialized, or if it uses a
    /// variable that is missing or empty. If there is no such file, the defaults apply. See
    /// [`Self::from_existing_file`].
    pub fn from_file<P: AsRef<Path>>(config_path: P) -> Result<Self, ConfigError> {
        Self::read(config_path.as_ref(), false)
    }

    /// Like [`Self::from_file`], but the file has to exist.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if the file does not exist or cannot be read, parsed, or
    /// deserialized.
    pub fn from_existing_file<P: AsRef<Path>>(config_path: P) -> Result<Self, ConfigError> {
        Self::read(config_path.as_ref(), true)
    }

    fn read(config_path: &Path, is_required: bool) -> Result<Self, ConfigError> {
        let mut file = Config::builder()
            .add_source(File::with_name(&config_path.to_string_lossy()).required(is_required))
            .build()
            .map_err(without_source_line)?;
        let replaced = variables::replace(&mut file.cache, |name| std::env::var_os(name))?;
        let settings_in_file = file.cache.clone();

        let config_builder = Config::builder()
            .set_default("environment", "development")?
            .set_default("server.bind_address", "127.0.0.1")?
            .set_default("server.bind_port", 3030)?
            .set_default("server.max_concurrent_requests", 1000)?
            .set_default("server.request_timeout_seconds", default_request_timeout_seconds())?
            .set_default("health_check.interval_seconds", 60)?
            .set_default("cache.enabled", true)?
            .set_default("auth.enabled", false)?
            .set_default("metrics.enabled", true)?
            .set_default("logging.level", "info")?
            .set_default("logging.format", "pretty")?
            .add_source(file)
            .add_source(single_underscore_variables(std::env::vars_os().filter_map(
                |(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)),
            )))
            .add_source(Environment::with_prefix("PRISM").separator("__"))
            .build()?;

        unknown::deserialize(config_builder, &settings_in_file)
            .map_err(|error| replaced.hide_in(error))
    }

    /// Loads configuration from `config/config.toml` with fallback to defaults.
    ///
    /// The config file path can be overridden using the `PRISM_CONFIG` environment variable. Then
    /// the file has to exist.
    /// Environment variable overrides are supported via the `PRISM_` prefix.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if the configuration cannot be loaded or parsed.
    pub fn load() -> Result<Self, ConfigError> {
        match std::env::var("PRISM_CONFIG") {
            Ok(path) if !path.is_empty() => Self::from_existing_file(path),
            _ => Self::from_file("config/config.toml"),
        }
    }

    /// Converts upstream providers to the legacy [`UpstreamConfig`] format.
    ///
    /// This transformation is used internally to bridge between the new configuration
    /// structure and the existing upstream management code.
    #[must_use]
    pub fn to_legacy_upstreams(&self) -> Vec<UpstreamConfig> {
        self.upstreams
            .providers
            .iter()
            .map(|p| UpstreamConfig {
                url: p.https_url.clone(),
                name: Arc::from(p.name.as_str()),
                weight: p.weight,
                timeout_seconds: p.timeout_seconds,
                ws_url: p.wss_url.clone(),
                supports_websocket: p.wss_url.is_some(),
                circuit_breaker_threshold: p.circuit_breaker_threshold,
                circuit_breaker_timeout_seconds: p.circuit_breaker_timeout_seconds,
                chain_id: p.chain_id,
            })
            .collect()
    }

    /// Returns the parsed socket address for the HTTP server.
    ///
    /// Combines `server.bind_address` and `server.bind_port` into a [`SocketAddr`].
    ///
    /// # Errors
    ///
    /// Returns an error string if the address cannot be parsed into a valid [`SocketAddr`].
    ///
    /// [`SocketAddr`]: std::net::SocketAddr
    pub fn socket_addr(&self) -> Result<std::net::SocketAddr, String> {
        format!("{}:{}", self.server.bind_address, self.server.bind_port)
            .parse()
            .map_err(|_| {
                format!(
                    "Invalid socket address: {}:{}",
                    self.server.bind_address, self.server.bind_port
                )
            })
    }

    /// Returns the request timeout as a [`Duration`].
    ///
    /// Converts `server.request_timeout_seconds` to a [`Duration`] for use in timeout operations.
    #[must_use]
    pub fn request_timeout(&self) -> Duration {
        Duration::from_secs(self.server.request_timeout_seconds)
    }

    /// Returns the size of the largest answer of a provider that is read, in bytes.
    #[must_use]
    pub fn max_response_size(&self) -> usize {
        self.upstreams.max_response_size_mb.saturating_mul(1024 * 1024)
    }

    /// Returns the health check interval as a [`Duration`].
    ///
    /// Converts `health_check.interval_seconds` to a [`Duration`] for scheduling health checks.
    #[must_use]
    pub fn health_check_interval(&self) -> Duration {
        Duration::from_secs(self.health_check.interval_seconds)
    }

    /// Validates the configuration for correctness and consistency.
    ///
    /// Checks include:
    /// - At least one upstream provider is configured
    /// - All URLs are properly formatted
    /// - All providers have the same chain ID
    /// - The light client is only used for Ethereum mainnet
    /// - All numeric values are greater than zero where required
    /// - Logging level and format are known
    ///
    /// Settings that have no effect, for example because of a typing error, only cause a warning.
    ///
    /// # Errors
    ///
    /// Returns a descriptive error string if validation fails.
    pub fn validate(&self) -> Result<(), String> {
        for path in &self.unknown_settings {
            warn!("{}", unknown::describe(path));
        }

        self.validate_urls_are_not_masked()?;
        self.validate_providers()?;

        if self.cache.cache_ttl_seconds.is_some() {
            warn!("cache.cache_ttl_seconds has no effect and can be removed");
        }
        if self.metrics.prometheus_port.is_some() {
            warn!(
                "metrics.prometheus_port has no effect and can be removed, because /metrics is \
                 on the port of the RPC server"
            );
        }

        if self.health_check.interval_seconds == 0 {
            return Err("Health check interval must be greater than 0".to_string());
        }

        if self.cache.manager_config.log_cache.chunk_size == 0 {
            return Err("chunk_size of the log cache must be greater than 0".to_string());
        }

        if self.server.max_concurrent_requests == 0 {
            return Err("Max concurrent requests must be greater than 0".to_string());
        }

        if self.server.request_timeout_seconds == 0 {
            return Err("Request timeout must be greater than 0".to_string());
        }
        let slowest_provider = self.upstreams.providers.iter().map(|p| p.timeout_seconds).max();
        if slowest_provider.is_some_and(|timeout| self.server.request_timeout_seconds <= timeout) {
            warn!(
                request_timeout_seconds = self.server.request_timeout_seconds,
                "server.request_timeout_seconds is not longer than timeout_seconds of a provider, \
                 so a request that times out there cannot be sent to another provider"
            );
        }

        self.hedging.validate()?;
        self.scoring.validate()?;
        self.consensus.validate()?;
        if self.hedging.enabled && self.scoring.enabled {
            info!("hedging is not used, because scoring is enabled and has priority");
        }
        if self.consensus.enabled && self.upstreams.providers.len() < self.consensus.min_count {
            warn!(
                providers = self.upstreams.providers.len(),
                min_count = self.consensus.min_count,
                "there are fewer providers than consensus.min_count, so there is never a consensus"
            );
        }

        self.validate_verification()?;
        self.validate_light_client()?;

        if self.server.bind_port == 0 {
            return Err("Bind port must be greater than 0".to_string());
        }

        if !LOG_LEVELS.iter().any(|level| self.logging.level.eq_ignore_ascii_case(level)) {
            return Err(format!("Logging level must be one of {}", LOG_LEVELS.join(", ")));
        }

        if !["json", "pretty"].contains(&self.logging.format.as_str()) {
            return Err("Logging format must be 'json' or 'pretty'".to_string());
        }

        // Security warning: Admin API enabled without authentication
        if self.admin.enabled &&
            self.admin.admin_token.is_none() &&
            !self.auth.enabled &&
            self.environment != "development" &&
            self.environment != "test"
        {
            warn!(
                "SECURITY WARNING: Admin API is enabled without authentication! \
                 Set PRISM_ADMIN__ADMIN_TOKEN environment variable to secure the admin API."
            );
        }

        for label in self.admin.prometheus_labels.keys() {
            let is_valid = !label.starts_with(|c: char| c.is_ascii_digit()) &&
                label.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if label.is_empty() || !is_valid {
                return Err(format!("'{label}' in admin.prometheus_labels is not a label name"));
            }
        }

        // Validate admin token is not empty if set
        if let Some(ref token) = self.admin.admin_token {
            if token.trim().is_empty() {
                return Err("Admin token cannot be empty".to_string());
            }
            if token == MASKED {
                return Err(
                    "Admin token is masked, as in a configuration export. Set the real token"
                        .to_string(),
                );
            }
            if token.len() < 16 {
                warn!(
                    "Admin token is shorter than recommended minimum of 16 characters. \
                     Consider using a longer, more secure token."
                );
            }
        }

        Ok(())
    }

    fn validate_verification(&self) -> Result<(), String> {
        if self.consensus.enabled && self.consensus.compare_hashes && !self.verification.enabled {
            return Err("consensus.compare_hashes needs verification.enabled = true, because the \
                        content of an answer is compared with the hash"
                .to_string());
        }
        let VerificationConfig { enabled, receipts, logs, max_log_blocks, .. } = self.verification;
        if enabled && (receipts || logs) && !self.cache.enabled {
            return Err("verification.receipts and verification.logs need cache.enabled = true, \
                        because each check requests a whole block"
                .to_string());
        }
        let methods = &self.consensus.methods;
        let needs_agreement = |method: &str| methods.iter().any(|other| other == method);
        let replaces_agreement = (receipts && needs_agreement("eth_getTransactionReceipt")) ||
            (logs && needs_agreement("eth_getLogs"));
        if enabled &&
            self.consensus.enabled &&
            replaces_agreement &&
            !needs_agreement("eth_getBlockByNumber")
        {
            return Err("verification.receipts and verification.logs need eth_getBlockByNumber in \
                        consensus.methods if consensus is used for receipts or logs, because the \
                        answer is taken from the block"
                .to_string());
        }
        if enabled && logs && max_log_blocks == 0 {
            return Err("verification.max_log_blocks must be greater than 0".to_string());
        }
        Ok(())
    }

    fn validate_light_client(&self) -> Result<(), String> {
        self.light_client.validate()?;
        if !self.light_client.enabled {
            if self.verification.enabled && self.verification.state_proofs {
                return Err("verification.state_proofs needs light_client.enabled = true, because \
                            proofs are checked against proven blocks"
                    .to_string());
            }
            return Ok(());
        }
        if !self.verification.enabled {
            return Err("light_client needs verification.enabled = true, because the check of \
                        answers uses the proven blocks"
                .to_string());
        }
        let is_other = |provider: &&UpstreamProvider| provider.chain_id != MAINNET;
        if let Some(provider) = self.upstreams.providers.iter().find(is_other) {
            return Err(format!(
                "light_client only works for Ethereum mainnet, but {} has chain_id {}",
                provider.name, provider.chain_id
            ));
        }
        Ok(())
    }

    /// Rejects URLs from a configuration export without secrets, which cannot work.
    fn validate_urls_are_not_masked(&self) -> Result<(), String> {
        let providers = self.upstreams.providers.iter().flat_map(|provider| {
            [
                (format!("https_url of upstream {}", provider.name), Some(&provider.https_url)),
                (format!("wss_url of upstream {}", provider.name), provider.wss_url.as_ref()),
            ]
        });
        let LightClientConfig { beacon_urls, checkpoint_urls, .. } = &self.light_client;
        let others = [("admin.prometheus_url", self.admin.prometheus_url.as_ref())]
            .into_iter()
            .chain(beacon_urls.iter().map(|url| ("light_client.beacon_urls", Some(url))))
            .chain(checkpoint_urls.iter().map(|url| ("light_client.checkpoint_urls", Some(url))))
            .map(|(setting, url)| (setting.to_string(), url));

        let masked = providers
            .chain(others)
            .find(|(_, url)| url.is_some_and(|url| is_masked_url(url)));
        match masked {
            Some((setting, _)) => {
                Err(format!("{setting} is masked, as in a configuration export. Set the real URL"))
            }
            None => Ok(()),
        }
    }

    fn validate_providers(&self) -> Result<(), String> {
        let providers = &self.upstreams.providers;
        if providers.is_empty() {
            return Err("No upstream RPC endpoints configured".to_string());
        }
        if self.upstreams.max_response_size_mb == 0 {
            return Err("max_response_size_mb of the upstreams must be greater than 0".to_string());
        }

        for provider in providers {
            if provider.https_url.is_empty() {
                return Err(format!("Empty HTTPS URL for upstream: {}", provider.name));
            }
            if !provider.https_url.starts_with("http") {
                return Err(format!(
                    "Invalid HTTPS URL for upstream {}: must start with http:// or https://",
                    provider.name
                ));
            }
            if provider.timeout_seconds == 0 {
                return Err(format!(
                    "timeout_seconds of upstream {} must be greater than 0",
                    provider.name
                ));
            }
            if let Some(ref ws_url) = provider.wss_url {
                if !ws_url.starts_with("ws") {
                    return Err(format!(
                        "Invalid WebSocket URL for upstream {}: must start with ws:// or wss://",
                        provider.name
                    ));
                }
            }
        }

        let first = &providers[0];
        if let Some(other) = providers.iter().find(|provider| provider.chain_id != first.chain_id) {
            return Err(format!(
                "All upstreams must have the same chain_id, but {} has {} and {} has {}. Run one \
                 Prism for each chain",
                first.name, first.chain_id, other.name, other.chain_id
            ));
        }

        let without_key: Vec<_> = providers
            .iter()
            .filter(|provider| provider.https_url.contains("YOUR_API_KEY"))
            .map(|provider| provider.name.as_str())
            .collect();
        if !without_key.is_empty() {
            error!(
                providers = without_key.join(", "),
                "providers have YOUR_API_KEY instead of an API key in their URL and will not work. \
                 Prism has two such providers if there is no configuration file. Set your own in \
                 config/config.toml, or in the file that PRISM_CONFIG names"
            );
        }
        Ok(())
    }

    /// Returns the upstream providers in legacy [`UpstreamConfig`] format.
    ///
    /// Convenience method that calls [`to_legacy_upstreams`](Self::to_legacy_upstreams).
    #[must_use]
    pub fn upstreams(&self) -> Vec<UpstreamConfig> {
        self.to_legacy_upstreams()
    }

    /// Returns the health check interval in seconds.
    #[must_use]
    pub fn health_check_interval_seconds(&self) -> u64 {
        self.health_check.interval_seconds
    }

    /// Returns the maximum number of concurrent requests allowed.
    #[must_use]
    pub fn max_concurrent_requests(&self) -> usize {
        self.server.max_concurrent_requests
    }

    /// Returns the request timeout in seconds.
    #[must_use]
    pub fn request_timeout_seconds(&self) -> u64 {
        self.server.request_timeout_seconds
    }

    /// Returns the server bind address.
    #[must_use]
    pub fn bind_address(&self) -> &str {
        &self.server.bind_address
    }

    /// Returns the server bind port.
    #[must_use]
    pub fn bind_port(&self) -> u16 {
        self.server.bind_port
    }

    /// Returns whether caching is enabled.
    #[must_use]
    pub fn advanced_cache_enabled(&self) -> bool {
        self.cache.enabled
    }

    /// Returns a reference to the advanced cache configuration.
    #[must_use]
    pub fn advanced_cache_config(&self) -> &CacheManagerConfig {
        &self.cache.manager_config
    }

    /// Returns whether API key authentication is enabled.
    #[must_use]
    pub fn auth_enabled(&self) -> bool {
        self.auth.enabled
    }

    /// Returns the authentication database URL.
    #[must_use]
    pub fn auth_database_url(&self) -> &str {
        &self.auth.database_url
    }
}

// Re-export for convenience
pub use UpstreamProvider as TomlUpstreamConfig;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hedging_and_request_limit_have_the_same_defaults_everywhere() {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        let toml = "[hedging]\nmin_delay_ms = 60\n[server]\nbind_port = 3030\n";
        std::io::Write::write_all(&mut file, toml.as_bytes()).unwrap();
        let from_file = AppConfig::from_file(file.path()).unwrap();

        for config in [AppConfig::default(), from_file] {
            assert!(config.hedging.enabled);
            assert_eq!(config.server.max_concurrent_requests, 1000);
        }
    }

    #[test]
    fn test_single_underscore_variables() {
        let variables = [
            ("PRISM_ADMIN__ADMIN_TOKEN", "secret"),
            ("PRISM_SERVER__BIND_PORT", "8080"),
            // Not settings, or read by the other source
            ("PRISM_CONFIG", "config/other.toml"),
            ("PRISM_URL", "http://localhost"),
            ("PRISM__SERVER__BIND_ADDRESS", "0.0.0.0"),
            ("OTHER_SERVER__BIND_PORT", "1"),
        ];
        let config = Config::builder()
            .add_source(single_underscore_variables(
                variables.into_iter().map(|(name, value)| (name.to_string(), value.to_string())),
            ))
            .build()
            .unwrap();

        assert_eq!(config.get_string("admin.admin_token").unwrap(), "secret");
        assert_eq!(config.get_int("server.bind_port").unwrap(), 8080);
        assert!(config.get_string("config").is_err());
        assert!(config.get_string("url").is_err());
        assert!(config.get_string("server.bind_address").is_err());
    }

    #[test]
    fn test_empty_admin_token_is_invalid() {
        let mut config = AppConfig::default();
        config.upstreams.providers.push(
            serde_json::from_value(serde_json::json!({
                "name": "a", "chain_id": 1, "https_url": "https://example.com"
            }))
            .unwrap(),
        );
        assert_eq!(config.validate(), Ok(()));

        config.admin.admin_token = Some(MASKED.to_string());
        assert!(config.validate().is_err(), "token of a masked export");

        config.admin.admin_token = Some(" ".to_string());
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_admin_ui_settings() {
        let read = |toml: &str| {
            let toml = format!(
                "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\n\
                 https_url = \"https://example.com\"\n[admin]\n{toml}"
            );
            let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
            std::io::Write::write_all(&mut file, toml.as_bytes()).unwrap();
            AppConfig::from_file(file.path()).unwrap()
        };
        let config = read("");
        assert!(config.admin.ui_enabled);
        assert!(config.admin.prometheus_labels.is_empty());

        let config =
            read("ui_enabled = false\nprometheus_labels = { instance = \"prism-1:3030\" }");
        assert!(!config.admin.ui_enabled);
        assert_eq!(config.admin.prometheus_labels["instance"], "prism-1:3030");
        assert_eq!(config.validate(), Ok(()));

        for label in ["a-b", "1a", "a\"} or x{b", ""] {
            let mut config = config.clone();
            config.admin.prometheus_labels.insert(label.to_string(), "x".to_string());
            assert!(config.validate().is_err(), "{label}");
        }
    }

    #[test]
    fn test_consensus_methods() {
        let mut config = AppConfig::default();
        config.consensus.enabled = true;
        config.consensus.methods = vec!["eth_call".to_string()];
        assert_eq!(config.consensus.validate(), Ok(()));

        for method in ["eth_sendRawTransaction", "eth_unknown"] {
            config.consensus.methods = vec![method.to_string()];
            assert!(config.consensus.validate().unwrap_err().contains(method));
        }
    }

    #[test]
    fn test_config_defaults() {
        let config = AppConfig::default();
        assert_eq!(config.environment, "development");
        assert_eq!(config.server.bind_address, "127.0.0.1");
        assert_eq!(config.server.bind_port, 3030);
        assert!(config.cache.enabled);
        assert!(config.metrics.enabled);
        assert!(!config.auth.enabled);
    }

    #[test]
    fn test_default_request_timeout_leaves_time_for_another_provider() {
        let provider =
            "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\nhttps_url = \"https://a\"";
        let configs = [
            AppConfig::default(),
            AppConfig::from_file("does-not-exist.toml").unwrap(),
            load_toml(provider),
            load_toml(&format!("[server]\nbind_port = 8080\n{provider}")),
        ];
        for config in configs {
            assert_eq!(config.server.request_timeout_seconds, 90);
            for provider in &config.upstreams.providers {
                assert!(config.server.request_timeout_seconds > provider.timeout_seconds);
            }
        }
    }

    #[test]
    fn test_config_validation() {
        let mut config = AppConfig::default();
        assert!(config.validate().is_ok());

        config.server.request_timeout_seconds = 0;
        assert!(config.validate().is_err());
        config.server.request_timeout_seconds = 90;

        // Test empty providers
        config.upstreams.providers.clear();
        assert!(config.validate().is_err());

        // Test invalid URL
        config.upstreams.providers = vec![UpstreamProvider {
            name: "test".to_string(),
            chain_id: 1,
            https_url: "invalid-url".to_string(),
            wss_url: None,
            weight: 1,
            timeout_seconds: 30,
            circuit_breaker_threshold: 2,
            circuit_breaker_timeout_seconds: 1,
        }];
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_legacy_conversion() {
        let config = AppConfig::default();
        let legacy_upstreams = config.to_legacy_upstreams();

        assert_eq!(legacy_upstreams.len(), 2);
        assert_eq!(legacy_upstreams[0].name.as_ref(), "infura");
        assert_eq!(legacy_upstreams[1].name.as_ref(), "alchemy");
    }

    #[test]
    fn test_toml_deserialization() {
        let toml_content = r#"
[server]
bind_port = 8080

[[upstreams.providers]]
name = "test"
chain_id = 1
https_url = "https://test.com"

[cache]
enabled = true
cache_ttl_seconds = 600
"#;

        let config: AppConfig = toml::from_str(toml_content).unwrap();
        assert_eq!(config.server.bind_port, 8080);
        assert_eq!(config.upstreams.providers[0].name, "test");
        assert_eq!(config.cache.cache_ttl_seconds, Some(600));
    }

    #[test]
    fn test_settings_without_effect_are_accepted() {
        let provider = "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\n\
                        https_url = \"https://a.example\"\n";
        let config = load_toml(provider);
        assert_eq!(config.cache.cache_ttl_seconds, None);
        assert_eq!(config.metrics.prometheus_port, None);
        assert!(config.validate().is_ok());

        let config = load_toml(&format!(
            "{provider}[cache]\ncache_ttl_seconds = 0\n[metrics]\nprometheus_port = 9090\n"
        ));
        assert!(config.cache.enabled && config.metrics.enabled);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_logging_level_is_validated() {
        let mut config = AppConfig::default();
        config.upstreams.providers = load_toml(
            "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\n\
             https_url = \"https://a.example\"\n",
        )
        .upstreams
        .providers;
        for level in ["trace", "DEBUG", "info", "off"] {
            config.logging.level = level.to_string();
            assert!(config.validate().is_ok(), "{level}");
        }
        for level in ["", "warning", "info,hyper=debug"] {
            config.logging.level = level.to_string();
            assert!(config.validate().unwrap_err().contains("Logging level"), "{level}");
        }
    }

    #[test]
    fn test_mistakes_in_the_configuration_are_reported() {
        let provider = |name: &str, chain_id: u64| {
            format!(
                "[[upstreams.providers]]\nname = \"{name}\"\nchain_id = {chain_id}\n\
                 https_url = \"https://{name}\"\n"
            )
        };
        let same_chain = provider("a", 1) + &provider("b", 1);
        assert_eq!(load_toml(&same_chain).validate(), Ok(()));

        let log_cache = "[cache.manager_config.log_cache]\nchunk_size = 0\n";
        let response_size = "[upstreams]\nmax_response_size_mb = 0\n".to_string();
        for (toml, message) in [
            (provider("a", 1) + &provider("b", 137), "same chain_id, but a has 1 and b has 137"),
            (provider("a", 1) + "timeout_seconds = 0\n", "timeout_seconds of upstream a"),
            (provider("a", 1) + log_cache, "chunk_size"),
            (response_size + &provider("a", 1), "max_response_size_mb"),
        ] {
            let error = load_toml(&toml).validate().unwrap_err();
            assert!(error.contains(message), "{error}");
        }

        for (toml, setting) in [
            (provider("a", 1) + "wss_url = \"wss://a/v3/0123...cdef\"\n", "wss_url of upstream a"),
            (provider("***.a", 1), "https_url of upstream ***.a"),
            (
                provider("a", 1) + "[admin]\nprometheus_url = \"http://me:***@localhost:9090\"\n",
                "admin.prometheus_url",
            ),
        ] {
            let error = load_toml(&toml).validate().unwrap_err();
            assert_eq!(
                error,
                format!("{setting} is masked, as in a configuration export. Set the real URL")
            );
        }

        let error = AppConfig::from_existing_file("missing/typo.toml").unwrap_err();
        assert!(error.to_string().contains("missing/typo.toml"), "{error}");
    }

    #[test]
    fn test_errors_do_not_contain_keys_from_the_file() {
        const KEY: &str = "0123456789abcdef";
        let provider = format!(
            "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\n\
             https_url = \"https://a.io/{KEY}\"\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let error_for = |toml: &str| {
            std::fs::write(&path, toml).unwrap();
            AppConfig::from_existing_file(&path).unwrap_err().to_string()
        };

        let error = error_for(&format!("{provider}https_url = \"https://b.io/{KEY}\"\n"));
        assert!(error.starts_with("TOML parse error at line 5, column 1: duplicate key in "));
        assert!(error.ends_with("config.toml"), "{error}");
        for toml in [
            format!("[admin]\nadmin_token = \"{KEY}\n"),
            format!("[admin]\nadmin_token = {KEY}\n"),
            format!("[admin]\nadmin_token = '{KEY}' {KEY}\n"),
            format!("[admin]\nadmin_token = \"\\q{KEY}\"\n"),
            format!("[admin]\nadmin_token = \"\"\"\n{KEY}\n"),
            format!("[admin]\nadmin_token '{KEY}'\n"),
        ] {
            let error = error_for(&toml);
            assert!(error.starts_with("TOML parse error at line "), "{error}");
            assert!(!error.contains(KEY), "{error}");
        }

        for (toml, setting) in [
            (format!("[upstreams]\nproviders = 'a\"{KEY}'\n"), "upstreams.providers"),
            (format!("[server]\nbind_port = '{KEY}\\\"{KEY}'\n"), "server.bind_port"),
            (format!("[auth]\nenabled = '{KEY}'\n"), "auth.enabled"),
            (format!("[light_client]\nbeacon_urls = '{KEY}'\n"), "light_client.beacon_urls"),
        ] {
            let error = error_for(&toml);
            assert!(error.starts_with("invalid type: string, expected "), "{error}");
            assert!(error.contains(setting) && !error.contains(KEY), "{error}");
        }
    }

    /// Loads `toml` the way the server does, from a file.
    fn load_toml(toml: &str) -> AppConfig {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, toml).unwrap();
        AppConfig::from_file(&path).unwrap()
    }

    #[test]
    fn test_max_response_size() {
        let provider =
            "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\nhttps_url = \"https://a\"\n";
        let size = |toml: &str| load_toml(toml).max_response_size();

        assert_eq!(size(provider), 512 * 1024 * 1024);
        let limit = "[upstreams]\nmax_response_size_mb = 2\n";
        assert_eq!(size(&format!("{limit}{provider}")), 2 * 1024 * 1024);
        assert_eq!(size(&format!("{provider}{limit}")), 2 * 1024 * 1024);
    }

    #[test]
    fn test_answers_are_checked_unless_this_is_turned_off() {
        for (toml, enabled, strict) in [
            ("", true, false),
            ("[verification]", true, false),
            ("[verification]\nenabled = false", false, false),
            ("[verification]\nstrict = true", true, true),
        ] {
            let config = load_toml(toml);
            let expected = VerificationConfig { enabled, strict, ..VerificationConfig::default() };
            assert_eq!(config.verification, expected, "{toml}");
            assert_eq!(config.unknown_settings, Vec::<String>::new());
        }
        let config = load_toml("[verification]\nenable = false");
        assert_eq!(config.unknown_settings, ["verification.enable"]);
    }

    #[test]
    fn test_light_client_is_off_and_its_settings_are_checked() {
        let load = |toml: &str| {
            let mut config = load_toml(toml);
            config.upstreams = AppConfig::default().upstreams;
            config
        };
        let config = load("");
        assert_eq!(config.light_client, LightClientConfig::default());
        assert!(!config.light_client.enabled);
        // Invalid settings do not matter then
        assert_eq!(load("[light_client]\nbeacon_urls = []").validate(), Ok(()));

        let hash = "0x".to_string() + &"ab".repeat(32);
        for (settings, error) in [
            (String::new(), None),
            ("beacon_urls = [\"http://localhost:5052\"]".into(), None),
            (format!("checkpoint = \"{hash}\"\ncheckpoint_urls = []"), None),
            ("checkpoint_urls = []".into(), Some("checkpoint_urls must not be empty")),
            ("beacon_urls = []".into(), Some("beacon_urls must not be empty")),
            ("beacon_urls = [\"https://a.io\", \"a.io\"]".into(), Some("beacon_urls[1] is not")),
            ("checkpoint = \"0x12\"".into(), Some("checkpoint is not a block hash")),
            ("[verification]\nenabled = false".into(), Some("needs verification.enabled")),
            ("[verification]\nstate_proofs = true".into(), None),
        ] {
            let result = load(&format!("[light_client]\nenabled = true\n{settings}")).validate();
            match error {
                None => assert_eq!(result, Ok(()), "{settings}"),
                Some(error) => assert!(result.unwrap_err().contains(error), "{settings}"),
            }
        }

        let result = load(
            "[consensus]\nenabled = true\ncompare_hashes = true\n[verification]\nenabled = false",
        )
        .validate();
        assert!(result.unwrap_err().contains("compare_hashes needs verification.enabled"));

        for (settings, error) in [
            ("receipts = true", None),
            ("logs = true", None),
            ("receipts = true\n[cache]\nenabled = false", Some("need cache.enabled")),
            ("logs = true\n[cache]\nenabled = false", Some("need cache.enabled")),
            ("logs = true\nmax_log_blocks = 0", Some("max_log_blocks must be")),
            (
                "logs = true\n[consensus]\nenabled = true\nmethods = [\"eth_getLogs\"]",
                Some("need eth_getBlockByNumber in consensus.methods"),
            ),
            ("receipts = true\n[consensus]\nenabled = true\nmethods = [\"eth_getLogs\"]", None),
            ("receipts = true\nlogs = true\n[consensus]\nenabled = true", None),
        ] {
            let result = load(&format!("[verification]\n{settings}")).validate();
            match error {
                None => assert_eq!(result, Ok(()), "{settings}"),
                Some(error) => assert!(result.unwrap_err().contains(error), "{settings}"),
            }
        }

        let result = load("[verification]\nstate_proofs = true").validate();
        assert!(result.unwrap_err().contains("state_proofs needs light_client.enabled"));

        let mut config = load("[light_client]\nenabled = true");
        for provider in &mut config.upstreams.providers {
            provider.chain_id = 10;
        }
        assert!(config.validate().unwrap_err().contains("only works for Ethereum mainnet"));
    }

    #[test]
    fn test_routing_settings_are_only_checked_if_they_are_used() {
        let invalid = [
            ("hedging", "latency_quantile = 1.5"),
            ("hedging", "min_delay_ms = 100\nmax_delay_ms = 50"),
            ("hedging", "max_parallel = 0"),
            ("scoring", "top_n = 0"),
            ("scoring", "window_seconds = 0"),
            ("scoring", "weights = { latency = -1.0 }"),
            ("consensus", "min_count = 0"),
            ("consensus", "min_count = 4"),
            ("consensus", "timeout_seconds = 0"),
            ("consensus", "max_concurrent_queries = 0"),
            ("consensus", "disagreement_penalty = -1.0"),
            ("consensus", "dispute_threshold = 0"),
            ("consensus", "methods = [\"eth_getLog\"]"),
        ];
        let validate = |section: &str, enabled: bool, settings: &str| {
            let toml = format!("[{section}]\nenabled = {enabled}\n{settings}");
            let mut config = load_toml(&toml);
            config.upstreams = AppConfig::default().upstreams;
            config.validate()
        };
        for (section, settings) in invalid {
            let error = validate(section, true, settings).expect_err(settings);
            assert!(error.starts_with(section), "{error}");
            assert_eq!(validate(section, false, settings), Ok(()), "{settings}");
            assert_eq!(validate(section, true, ""), Ok(()), "{section}");
        }
    }

    #[test]
    fn test_sections_fall_back_to_defaults_for_missing_fields() {
        let sections = [
            "[server]\nbind_port = 8080",
            "[auth]\nenabled = false",
            "[metrics]\nenabled = false",
            "[logging]\nlevel = \"debug\"",
            "[cache]\nenabled = false",
            "[cache.manager_config]\nretain_blocks = 5",
            "[cache.manager_config.log_cache]\nchunk_size = 500",
            "[cache.manager_config.block_cache]\nhot_window_size = 50",
            "[cache.manager_config.transaction_cache]\nmax_receipts = 7",
            "[cache.manager_config.reorg_manager]\nmax_reorg_depth = 9",
        ];
        for section in sections {
            load_toml(section);
        }

        let config = load_toml(&sections[5..].join("\n"));
        let manager = &config.cache.manager_config;
        assert_eq!(manager.retain_blocks, 5);
        assert!(manager.enable_auto_cleanup);
        assert_eq!(manager.log_cache.chunk_size, 500);
        assert_eq!(manager.log_cache.max_exact_results, 10_000);
        assert_eq!(manager.block_cache.hot_window_size, 50);
        assert_eq!(manager.block_cache.max_headers, 10_000);
        assert_eq!(manager.transaction_cache.max_receipts, 7);
        assert_eq!(manager.transaction_cache.max_transactions, 50_000);
        assert_eq!(manager.reorg_manager.max_reorg_depth, 9);
        assert_eq!(manager.reorg_manager.safety_depth, 12);
    }

    #[test]
    fn test_readme_config_loads() {
        let readme = include_str!("../../../../README.md");
        let example = readme
            .split("```toml\n")
            .skip(1)
            .filter_map(|block| block.split("```").next())
            .find(|block| block.contains("[[upstreams.providers]]"))
            .unwrap();

        let config = load_toml(example);
        assert!(config.validate().is_ok());
        assert_eq!(config.unknown_settings, [""; 0]);
        assert_eq!(config.upstreams.providers.len(), 2);
    }
}
