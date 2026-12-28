//! Upstream endpoint handlers.

#![allow(clippy::missing_errors_doc)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_sign_loss)]

use axum::{
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};

use crate::admin::{
    audit,
    prometheus::parse_time_range,
    types::{
        BulkHealthCheckResponse, Changed, CircuitBreakerMetrics, CircuitBreakerResetResponse,
        CircuitBreakerState, HealthCheckResult, HealthHistoryEntry, LatencyDataPoint,
        RequestMethodData, SuccessResponse, TimeRangeQuery, Upstream, UpstreamCalls,
        UpstreamMetrics, UpstreamRequestDistribution, UpstreamResponse, UpstreamScoringFactor,
        UpstreamStatus,
    },
    AdminState,
};
use prism_core::{
    upstream::{
        manager::UpstreamManager, CreateUpstreamRequest as CoreCreateUpstreamRequest,
        DynamicUpstreamConfig, UpdateUpstreamRequest as CoreUpdateUpstreamRequest,
        UpstreamEndpoint,
    },
    utils::{is_masked_url, mask_url},
};
use std::{net::SocketAddr, sync::Arc, time::Duration};

/// Default scoring weights used when scoring engine data is unavailable.
mod defaults {
    /// Default weight for latency factor in scoring.
    pub const LATENCY_WEIGHT: f64 = 8.0;
    /// Default weight for error rate factor in scoring.
    pub const ERROR_RATE_WEIGHT: f64 = 4.0;
    /// Default weight for block lag factor in scoring.
    pub const BLOCK_LAG_WEIGHT: f64 = 2.0;
}

const HTTP_SCHEMES: [&str; 2] = ["http", "https"];
const WS_SCHEMES: [&str; 2] = ["ws", "wss"];

/// Minimum allowed upstream weight.
const MIN_UPSTREAM_WEIGHT: u32 = 1;
/// Maximum allowed upstream weight.
const MAX_UPSTREAM_WEIGHT: u32 = 1000;

/// How long the answer to a change waits for the first health check of the upstream.
const FIRST_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Validates an upstream URL for security (SSRF protection).
///
/// Only allows the given schemes to prevent file://, ftp://, or other
/// potentially dangerous URL schemes.
fn validate_url(url: &str, schemes: [&str; 2]) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|e| format!("Invalid URL: {e}"))?;

    if is_masked_url(url) {
        return Err("The URL is masked, as in the answers of this API. Use the real URL".to_string());
    }
    if schemes.contains(&parsed.scheme()) {
        return Ok(());
    }
    let [first, second] = schemes;
    Err(format!(
        "Invalid URL scheme '{}'. Only '{first}' and '{second}' are allowed.",
        parsed.scheme()
    ))
}

/// Validates an upstream weight.
fn validate_weight(weight: u32) -> Result<(), String> {
    if !(MIN_UPSTREAM_WEIGHT..=MAX_UPSTREAM_WEIGHT).contains(&weight) {
        return Err(format!(
            "Weight must be between {MIN_UPSTREAM_WEIGHT} and {MAX_UPSTREAM_WEIGHT}."
        ));
    }
    Ok(())
}

/// Converts internal circuit breaker state to API type.
fn convert_cb_state(
    state: prism_core::upstream::circuit_breaker::CircuitBreakerState,
) -> CircuitBreakerState {
    match state {
        prism_core::upstream::circuit_breaker::CircuitBreakerState::Closed => {
            CircuitBreakerState::Closed
        }
        prism_core::upstream::circuit_breaker::CircuitBreakerState::Open => {
            CircuitBreakerState::Open
        }
        prism_core::upstream::circuit_breaker::CircuitBreakerState::HalfOpen => {
            CircuitBreakerState::HalfOpen
        }
    }
}

/// Extracted upstream metrics from scoring engine and health data.
struct ExtractedMetrics {
    composite_score: f64,
    error_rate: f64,
    throttle_rate: f64,
    requests_handled: u64,
    latency_p90: u64,
}

/// Extracts upstream metrics from scoring engine data and health status.
///
/// Prefers scoring engine data when available, falls back to raw metrics,
/// then to health data if neither is available.
fn extract_upstream_metrics(
    score: Option<&prism_core::upstream::scoring::UpstreamScore>,
    metrics: Option<(f64, f64, u64, u64, Option<u64>)>,
    health: &prism_core::types::UpstreamHealth,
) -> ExtractedMetrics {
    if let Some(score) = score {
        ExtractedMetrics {
            composite_score: score.composite_score,
            error_rate: score.error_rate,
            throttle_rate: score.throttle_rate,
            requests_handled: score.total_requests,
            latency_p90: score.latency_p90_ms.unwrap_or(0),
        }
    } else if let Some((err_rate, thr_rate, total_req, _block, _avg)) = metrics {
        ExtractedMetrics {
            composite_score: 0.0,
            error_rate: err_rate,
            throttle_rate: thr_rate,
            requests_handled: total_req,
            latency_p90: health.latency_p99_ms.unwrap_or(0),
        }
    } else {
        ExtractedMetrics {
            composite_score: 0.0,
            error_rate: 0.0,
            throttle_rate: 0.0,
            requests_handled: 0,
            latency_p90: health.latency_p99_ms.unwrap_or(0),
        }
    }
}

