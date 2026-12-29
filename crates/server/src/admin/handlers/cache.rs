//! Cache endpoint handlers.

#![allow(clippy::missing_errors_doc)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_possible_truncation)]

use axum::{
    extract::{ConnectInfo, State},
    response::IntoResponse,
    Json,
};
use std::net::SocketAddr;

use crate::admin::{
    audit,
    prometheus::parse_time_range,
    types::{
        BlockCacheStats, CacheHitByMethod, CacheHitDataPoint, CacheSettingsResponse, CacheStats,
        DataSource, LogCacheStats, MemoryAllocation, MetricsDataResponse, TimeRangeQuery,
        TransactionCacheStats,
    },
    AdminState,
};

/// Usual size of a header with its withdrawals, in bytes. These four are from generated blocks that
/// are as large as those of Ethereum mainnet, and are only used for the size of a full cache.
const HEADER_BYTES: usize = 4000;
/// Usual size of a list of transaction hashes, in bytes.
const BODY_BYTES: usize = 6000;
/// Usual size of a transaction, in bytes.
const TRANSACTION_BYTES: usize = 900;
/// Usual size of a receipt without logs, in bytes.
const RECEIPT_BYTES: usize = 700;

/// Returns how much memory the logs and their indexes take.
fn log_cache_memory(stats: &prism_core::cache::types::CacheStats) -> usize {
    stats.bitmap_memory_usage + stats.log_store_memory
}

/// Formats bytes into human-readable string.
fn format_bytes(bytes: usize) -> String {
    const KB: usize = 1024;
    const MB: usize = KB * 1024;
    const GB: usize = MB * 1024;

    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.0} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.0} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Calculates hit rate as a percentage from hits and misses.
///
/// Returns 0.0 if total (hits + misses) is zero to avoid division by zero.
fn calculate_hit_rate(hits: u64, misses: u64) -> f64 {
    let total = hits + misses;
    if total > 0 {
        (hits as f64 / total as f64) * 100.0
    } else {
        0.0
    }
}

/// GET /admin/cache/stats
///
/// Returns current cache statistics.
#[utoipa::path(
    get,
    path = "/admin/cache/stats",
    tag = "Cache",
    responses(
        (status = 200, description = "Current cache statistics", body = CacheStats)
    )
)]
pub async fn get_stats(State(state): State<AdminState>) -> impl IntoResponse {
    let cache_stats_raw = state.proxy_engine.get_cache_manager().get_stats().await;

    // Calculate hit rates using helper
    let block_hit_rate =
        calculate_hit_rate(cache_stats_raw.block_cache_hits, cache_stats_raw.block_cache_misses);

    // Combined transaction/receipt hit rate
    let combined_tx_hits =
        cache_stats_raw.transaction_cache_hits + cache_stats_raw.receipt_cache_hits;
    let combined_tx_misses =
        cache_stats_raw.transaction_cache_misses + cache_stats_raw.receipt_cache_misses;
    let combined_tx_hit_rate = calculate_hit_rate(combined_tx_hits, combined_tx_misses);

    // Log partial fulfillment rate (partial hits as percentage of all log requests)
    let log_total = cache_stats_raw.log_cache_hits +
        cache_stats_raw.log_cache_misses +
        cache_stats_raw.log_cache_partial_hits;
    let log_partial_rate = if log_total > 0 {
        (cache_stats_raw.log_cache_partial_hits as f64 / log_total as f64) * 100.0
    } else {
        0.0
    };

    let cache_stats = CacheStats {
        block_cache: BlockCacheStats {
            hot_window_size: cache_stats_raw.hot_window_size,
            lru_entries: cache_stats_raw.header_cache_size + cache_stats_raw.body_cache_size,
            memory_usage: format_bytes(cache_stats_raw.block_memory),
            hit_rate: block_hit_rate,
        },
        log_cache: LogCacheStats {
            chunk_count: cache_stats_raw.exact_result_count,
            indexed_blocks: cache_stats_raw.log_store_size,
            memory_usage: format_bytes(log_cache_memory(&cache_stats_raw)),
            partial_fulfillment: log_partial_rate,
        },
        transaction_cache: TransactionCacheStats {
            entries: cache_stats_raw.transaction_cache_size,
            receipt_entries: cache_stats_raw.receipt_cache_size,
            memory_usage: format_bytes(cache_stats_raw.transaction_memory),
            hit_rate: combined_tx_hit_rate,
        },
    };

    Json(cache_stats)
}

