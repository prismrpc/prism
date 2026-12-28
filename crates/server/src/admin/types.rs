//! Admin API response types.
//!
//! These types match the TypeScript interfaces from the admin-api-specs.md document.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// System health status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SystemHealth {
    Healthy,
    Degraded,
    Unhealthy,
}

/// Upstream status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum UpstreamStatus {
    Healthy,
    Degraded,
    Unhealthy,
}

/// Circuit breaker state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CircuitBreakerState {
    Closed,
    HalfOpen,
    Open,
}

/// Trend direction for KPI metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Trend {
    Up,
    Down,
    Stable,
}

/// System status response.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SystemStatus {
    pub instance_name: String,
    pub health: SystemHealth,
    pub uptime: String,
    pub chain_tip: u64,
    pub chain_tip_age: String,
    pub finalized_block: u64,
    pub version: String,
}

/// System info response.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    pub instance_name: String,
    pub version: String,
    pub build_date: String,
    pub git_commit: String,
    pub features: Vec<String>,
    pub capabilities: Capabilities,
    pub environment: String,
}

/// System capabilities.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub supports_web_socket: bool,
    pub supports_batch: bool,
    pub max_batch_size: usize,
}

/// Simple health check response.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HealthCheck {
    pub status: String,
    pub timestamp: String,
}

/// Server settings response.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServerSettings {
    pub bind_address: String,
    pub port: u16,
    pub max_concurrent_requests: usize,
    pub request_timeout: u64,
}

/// Request body for updating server settings.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateServerSettingsRequest {
    /// Maximum concurrent requests (cannot be changed at runtime)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_requests: Option<usize>,
    /// Request timeout in milliseconds (cannot be changed at runtime)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_timeout: Option<u64>,
}

/// Response for update operations that require restart.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSettingsResponse {
    pub success: bool,
    pub message: String,
    pub requires_restart: bool,
}

/// Upstream information.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Upstream {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws_url: Option<String>,
    /// Whether the upstream is used. Disabled upstreams are always `unhealthy`.
    pub enabled: bool,
    pub status: UpstreamStatus,
    pub circuit_breaker_state: CircuitBreakerState,
    pub composite_score: f64,
    pub latency_p90: u64,
    pub error_rate: f64,
    pub throttle_rate: f64,
    pub block_lag: i64,
    pub requests_handled: u64,
    pub calls: UpstreamCalls,
    pub weight: u32,
    pub ws_connected: bool,
}

/// Calls that Prism has sent to an upstream since it started, including every repeated attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamCalls {
    /// To answer requests of clients. Includes hedging, consensus and retries.
    pub client: u64,
    /// For Prism itself: health checks, checks of the block height, and new blocks for the cache.
    pub internal: u64,
}

/// Upstream scoring factor breakdown.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamScoringFactor {
    pub factor: String,
    pub weight: f64,
    pub score: f64,
    pub value: String,
}

/// Circuit breaker metrics.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CircuitBreakerMetrics {
    pub state: CircuitBreakerState,
    pub failure_threshold: u32,
    pub current_failures: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_remaining: Option<u64>,
}

/// Upstream metrics response.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamMetrics {
    pub upstream: Upstream,
    pub scoring_breakdown: Vec<UpstreamScoringFactor>,
    pub circuit_breaker: CircuitBreakerMetrics,
    pub request_distribution: Vec<UpstreamRequestDistribution>,
}

/// Request distribution by method.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamRequestDistribution {
    pub method: String,
    pub requests: u64,
    pub success: u64,
    pub failed: u64,
}

/// Block cache statistics.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlockCacheStats {
    pub hot_window_size: usize,
    pub lru_entries: usize,
    pub memory_usage: String,
    pub hit_rate: f64,
}

/// Log cache statistics.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LogCacheStats {
    pub chunk_count: usize,
    pub indexed_blocks: usize,
    pub memory_usage: String,
    pub partial_fulfillment: f64,
}

/// Transaction cache statistics.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TransactionCacheStats {
    pub entries: usize,
    pub receipt_entries: usize,
    pub memory_usage: String,
    pub hit_rate: f64,
}