/// Returns the name of the upstream with an ID from the admin API.
///
/// The ID is a UUID for upstreams that were added via the admin API, and the name for configured
/// ones. Names are accepted for all upstreams.
pub(super) fn resolve_name(upstreams: &UpstreamManager, id: &str) -> Option<String> {
    upstreams
        .get_dynamic_upstream(id)
        .map(|upstream| upstream.name)
        .or_else(|| upstreams.is_name_in_use(id).then(|| id.to_string()))
}

/// Finds an upstream by its ID, see [`resolve_name`].
fn find_upstream(
    upstreams: &UpstreamManager,
    id: &str,
) -> Result<Arc<UpstreamEndpoint>, (StatusCode, String)> {
    let name = resolve_name(upstreams, id).ok_or_else(upstream_not_found)?;
    find_active(upstreams, &name)
        .ok_or_else(|| (StatusCode::CONFLICT, format!("Upstream '{name}' is disabled")))
}

fn upstream_not_found() -> (StatusCode, String) {
    (StatusCode::NOT_FOUND, "Upstream not found".to_string())
}

/// Finds the ID of a dynamic upstream, which are the only ones that can be changed or deleted.
fn find_dynamic_upstream(
    upstreams: &UpstreamManager,
    id: &str,
) -> Result<String, (StatusCode, String)> {
    let name = resolve_name(upstreams, id).ok_or_else(upstream_not_found)?;
    upstreams
        .get_dynamic_registry()
        .get_by_name(&name)
        .map(|upstream| upstream.id)
        .ok_or_else(|| {
            let reason = "Upstreams from the configuration file cannot be changed via the API";
            (StatusCode::FORBIDDEN, reason.to_string())
        })
}

fn reject_used_name(upstreams: &UpstreamManager, name: &str) -> Result<(), (StatusCode, String)> {
    if upstreams.is_name_in_use(name) {
        let reason = format!("An upstream with the name '{name}' already exists");
        return Err((StatusCode::CONFLICT, reason));
    }
    Ok(())
}

/// Returns the ID of an active upstream, see [`resolve_name`].
fn id_of(upstreams: &UpstreamManager, upstream: &UpstreamEndpoint) -> String {
    let name = &*upstream.config().name;
    upstreams
        .get_dynamic_registry()
        .get_by_name(name)
        .map_or_else(|| name.to_string(), |upstream| upstream.id)
}

/// Returns how many calls were sent to the upstream with this name since the start.
fn calls_to(upstreams: &UpstreamManager, name: &str) -> UpstreamCalls {
    let calls = upstreams.get_http_client().calls().of_upstream(name);
    UpstreamCalls { client: calls.client, internal: calls.internal }
}

/// Describes an active upstream with its current metrics.
async fn describe_upstream(state: &AdminState, upstream: &UpstreamEndpoint) -> Upstream {
    let manager = state.proxy_engine.get_upstream_manager();
    let scoring_engine = manager.get_scoring_engine();
    let config = upstream.config();
    let health = upstream.get_health().await;
    // Measured when the upstream reported a block. The chain has moved on since the last health
    // check, which does not mean that the upstream is behind
    let block_lag = scoring_engine.get_block_lag(&config.name).unwrap_or(0);
    let block_lag = i64::try_from(block_lag).unwrap_or(i64::MAX);

    let circuit_breaker_state = convert_cb_state(upstream.get_circuit_breaker_state().await);

    // Get scoring metrics if available
    let score = scoring_engine.get_score(&config.name);
    let metrics_data = scoring_engine.get_metrics(&config.name);
    let extracted_metrics = extract_upstream_metrics(score.as_ref(), metrics_data, &health);

    Upstream {
        id: id_of(manager, upstream),
        name: config.name.to_string(),
        url: mask_url(&config.url),
        ws_url: config.ws_url.as_deref().map(mask_url),
        enabled: true,
        status: match circuit_breaker_state {
            _ if !health.is_healthy => UpstreamStatus::Unhealthy,
            // It gets no requests at the moment
            CircuitBreakerState::Open => UpstreamStatus::Degraded,
            _ => UpstreamStatus::Healthy,
        },
        circuit_breaker_state,
        composite_score: extracted_metrics.composite_score,
        latency_p90: extracted_metrics.latency_p90,
        error_rate: extracted_metrics.error_rate,
        throttle_rate: extracted_metrics.throttle_rate,
        block_lag,
        requests_handled: extracted_metrics.requests_handled,
        calls: calls_to(manager, &config.name),
        weight: upstream.weight(),
        ws_connected: upstream.is_websocket_connected(),
    }
}