/// GET /admin/cache/hit-rate
///
/// Returns cache hit rate over time with data source indicator.
#[utoipa::path(
    get,
    path = "/admin/cache/hit-rate",
    tag = "Cache",
    params(
        ("timeRange" = Option<String>, Query, description = "Time range: 24h, 7d, 30d (default: 24h)")
    ),
    responses(
        (status = 200, description = "Cache hit rate time series data with data source indicator", body = MetricsDataResponse<Vec<CacheHitDataPoint>>)
    )
)]
pub async fn get_hit_rate(
    State(state): State<AdminState>,
    axum::extract::Query(query): axum::extract::Query<TimeRangeQuery>,
) -> impl IntoResponse {
    // Query Prometheus for historical data if available
    if let Some(ref prom_client) = state.prometheus_client {
        let time_range = parse_time_range(&query.time_range);
        match prom_client.get_cache_hit_rate(time_range).await {
            Ok(data) if !data.is_empty() => {
                return Json(MetricsDataResponse::from_prometheus(data));
            }
            Ok(_) => {
                tracing::debug!("no cache hit rate data from Prometheus");
            }
            Err(e) => {
                tracing::warn!("failed to query Prometheus for cache hit rate: {}", e);
            }
        }
    }

    // Fallback to in-memory snapshot when Prometheus is unavailable
    let cache_stats_raw = state.proxy_engine.get_cache_manager().get_stats().await;

    // Calculate current hit/miss rates from in-memory stats
    let total_hits = cache_stats_raw.block_cache_hits +
        cache_stats_raw.transaction_cache_hits +
        cache_stats_raw.receipt_cache_hits +
        cache_stats_raw.log_cache_hits;
    let total_partial = cache_stats_raw.log_cache_partial_hits;
    let total_misses = cache_stats_raw.block_cache_misses +
        cache_stats_raw.transaction_cache_misses +
        cache_stats_raw.receipt_cache_misses +
        cache_stats_raw.log_cache_misses;

    let total = total_hits + total_partial + total_misses;
    let (hit_pct, partial_pct, miss_pct) = if total > 0 {
        (
            (total_hits as f64 / total as f64) * 100.0,
            (total_partial as f64 / total as f64) * 100.0,
            (total_misses as f64 / total as f64) * 100.0,
        )
    } else {
        (0.0, 0.0, 100.0)
    };

    let data = vec![CacheHitDataPoint {
        timestamp: chrono::Utc::now().to_rfc3339(),
        hit: hit_pct,
        partial: partial_pct,
        miss: miss_pct,
    }];

    let warning = if state.prometheus_client.is_some() {
        "Prometheus query failed, showing in-memory snapshot"
    } else {
        "Prometheus not configured, showing in-memory snapshot"
    };

    Json(MetricsDataResponse {
        data,
        source: DataSource::InMemory,
        warning: Some(warning.to_string()),
    })
}

/// GET /admin/cache/hit-by-method
///
/// Returns cache hit rate by RPC method with data source indicator.
#[utoipa::path(
    get,
    path = "/admin/cache/hit-by-method",
    tag = "Cache",
    responses(
        (status = 200, description = "Cache hit rate breakdown by RPC method with data source indicator", body = MetricsDataResponse<Vec<CacheHitByMethod>>)
    )
)]
pub async fn get_hit_by_method(State(state): State<AdminState>) -> impl IntoResponse {
    // Note: Prometheus doesn't currently track cache hit rates by method,
    // so we always use in-memory data from the CacheManager
    let cache_stats_raw = state.proxy_engine.get_cache_manager().get_stats().await;

    // Calculate hit rates per method type using helper
    let block_hit_rate =
        calculate_hit_rate(cache_stats_raw.block_cache_hits, cache_stats_raw.block_cache_misses);

    // For logs, partial hits count as cache hits (data was partially served from cache)
    let log_hits = cache_stats_raw.log_cache_hits + cache_stats_raw.log_cache_partial_hits;
    let log_hit_rate = calculate_hit_rate(log_hits, cache_stats_raw.log_cache_misses);

    let tx_hit_rate = calculate_hit_rate(
        cache_stats_raw.transaction_cache_hits,
        cache_stats_raw.transaction_cache_misses,
    );
    let receipt_hit_rate = calculate_hit_rate(
        cache_stats_raw.receipt_cache_hits,
        cache_stats_raw.receipt_cache_misses,
    );

    let data: Vec<CacheHitByMethod> = vec![
        CacheHitByMethod { method: "eth_getBlockByNumber".to_string(), hit_rate: block_hit_rate },
        CacheHitByMethod { method: "eth_getLogs".to_string(), hit_rate: log_hit_rate },
        CacheHitByMethod { method: "eth_getTransactionByHash".to_string(), hit_rate: tx_hit_rate },
        CacheHitByMethod {
            method: "eth_getTransactionReceipt".to_string(),
            hit_rate: receipt_hit_rate,
        },
    ];

    Json(MetricsDataResponse::from_in_memory(data))
}

/// GET /admin/cache/memory-allocation
///
/// Returns memory usage breakdown.
#[utoipa::path(
    get,
    path = "/admin/cache/memory-allocation",
    tag = "Cache",
    responses(
        (status = 200, description = "Memory allocation breakdown by cache type", body = Vec<MemoryAllocation>)
    )
)]
pub async fn get_memory_allocation(State(state): State<AdminState>) -> impl IntoResponse {
    let cache_stats_raw = state.proxy_engine.get_cache_manager().get_stats().await;

    let allocations = vec![
        MemoryAllocation {
            label: "Block Cache".to_string(),
            value: cache_stats_raw.block_memory as u64,
            color: "bg-primary".to_string(),
        },
        MemoryAllocation {
            label: "Log Cache".to_string(),
            value: log_cache_memory(&cache_stats_raw) as u64,
            color: "bg-accent".to_string(),
        },
        MemoryAllocation {
            label: "Transaction Cache".to_string(),
            value: cache_stats_raw.transaction_memory as u64,
            color: "bg-secondary".to_string(),
        },
    ];

    Json(allocations)
}