/// Overall cache statistics.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CacheStats {
    pub block_cache: BlockCacheStats,
    pub log_cache: LogCacheStats,
    pub transaction_cache: TransactionCacheStats,
}

/// Cache hit data point for time series.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CacheHitDataPoint {
    pub timestamp: String,
    pub hit: f64,
    pub partial: f64,
    pub miss: f64,
}

/// Cache hit rate by method.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CacheHitByMethod {
    pub method: String,
    pub hit_rate: f64,
}

/// Memory allocation breakdown.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MemoryAllocation {
    pub label: String,
    pub value: u64,
    pub color: String,
}

/// Cache settings.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CacheSettingsResponse {
    pub retain_blocks: usize,
    pub block_cache_max_size: String,
    pub log_cache_max_size: String,
    pub transaction_cache_max_size: String,
    pub cleanup_interval: u64,
}

/// KPI metric for dashboard.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct KPIMetric {
    pub id: String,
    pub label: String,
    pub value: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<f64>,
    pub trend: Trend,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sparkline: Option<Vec<f64>>,
}

/// Generic time series data point.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TimeSeriesPoint {
    pub timestamp: String,
    pub value: f64,
}

/// Latency data point with percentiles.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LatencyDataPoint {
    pub timestamp: String,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
}

/// Request method distribution.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestMethodData {
    pub method: String,
    pub count: u64,
    pub percentage: f64,
}

/// Error distribution by type.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorDistribution {
    #[serde(rename = "type")]
    pub error_type: String,
    pub count: u64,
    pub percentage: f64,
}

/// Hedging statistics.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HedgingStats {
    pub hedged_requests: f64,
    pub hedge_triggers: f64,
    pub primary_wins: f64,
    pub p99_improvement: f64,
    pub winner_distribution: WinnerDistribution,
}

/// Winner distribution for hedging.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct WinnerDistribution {
    pub primary: f64,
    pub hedged: f64,
}

/// Query parameters for time range.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct TimeRangeQuery {
    #[serde(rename = "timeRange", default = "default_time_range")]
    pub time_range: String,
}

fn default_time_range() -> String {
    "24h".to_string()
}

/// Query parameters for pagination.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PaginationQuery {
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

fn default_limit() -> usize {
    100
}

/// Success response for actions.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SuccessResponse {
    pub success: bool,
}

/// Answer to a change that is stored in a file, so that it is still there after a restart.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Changed<T> {
    #[serde(flatten)]
    pub result: T,
    /// The change is in use, but the file could not be written, so a restart undoes it.
    pub unsaved_changes: bool,
}

/// Answer after the circuit breaker of an upstream was reset.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CircuitBreakerResetResponse {
    /// The circuit breaker is closed.
    pub success: bool,
    /// Whether the upstream passed the health check after that. Otherwise it gets no requests.
    pub healthy: bool,
}

/// Health check result for a single upstream.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HealthCheckResult {
    pub upstream_id: String,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Bulk health check response.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BulkHealthCheckResponse {
    pub success: bool,
    pub checked: usize,
    pub results: Vec<HealthCheckResult>,
}

/// Log entry for system logging.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub timestamp: String,
    pub level: String,
    pub target: String,
    pub message: String,
    pub fields: serde_json::Value,
}

/// Query parameters for log filtering.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LogQueryParams {
    pub level: Option<String>,
    pub target: Option<String>,
    pub search: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    #[serde(default = "default_log_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

fn default_log_limit() -> usize {
    100
}

/// Response for log queries.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LogQueryResponse {
    pub entries: Vec<LogEntry>,
    pub total: usize,
    pub has_more: bool,
}

/// Response for log services/targets.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LogServicesResponse {
    pub services: Vec<String>,
}

// --- Write Operation Request Types ---

/// Request to create a new upstream.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateUpstreamRequest {
    pub name: String,
    pub url: String,
    pub ws_url: Option<String>,
    pub weight: u32,
    pub chain_id: u64,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