/// Describes a dynamic upstream that is disabled, and therefore has no metrics except for the calls
/// that it got before.
fn describe_disabled_upstream(
    manager: &UpstreamManager,
    upstream: DynamicUpstreamConfig,
) -> Upstream {
    Upstream {
        calls: calls_to(manager, &upstream.name),
        id: upstream.id,
        name: upstream.name,
        url: mask_url(&upstream.url),
        ws_url: upstream.ws_url.as_deref().map(mask_url),
        enabled: false,
        status: UpstreamStatus::Unhealthy,
        circuit_breaker_state: CircuitBreakerState::Closed,
        composite_score: 0.0,
        latency_p90: 0,
        error_rate: 0.0,
        throttle_rate: 0.0,
        block_lag: 0,
        requests_handled: 0,
        weight: upstream.weight,
        ws_connected: false,
    }
}

/// Adds to the answer whether the changes of the upstreams could be stored.
fn changed<T>(upstreams: &UpstreamManager, result: T) -> Json<Changed<T>> {
    let unsaved_changes = upstreams.get_dynamic_registry().has_unsaved_changes();
    Json(Changed { result, unsaved_changes })
}

/// Finds an active upstream by its name.
fn find_active(upstreams: &UpstreamManager, name: &str) -> Option<Arc<UpstreamEndpoint>> {
    let active = upstreams.get_all_upstreams();
    active.iter().find(|upstream| *upstream.config().name == *name).cloned()
}

/// Checks an upstream that was just added or replaced, because it counts as healthy until then.
///
/// The check goes on if it takes longer than [`FIRST_CHECK_TIMEOUT`], or if the client closes the
/// connection.
async fn check_new_upstream(upstream: Arc<UpstreamEndpoint>) {
    let check = tokio::spawn(async move { upstream.first_health_check().await });
    let _ = tokio::time::timeout(FIRST_CHECK_TIMEOUT, check).await;
}

/// GET /admin/upstreams
///
/// Lists all upstreams with current metrics. Disabled upstreams are at the end.
#[utoipa::path(
    get,
    path = "/admin/upstreams",
    tag = "Upstreams",
    responses(
        (status = 200, description = "List of upstreams", body = Vec<Upstream>)
    )
)]
pub async fn list_upstreams(State(state): State<AdminState>) -> impl IntoResponse {
    let manager = state.proxy_engine.get_upstream_manager();
    let mut result = Vec::new();
    for upstream in manager.get_all_upstreams().iter() {
        result.push(describe_upstream(&state, upstream).await);
    }
    let disabled = manager.list_dynamic_upstreams().into_iter().filter(|u| !u.enabled);
    result.extend(disabled.map(|u| describe_disabled_upstream(manager, u)));

    Json(result)
}