/// GET /admin/cache/settings
///
/// Returns current cache configuration.
#[utoipa::path(
    get,
    path = "/admin/cache/settings",
    tag = "Cache",
    responses(
        (status = 200, description = "Current cache configuration", body = CacheSettingsResponse)
    )
)]
pub async fn get_settings(State(state): State<AdminState>) -> impl IntoResponse {
    let config = &state.config.cache.manager_config;

    // Calculate estimated max sizes from config entry counts
    let blocks = &config.block_cache;
    let block_max_bytes = blocks.max_headers * HEADER_BYTES + blocks.max_bodies * BODY_BYTES;
    let transactions = &config.transaction_cache;
    let tx_max_bytes = transactions.max_transactions * TRANSACTION_BYTES +
        transactions.max_receipts * RECEIPT_BYTES;

    let settings = CacheSettingsResponse {
        retain_blocks: config.retain_blocks as usize,
        block_cache_max_size: format_bytes(block_max_bytes),
        // It has all logs of the newest blocks, and there is no limit for their number
        log_cache_max_size: "No fixed limit".to_string(),
        transaction_cache_max_size: format_bytes(tx_max_bytes),
        cleanup_interval: config.cleanup_interval_seconds,
    };

    Json(settings)
}

/// POST /admin/cache/clear
///
/// Clears specific cache types.
#[utoipa::path(
    post,
    path = "/admin/cache/clear",
    tag = "Cache",
    request_body = crate::admin::types::ClearCacheRequest,
    responses(
        (status = 200, description = "Cache cleared successfully", body = crate::admin::types::SuccessResponse),
        (status = 400, description = "Invalid cache type specified")
    )
)]
pub async fn clear_cache(
    State(state): State<AdminState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    axum::extract::Json(request): axum::extract::Json<crate::admin::types::ClearCacheRequest>,
) -> Result<axum::Json<crate::admin::types::SuccessResponse>, (axum::http::StatusCode, String)> {
    use axum::http::StatusCode;

    let cache_manager = state.proxy_engine.get_cache_manager();

    for cache_type in &request.cache_types {
        match cache_type.as_str() {
            "block" => {
                cache_manager.block_cache.clear_cache().await;
                tracing::info!("cleared block cache");
                audit::log_delete("cache", "block", Some(addr));
            }
            "transaction" => {
                cache_manager.transaction_cache.clear_cache().await;
                tracing::info!("cleared transaction cache");
                audit::log_delete("cache", "transaction", Some(addr));
            }
            "logs" => {
                cache_manager.log_cache.clear_cache().await;
                tracing::info!("cleared log cache");
                audit::log_delete("cache", "logs", Some(addr));
            }
            "all" => {
                cache_manager.clear_cache().await;
                tracing::info!("cleared all caches");
                audit::log_delete("cache", "all", Some(addr));
            }
            unknown => {
                return Err((StatusCode::BAD_REQUEST, format!("Unknown cache type: {unknown}")));
            }
        }
    }

    Ok(axum::Json(crate::admin::types::SuccessResponse { success: true }))
}

/// PUT /admin/cache/settings
///
/// Updates cache configuration at runtime.
#[utoipa::path(
    put,
    path = "/admin/cache/settings",
    tag = "Cache",
    request_body = crate::admin::types::UpdateCacheSettingsRequest,
    responses(
        (status = 200, description = "Cache settings updated", body = crate::admin::types::SuccessResponse),
        (status = 501, description = "Runtime configuration updates not yet implemented")
    )
)]
pub async fn update_settings(
    State(_state): State<AdminState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    axum::extract::Json(request): axum::extract::Json<
        crate::admin::types::UpdateCacheSettingsRequest,
    >,
) -> Result<axum::Json<crate::admin::types::SuccessResponse>, (axum::http::StatusCode, String)> {
    use axum::http::StatusCode;

    // Note: The current CacheManager config is stored in Arc<AppConfig> which is immutable.
    // This implementation demonstrates the handler structure, but full runtime config updates
    // would require making the config mutable or using atomic updates.
    //
    // For now, we'll return an error indicating this feature requires additional infrastructure.

    if request.retain_blocks.is_some() || request.cleanup_interval.is_some() {
        // Audit log the failed attempt
        audit::log_failed(
            crate::admin::audit::AuditOperation::Update,
            "cache_settings",
            "global",
            Some(addr),
            Some(serde_json::json!({"error": "not_implemented"})),
        );
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            "Runtime cache configuration updates require additional infrastructure. \
             Current config is immutable. Consider implementing an RwLock wrapper for \
             CacheManagerConfig in the AdminState."
                .to_string(),
        ));
    }

    Ok(axum::Json(crate::admin::types::SuccessResponse { success: true }))
}