fn default_timeout() -> u64 {
    30
}

/// Reads a field that is there, also if it is `null`. Without it, the default applies.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Request to update an existing upstream.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateUpstreamRequest {
    pub name: Option<String>,
    pub url: Option<String>,
    /// The new WebSocket URL, or `null` to remove it. Without this field it stays, unless `url`
    /// changes: then it is removed, because it belongs to the old URL.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub ws_url: Option<Option<String>>,
    pub weight: Option<u32>,
    pub enabled: Option<bool>,
}

/// Response for upstream creation/update.
#[derive(Debug, Clone, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamResponse {
    pub id: String,
    pub name: String,
    pub url: String,
    pub ws_url: Option<String>,
    pub weight: u32,
    pub chain_id: u64,
    pub timeout_seconds: u64,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// Request to update upstream weight.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateWeightRequest {
    pub weight: u32,
}

/// Request to clear specific cache types.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClearCacheRequest {
    pub cache_types: Vec<String>,
}

/// Request to update cache settings at runtime.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCacheSettingsRequest {
    pub retain_blocks: Option<u64>,
    pub cleanup_interval: Option<u64>,
}

// --- API Key Management Types ---

/// API key response (masks the full key).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyResponse {
    pub id: i64,
    pub name: String,
    pub key_prefix: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub revoked: bool,
    /// Methods the key may use. Empty means all methods.
    pub allowed_methods: Vec<String>,
    /// What the key gives access to: `rpc`, `admin` or `full`.
    pub scope: String,
    /// Requests that can be made at once.
    pub rate_limit_max_tokens: u32,
    /// Requests per second that can be made permanently.
    pub rate_limit_refill_rate: u32,
    /// Requests per day. `null` means unlimited.
    pub daily_request_limit: Option<i64>,
}

/// API key response with full key (only shown on creation).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyCreatedResponse {
    pub id: i64,
    pub name: String,
    pub key: String,
    pub created_at: String,
}

/// Request to create a new API key.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateApiKeyRequest {
    pub name: String,
    /// Methods the key may use. Missing or empty means all methods.
    pub allowed_methods: Option<Vec<String>>,
    /// Requests that can be made at once (default: 100).
    pub rate_limit_max_tokens: Option<u32>,
    /// Requests per second that can be made permanently (default: 10).
    pub rate_limit_refill_rate: Option<u32>,
    /// Requests per day (default: unlimited).
    pub daily_request_limit: Option<i64>,
}

/// Request to update an API key.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateApiKeyRequest {
    pub name: Option<String>,
    /// Methods the key may use. Empty means all methods.
    pub allowed_methods: Option<Vec<String>>,
}

/// Health history entry for upstream health checks.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HealthHistoryEntry {
    pub timestamp: String,
    pub healthy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// API key usage statistics response.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyUsageResponse {
    pub key_id: i64,
    pub total_requests: u64,
    pub requests_today: u64,
    pub last_used: Option<String>,
    pub usage_by_method: Vec<MethodUsage>,
    pub daily_usage: Vec<DailyUsage>,
}

/// Usage statistics for a specific method.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MethodUsage {
    pub method: String,
    pub count: u64,
    pub percentage: f64,
}

/// Daily usage statistics.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DailyUsage {
    pub date: String,
    pub requests: u64,
}

// --- Metrics Data Source Types ---

/// Indicates where metrics data came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DataSource {
    /// Data from Prometheus time-series database
    Prometheus,
    /// Data from in-memory metrics collector
    InMemory,
    /// Fallback/default data (Prometheus unavailable, no in-memory data)
    Fallback,
}

/// Wrapper for metrics responses that indicates data source.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MetricsDataResponse<T> {
    /// The actual metrics data
    pub data: T,
    /// Source of the data
    pub source: DataSource,
    /// Warning message if data is degraded
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl<T> MetricsDataResponse<T> {
    /// Create response with data from Prometheus.
    pub fn from_prometheus(data: T) -> Self {
        Self { data, source: DataSource::Prometheus, warning: None }
    }

    /// Create response with data from in-memory metrics.
    pub fn from_in_memory(data: T) -> Self {
        Self { data, source: DataSource::InMemory, warning: None }
    }

    /// Create response with fallback data and warning.
    pub fn fallback(data: T, warning: impl Into<String>) -> Self {
        Self { data, source: DataSource::Fallback, warning: Some(warning.into()) }
    }
}