/// GET /admin/upstreams/:id
///
/// Gets a single upstream by ID.
#[utoipa::path(
    get,
    path = "/admin/upstreams/{id}",
    tag = "Upstreams",
    params(
        ("id" = String, Path, description = "Upstream ID")
    ),
    responses(
        (status = 200, description = "Upstream details", body = Upstream),
        (status = 404, description = "Upstream not found")
    )
)]
pub async fn get_upstream(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Result<Json<Upstream>, (StatusCode, String)> {
    let manager = state.proxy_engine.get_upstream_manager();
    let disabled = resolve_name(manager, &id)
        .and_then(|name| manager.get_dynamic_registry().get_by_name(&name))
        .filter(|upstream| !upstream.enabled);
    if let Some(upstream) = disabled {
        return Ok(Json(describe_disabled_upstream(manager, upstream)));
    }

    let upstream = find_upstream(manager, &id)?;
    Ok(Json(describe_upstream(&state, &upstream).await))
}

/// GET /admin/upstreams/:id/metrics
///
/// Gets detailed metrics for an upstream including scoring breakdown, circuit breaker state, and
/// request distribution.
#[allow(clippy::too_many_lines)]
#[utoipa::path(
    get,
    path = "/admin/upstreams/{id}/metrics",
    tag = "Upstreams",
    params(
        ("id" = String, Path, description = "Upstream ID")
    ),
    responses(
        (status = 200, description = "Detailed upstream metrics", body = UpstreamMetrics),
        (status = 404, description = "Upstream not found"),
        (status = 409, description = "Upstream is disabled")
    )
)]
pub async fn get_upstream_metrics(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Result<Json<UpstreamMetrics>, (StatusCode, String)> {
    let scoring_engine = state.proxy_engine.get_upstream_manager().get_scoring_engine();
    let u = find_upstream(state.proxy_engine.get_upstream_manager(), &id)?;

    let config = u.config();
    let health = u.get_health().await;
    let cb_state = u.get_circuit_breaker_state().await;
    let cb_failures = u.get_circuit_breaker_failure_count().await;

    let score = scoring_engine.get_score(&config.name);
    let upstream = describe_upstream(&state, &u).await;

    // Scoring breakdown from actual scoring engine
    let scoring_breakdown = if let Some(score) = score {
        let weights = scoring_engine.get_config().weights;
        vec![
            UpstreamScoringFactor {
                factor: "Latency".to_string(),
                weight: weights.latency,
                score: score.latency_factor,
                value: format!(
                    "P90: {}ms, P99: {}ms",
                    score.latency_p90_ms.unwrap_or(0),
                    score.latency_p99_ms.unwrap_or(0)
                ),
            },
            UpstreamScoringFactor {
                factor: "Error Rate".to_string(),
                weight: weights.error_rate,
                score: score.error_rate_factor,
                value: format!("{:.2}%", score.error_rate * 100.0),
            },
            UpstreamScoringFactor {
                factor: "Throttle Rate".to_string(),
                weight: weights.throttle_rate,
                score: score.throttle_factor,
                value: format!("{:.2}%", score.throttle_rate * 100.0),
            },
            UpstreamScoringFactor {
                factor: "Block Lag".to_string(),
                weight: weights.block_head_lag,
                score: score.block_lag_factor,
                value: format!("{} blocks behind", score.block_head_lag),
            },
            UpstreamScoringFactor {
                factor: "Load".to_string(),
                weight: weights.total_requests,
                score: score.load_factor,
                value: format!("{} requests", score.total_requests),
            },
        ]
    } else {
        // Fallback when no score is available
        vec![
            UpstreamScoringFactor {
                factor: "Latency".to_string(),
                weight: defaults::LATENCY_WEIGHT,
                score: 0.0,
                value: format!("P99: {}ms (insufficient data)", health.latency_p99_ms.unwrap_or(0)),
            },
            UpstreamScoringFactor {
                factor: "Error Rate".to_string(),
                weight: defaults::ERROR_RATE_WEIGHT,
                score: 0.0,
                value: format!("{:.2}% (insufficient data)", upstream.error_rate * 100.0),
            },
            UpstreamScoringFactor {
                factor: "Block Lag".to_string(),
                weight: defaults::BLOCK_LAG_WEIGHT,
                score: 0.0,
                value: format!("{} blocks (insufficient data)", upstream.block_lag),
            },
        ]
    };

    // Calculate time remaining until circuit breaker transitions from Open to HalfOpen
    let time_remaining = u.circuit_breaker().get_time_remaining().await.map(|d| d.as_secs());

    let circuit_breaker = CircuitBreakerMetrics {
        state: convert_cb_state(cb_state),
        failure_threshold: config.circuit_breaker_threshold,
        current_failures: cb_failures,
        time_remaining,
    };

    // Request distribution (placeholder - TODO: implement per-method tracking in future)
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let request_distribution = vec![UpstreamRequestDistribution {
        method: "all".to_string(),
        requests: upstream.requests_handled,
        success: upstream
            .requests_handled
            .saturating_sub((upstream.requests_handled as f64 * upstream.error_rate) as u64),
        failed: (upstream.requests_handled as f64 * upstream.error_rate) as u64,
    }];

    let metrics =
        UpstreamMetrics { upstream, scoring_breakdown, circuit_breaker, request_distribution };

    Ok(Json(metrics))
}

/// POST /admin/upstreams/:id/health-check
///
/// Triggers an immediate health check for an upstream.
#[utoipa::path(
    post,
    path = "/admin/upstreams/{id}/health-check",
    tag = "Upstreams",
    params(
        ("id" = String, Path, description = "Upstream ID")
    ),
    responses(
        (status = 200, description = "Health check result", body = HealthCheckResult),
        (status = 404, description = "Upstream not found"),
        (status = 409, description = "Upstream is disabled")
    )
)]
pub async fn trigger_health_check(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<HealthCheckResult>, (StatusCode, String)> {
    let correlation_id = crate::admin::get_correlation_id(&headers);

    let u = find_upstream(state.proxy_engine.get_upstream_manager(), &id)?;

    let upstream_name = u.config().name.to_string();

    // Perform health check
    let start = std::time::Instant::now();
    let is_healthy = u.health_check().await;
    #[allow(clippy::cast_possible_truncation)]
    let latency = start.elapsed().as_millis() as u64;

    tracing::info!(
        correlation_id = ?correlation_id,
        upstream = %upstream_name,
        upstream_id = %id,
        is_healthy = is_healthy,
        latency_ms = latency,
        "triggered health check"
    );

    let response = HealthCheckResult {
        upstream_id: id,
        success: is_healthy,
        latency: Some(latency),
        error: if is_healthy {
            None
        } else {
            Some("Health check failed".to_string())
        },
    };

    Ok(Json(response))
}

/// POST /admin/upstreams/health-check
///
/// Triggers health checks for all upstreams in parallel.
#[utoipa::path(
    post,
    path = "/admin/upstreams/health-check",
    tag = "Upstreams",
    responses(
        (status = 200, description = "Bulk health check results", body = BulkHealthCheckResponse),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn trigger_all_health_checks(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let correlation_id = crate::admin::get_correlation_id(&headers);
    let manager = state.proxy_engine.get_upstream_manager();
    let upstreams = manager.get_all_upstreams();

    tracing::info!(
        correlation_id = ?correlation_id,
        upstream_count = upstreams.len(),
        "triggered bulk health check for all upstreams"
    );

    // Run all health checks in parallel using futures::future::join_all
    let health_check_futures: Vec<_> = upstreams
        .iter()
        .map(|u| {
            let upstream = u.clone();
            let id = id_of(manager, u);
            async move {
                let start = std::time::Instant::now();
                let is_healthy = upstream.health_check().await;
                #[allow(clippy::cast_possible_truncation)]
                let latency = start.elapsed().as_millis() as u64;

                HealthCheckResult {
                    upstream_id: id,
                    success: is_healthy,
                    latency: Some(latency),
                    error: if is_healthy {
                        None
                    } else {
                        Some("Health check failed".to_string())
                    },
                }
            }
        })
        .collect();

    let results = futures::future::join_all(health_check_futures).await;

    let response = BulkHealthCheckResponse { success: true, checked: results.len(), results };

    Json(response)
}

/// PUT /admin/upstreams/:id/circuit-breaker/reset
///
/// Resets the circuit breaker for an upstream, closing it and clearing failure count.
///
/// Also runs a health check, because an upstream that is marked as unhealthy would get no requests
/// until the next one.
#[utoipa::path(
    put,
    path = "/admin/upstreams/{id}/circuit-breaker/reset",
    tag = "Upstreams",
    params(
        ("id" = String, Path, description = "Upstream ID")
    ),
    responses(
        (status = 200, description = "Circuit breaker reset successfully", body = CircuitBreakerResetResponse),
        (status = 404, description = "Upstream not found"),
        (status = 409, description = "Upstream is disabled")
    )
)]
pub async fn reset_circuit_breaker(
    State(state): State<AdminState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<CircuitBreakerResetResponse>, (StatusCode, String)> {
    let correlation_id = crate::admin::get_correlation_id(&headers);

    let u = find_upstream(state.proxy_engine.get_upstream_manager(), &id)?;

    u.reset_circuit_breaker().await;
    let is_healthy = u.health_check().await;

    let upstream_name = u.config().name.to_string();

    // Audit log the circuit breaker reset
    audit::log_update("upstream_circuit_breaker", &id, Some(addr), None);

    tracing::info!(
        correlation_id = ?correlation_id,
        upstream = %upstream_name,
        upstream_id = %id,
        is_healthy,
        "reset circuit breaker"
    );

    Ok(Json(CircuitBreakerResetResponse { success: true, healthy: is_healthy }))
}

/// PUT /admin/upstreams/:id/weight
///
/// Updates the load balancing weight for an upstream. Its health and circuit breaker do not
/// change.
///
/// For an upstream from the configuration file, this lasts until the next restart.
#[utoipa::path(
    put,
    path = "/admin/upstreams/{id}/weight",
    tag = "Upstreams",
    params(
        ("id" = String, Path, description = "Upstream ID")
    ),
    request_body = crate::admin::types::UpdateWeightRequest,
    responses(
        (status = 200, description = "Weight updated successfully", body = Changed<SuccessResponse>),
        (status = 400, description = "Invalid weight"),
        (status = 404, description = "Upstream not found")
    )
)]
pub async fn update_weight(
    State(state): State<AdminState>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    Json(request): Json<crate::admin::types::UpdateWeightRequest>,
) -> Result<Json<Changed<SuccessResponse>>, (StatusCode, String)> {
    let correlation_id = crate::admin::get_correlation_id(&headers);

    // Validate weight
    validate_weight(request.weight).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let manager = state.proxy_engine.get_upstream_manager();
    let upstream_name = resolve_name(manager, &id).ok_or_else(upstream_not_found)?;
    let old_weight = manager
        .set_weight(&upstream_name, request.weight)
        .ok_or_else(upstream_not_found)?;

    // Audit log with before/after weight
    let details = serde_json::json!({
        "weight": {
            "old": old_weight,
            "new": request.weight
        }
    });
    audit::log_update("upstream", &id, Some(addr), Some(details));

    tracing::info!(
        correlation_id = ?correlation_id,
        upstream = %upstream_name,
        new_weight = request.weight,
        "updated upstream weight"
    );

    // Weights of configured upstreams are never stored
    if manager.get_dynamic_registry().get_by_name(&upstream_name).is_none() {
        let result = SuccessResponse { success: true };
        return Ok(Json(Changed { result, unsaved_changes: false }));
    }
    Ok(changed(manager, SuccessResponse { success: true }))
}