// --- Error Types ---

/// Unified error type for Admin API responses.
///
/// Provides consistent error handling across all admin endpoints with
/// machine-readable error codes and optional additional context.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminApiError {
    /// Machine-readable error code (e.g., "`UPSTREAM_NOT_FOUND`").
    pub code: String,
    /// Human-readable error message.
    pub message: String,
    /// Optional additional details for debugging or context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl AdminApiError {
    /// Creates a new error with the given code and message.
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into(), details: None }
    }

    /// Creates a bad request error (400).
    #[must_use]
    pub fn bad_request(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, message)
    }

    /// Creates a not found error (404).
    #[must_use]
    pub fn not_found(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, message)
    }

    /// Creates a conflict error (409).
    #[must_use]
    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, message)
    }

    /// Creates an internal server error (500).
    #[must_use]
    pub fn internal(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, message)
    }

    /// Adds optional details to the error.
    #[must_use]
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    // --- Common error constructors ---

    /// Creates an "upstream not found" error response.
    #[must_use]
    pub fn upstream_not_found(id: &str) -> AdminApiErrorResponse {
        AdminApiErrorResponse {
            status: axum::http::StatusCode::NOT_FOUND,
            error: Self::not_found(
                "UPSTREAM_NOT_FOUND",
                format!("Upstream with ID '{id}' not found"),
            ),
        }
    }

    /// Creates an "invalid upstream ID" error response.
    #[must_use]
    pub fn invalid_upstream_id() -> AdminApiErrorResponse {
        AdminApiErrorResponse {
            status: axum::http::StatusCode::BAD_REQUEST,
            error: Self::bad_request("INVALID_UPSTREAM_ID", "Invalid upstream ID format"),
        }
    }

    /// Creates a validation error response.
    #[must_use]
    pub fn validation_error(message: impl Into<String>) -> AdminApiErrorResponse {
        AdminApiErrorResponse {
            status: axum::http::StatusCode::BAD_REQUEST,
            error: Self::bad_request("VALIDATION_ERROR", message),
        }
    }

    /// Creates an "alert not found" error response.
    #[must_use]
    pub fn alert_not_found(id: &str) -> AdminApiErrorResponse {
        AdminApiErrorResponse {
            status: axum::http::StatusCode::NOT_FOUND,
            error: Self::not_found("ALERT_NOT_FOUND", format!("Alert with ID '{id}' not found")),
        }
    }

    /// Creates an "alert rule not found" error response.
    #[must_use]
    pub fn rule_not_found(id: &str) -> AdminApiErrorResponse {
        AdminApiErrorResponse {
            status: axum::http::StatusCode::NOT_FOUND,
            error: Self::not_found(
                "RULE_NOT_FOUND",
                format!("Alert rule with ID '{id}' not found"),
            ),
        }
    }

    /// Creates a "rule already exists" conflict error response.
    #[must_use]
    pub fn rule_conflict() -> AdminApiErrorResponse {
        AdminApiErrorResponse {
            status: axum::http::StatusCode::CONFLICT,
            error: Self::conflict("RULE_CONFLICT", "Alert rule with the same ID already exists"),
        }
    }
}

/// Response wrapper that includes status code for proper HTTP response.
///
/// Implements `IntoResponse` to convert errors into Axum responses.
#[derive(Debug)]
pub struct AdminApiErrorResponse {
    /// HTTP status code.
    pub status: axum::http::StatusCode,
    /// Error details.
    pub error: AdminApiError,
}

impl axum::response::IntoResponse for AdminApiErrorResponse {
    fn into_response(self) -> axum::response::Response {
        (self.status, axum::Json(self.error)).into_response()
    }
}