/// GET /admin/upstreams/:id/latency-distribution
///
/// Gets latency percentiles over time for a specific upstream.
#[utoipa::path(
    get,
    path = "/admin/upstreams/{id}/latency-distribution",
    tag = "Upstreams",
    params(
        ("id" = String, Path, description = "Upstream ID"),
        ("timeRange" = Option<String>, Query, description = "Time range (e.g., '1h', '24h', '7d')")
    ),
    responses(
        (status = 200, description = "Latency distribution data", body = Vec<LatencyDataPoint>),
        (status = 404, description = "Upstream not found")
    )
)]
pub async fn get_latency_distribution(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    Query(query): Query<TimeRangeQuery>,
) -> Result<Json<Vec<LatencyDataPoint>>, (StatusCode, String)> {
    let upstream = find_upstream(state.proxy_engine.get_upstream_manager(), &id)?;

    let upstream_name = upstream.config().name.to_string();

    // Try to query from Prometheus if available
    if let Some(prometheus_client) = &state.prometheus_client {
        let time_range = parse_time_range(&query.time_range);

        tracing::debug!(
            upstream = %upstream_name,
            time_range = %query.time_range,
            "querying latency distribution for upstream from Prometheus"
        );

        // Query per-upstream latency percentiles from Prometheus
        match prometheus_client
            .get_upstream_latency_percentiles(&upstream_name, time_range)
            .await
        {
            Ok(data) => return Ok(Json(data)),
            Err(e) => {
                tracing::warn!(
                    upstream = %upstream_name,
                    error = %e,
                    "failed to query latency distribution from Prometheus"
                );
                // Fall through to return empty data
            }
        }
    }

    // No Prometheus client available or query failed
    Ok(Json(Vec::new()))
}

/// GET /admin/upstreams/:id/health-history
///
/// Gets recent health check results for an upstream.
#[utoipa::path(
    get,
    path = "/admin/upstreams/{id}/health-history",
    tag = "Upstreams",
    params(
        ("id" = String, Path, description = "Upstream ID"),
        ("limit" = Option<usize>, Query, description = "Maximum number of entries (default: 50)")
    ),
    responses(
        (status = 200, description = "Health history entries", body = Vec<HealthHistoryEntry>),
        (status = 404, description = "Upstream not found")
    )
)]
pub async fn get_health_history(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    Query(params): Query<HealthHistoryQuery>,
) -> Result<Json<Vec<HealthHistoryEntry>>, (StatusCode, String)> {
    let upstream = find_upstream(state.proxy_engine.get_upstream_manager(), &id)?;

    let limit = params.limit.unwrap_or(50);

    // Get health history from the upstream
    let history = upstream.get_health_history(limit).await;

    // Convert internal HealthHistoryEntry to API HealthHistoryEntry
    let entries: Vec<HealthHistoryEntry> = history
        .into_iter()
        .map(|entry| HealthHistoryEntry {
            timestamp: entry.timestamp.to_rfc3339(),
            healthy: entry.healthy,
            latency_ms: entry.latency_ms,
            error: entry.error,
        })
        .collect();

    tracing::debug!(
        upstream_id = %id,
        count = entries.len(),
        limit = limit,
        "returning health history"
    );

    Ok(Json(entries))
}

/// Query parameters for health history endpoint.
#[derive(Debug, serde::Deserialize)]
pub struct HealthHistoryQuery {
    pub limit: Option<usize>,
}

/// GET /admin/upstreams/:id/request-distribution
///
/// Gets request distribution by RPC method for a specific upstream.
#[utoipa::path(
    get,
    path = "/admin/upstreams/{id}/request-distribution",
    tag = "Upstreams",
    params(
        ("id" = String, Path, description = "Upstream ID"),
        ("timeRange" = Option<String>, Query, description = "Time range (e.g., '1h', '24h', '7d')")
    ),
    responses(
        (status = 200, description = "Request distribution by method", body = Vec<RequestMethodData>),
        (status = 404, description = "Upstream not found")
    )
)]
pub async fn get_request_distribution(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    Query(query): Query<TimeRangeQuery>,
) -> Result<Json<Vec<RequestMethodData>>, (StatusCode, String)> {
    let upstream = find_upstream(state.proxy_engine.get_upstream_manager(), &id)?;

    let upstream_name = upstream.config().name.to_string();

    // Try to query from Prometheus if available
    if let Some(prometheus_client) = &state.prometheus_client {
        let time_range = parse_time_range(&query.time_range);

        tracing::debug!(
            upstream = %upstream_name,
            time_range = %query.time_range,
            "querying request distribution for upstream from Prometheus"
        );

        // Query per-upstream request distribution by method from Prometheus
        match prometheus_client
            .get_upstream_request_by_method(&upstream_name, time_range)
            .await
        {
            Ok(data) => return Ok(Json(data)),
            Err(e) => {
                tracing::warn!(
                    upstream = %upstream_name,
                    error = %e,
                    "failed to query request distribution from Prometheus"
                );
                // Fall through to return empty data
            }
        }
    }

    // No Prometheus client available or query failed
    Ok(Json(Vec::new()))
}

/// POST /admin/upstreams
///
/// Creates a new dynamic upstream.
#[utoipa::path(
    post,
    path = "/admin/upstreams",
    tag = "Upstreams",
    request_body = crate::admin::types::CreateUpstreamRequest,
    responses(
        (status = 200, description = "Upstream created", body = Changed<UpstreamResponse>),
        (status = 400, description = "Invalid request"),
        (status = 409, description = "Upstream name conflicts")
    )
)]
pub async fn create_upstream(
    State(state): State<AdminState>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(request): Json<crate::admin::types::CreateUpstreamRequest>,
) -> Result<Json<Changed<UpstreamResponse>>, (StatusCode, String)> {
    let correlation_id = crate::admin::get_correlation_id(&headers);

    // Validate input
    validate_url(&request.url, HTTP_SCHEMES).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    if let Some(ref ws_url) = request.ws_url {
        validate_url(ws_url, WS_SCHEMES).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    }
    validate_weight(request.weight).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    // Convert to core request
    let core_request = CoreCreateUpstreamRequest {
        name: request.name,
        url: request.url,
        ws_url: request.ws_url,
        weight: request.weight,
        chain_id: request.chain_id,
        timeout_seconds: request.timeout_seconds,
    };

    // Create dynamic upstream
    let manager = state.proxy_engine.get_upstream_manager();
    reject_used_name(manager, &core_request.name)?;
    let dynamic_config = manager
        .add_dynamic_upstream(core_request)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    // Convert to response
    let response = UpstreamResponse {
        id: dynamic_config.id.clone(),
        name: dynamic_config.name.clone(),
        url: mask_url(&dynamic_config.url),
        ws_url: dynamic_config.ws_url.as_ref().map(|u| mask_url(u)),
        weight: dynamic_config.weight,
        chain_id: dynamic_config.chain_id,
        timeout_seconds: dynamic_config.timeout_seconds,
        enabled: dynamic_config.enabled,
        created_at: dynamic_config.created_at,
        updated_at: dynamic_config.updated_at,
    };

    // Audit log the creation
    audit::log_create("upstream", &response.id, Some(addr));

    tracing::info!(
        correlation_id = ?correlation_id,
        id = %response.id,
        name = %response.name,
        "created dynamic upstream via admin API"
    );

    let answer = changed(manager, response);
    if let Some(upstream) = find_active(manager, &answer.result.name) {
        check_new_upstream(upstream).await;
    }
    Ok(answer)
}

/// PUT /admin/upstreams/:id
///
/// Updates an existing dynamic upstream.
#[utoipa::path(
    put,
    path = "/admin/upstreams/{id}",
    tag = "Upstreams",
    params(
        ("id" = String, Path, description = "Upstream ID")
    ),
    request_body = crate::admin::types::UpdateUpstreamRequest,
    responses(
        (status = 200, description = "Upstream updated", body = Changed<UpstreamResponse>),
        (status = 400, description = "Invalid request"),
        (status = 403, description = "Cannot modify config-based upstream"),
        (status = 404, description = "Upstream not found"),
        (status = 409, description = "Upstream name conflicts")
    )
)]
pub async fn update_upstream(
    State(state): State<AdminState>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    Json(request): Json<crate::admin::types::UpdateUpstreamRequest>,
) -> Result<Json<Changed<UpstreamResponse>>, (StatusCode, String)> {
    let correlation_id = crate::admin::get_correlation_id(&headers);

    let manager = state.proxy_engine.get_upstream_manager();
    let id = find_dynamic_upstream(manager, &id)?;

    // Clients can send back what they got from this API, where the URLs are masked
    let current = manager.get_dynamic_registry().get(&id).ok_or_else(upstream_not_found)?;
    let new_url = request.url.filter(|url| *url != mask_url(&current.url));
    let new_ws_url = match (request.ws_url, current.ws_url) {
        (Some(Some(url)), Some(current)) if url == mask_url(&current) => Some(Some(current)),
        (new_ws_url, _) => new_ws_url,
    };

    // Validate optional fields if provided
    if let Some(ref url) = new_url {
        validate_url(url, HTTP_SCHEMES).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    }
    if let Some(Some(ref ws_url)) = new_ws_url {
        validate_url(ws_url, WS_SCHEMES).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    }
    if let Some(weight) = request.weight {
        validate_weight(weight).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    }

    let old_name = resolve_name(manager, &id);
    if let Some(name) = request.name.as_deref() {
        if old_name.as_deref() != Some(name) {
            reject_used_name(manager, name)?;
        }
    }

    // Convert to core request
    let core_request = CoreUpdateUpstreamRequest {
        name: request.name,
        url: new_url,
        ws_url: new_ws_url,
        weight: request.weight,
        enabled: request.enabled,
    };

    let previous = old_name.as_deref().and_then(|name| find_active(manager, name));
    let was_usable = match &previous {
        Some(previous) => previous.is_healthy().await,
        None => true,
    };

    // Update dynamic upstream
    let dynamic_config = manager.update_dynamic_upstream(&id, &core_request).map_err(|e| {
        if e.to_string().contains("not found") {
            (StatusCode::NOT_FOUND, e.to_string())
        } else {
            (StatusCode::BAD_REQUEST, e.to_string())
        }
    })?;

    // A new name or URL makes it a new upstream. If the old one was down, it must not look as if
    // this has changed before it is known
    let new = find_active(manager, &dynamic_config.name)
        .filter(|new| previous.as_ref().is_none_or(|previous| !Arc::ptr_eq(previous, new)));
    if let Some(new) = new.as_ref().filter(|_| !was_usable) {
        new.wait_for_health_check().await;
    }

    if let Some(old_name) = old_name.filter(|name| *name != dynamic_config.name) {
        state
            .proxy_engine
            .get_alert_manager()
            .rename_upstream(&old_name, &dynamic_config.name);
    }

    // Convert to response
    let response = UpstreamResponse {
        id: dynamic_config.id.clone(),
        name: dynamic_config.name.clone(),
        url: mask_url(&dynamic_config.url),
        ws_url: dynamic_config.ws_url.as_ref().map(|u| mask_url(u)),
        weight: dynamic_config.weight,
        chain_id: dynamic_config.chain_id,
        timeout_seconds: dynamic_config.timeout_seconds,
        enabled: dynamic_config.enabled,
        created_at: dynamic_config.created_at,
        updated_at: dynamic_config.updated_at,
    };

    // Audit log the update
    audit::log_update("upstream", &response.id, Some(addr), None);

    tracing::info!(
        correlation_id = ?correlation_id,
        id = %response.id,
        name = %response.name,
        "updated dynamic upstream via admin API"
    );

    let answer = changed(manager, response);
    if let Some(new) = new {
        check_new_upstream(new).await;
    }
    Ok(answer)
}

/// DELETE /admin/upstreams/:id
///
/// Deletes a dynamic upstream.
#[utoipa::path(
    delete,
    path = "/admin/upstreams/{id}",
    tag = "Upstreams",
    params(
        ("id" = String, Path, description = "Upstream ID")
    ),
    responses(
        (status = 200, description = "Upstream deleted", body = Changed<SuccessResponse>),
        (status = 403, description = "Cannot delete config-based upstream"),
        (status = 404, description = "Upstream not found")
    )
)]
pub async fn delete_upstream(
    State(state): State<AdminState>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
) -> Result<Json<Changed<SuccessResponse>>, (StatusCode, String)> {
    let correlation_id = crate::admin::get_correlation_id(&headers);
    let manager = state.proxy_engine.get_upstream_manager();
    let id = find_dynamic_upstream(manager, &id)?;

    // Remove dynamic upstream
    manager.remove_dynamic_upstream(&id).map_err(|e| {
        if e.to_string().contains("not found") {
            (StatusCode::NOT_FOUND, e.to_string())
        } else {
            (StatusCode::FORBIDDEN, e.to_string())
        }
    })?;

    // Audit log the deletion
    audit::log_delete("upstream", &id, Some(addr));

    tracing::info!(
        correlation_id = ?correlation_id,
        id = %id,
        "deleted dynamic upstream via admin API"
    );

    Ok(changed(manager, SuccessResponse { success: true }))
}
