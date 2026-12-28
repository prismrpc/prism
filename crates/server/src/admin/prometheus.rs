//! Prometheus HTTP client for querying time-series metrics.
//!
//! This module provides a client for querying the Prometheus HTTP API to retrieve
//! historical metrics data for the admin dashboard. It includes response caching
//! to avoid overloading Prometheus and graceful error handling to ensure the admin
//! API remains functional even if Prometheus is unavailable.

#![allow(clippy::missing_errors_doc)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]

use chrono::{DateTime, Utc};
use lru::LruCache;
use parking_lot::Mutex;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroUsize,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;

use crate::admin::types::{
    CacheHitDataPoint, ErrorDistribution, HedgingStats, LatencyDataPoint, RequestMethodData,
    TimeSeriesPoint, WinnerDistribution,
};

/// Maximum number of cached Prometheus query results.
const PROMETHEUS_CACHE_SIZE: usize = 100;
/// Time-to-live for cached Prometheus query results in seconds.
const PROMETHEUS_CACHE_TTL_SECS: u64 = 60;
/// Shortest and longest time range for queries.
const MIN_TIME_RANGE_SECS: u64 = 60;
const MAX_TIME_RANGE_SECS: u64 = 365 * 86400;

/// Escapes a string for use as a label value in double quotes in a `PromQL` query.
fn escape_label_value(s: &str) -> String {
    s.replace('\\', r"\\").replace('"', "\\\"").replace('\n', r"\n")
}

/// Returns the condition for a label, for example `instance="prism-1:3030"`.
fn matcher(label: &str, value: &str) -> String {
    format!(r#"{label}="{}""#, escape_label_value(value))
}

/// Errors that can occur when querying Prometheus.
#[derive(Debug, Error)]
pub enum PrometheusError {
    #[error("HTTP request failed: {0}")]
    RequestFailed(reqwest::Error),

    #[error("Invalid response format: {0}")]
    InvalidResponse(String),

    #[error("Prometheus returned error status: {0}")]
    PrometheusError(String),

    #[error("Failed to parse metric value: {0}")]
    ParseError(String),
}

impl From<reqwest::Error> for PrometheusError {
    /// Drops the URL, because it can contain credentials.
    fn from(error: reqwest::Error) -> Self {
        Self::RequestFailed(error.without_url())
    }
}

/// Prometheus query response structure.
#[derive(Debug, Deserialize)]
struct PrometheusResponse {
    status: String,
    data: Option<PrometheusData>,
    error: Option<String>,
}

/// Prometheus response data.
#[derive(Debug, Deserialize)]
struct PrometheusData {
    result: Vec<PrometheusResult>,
}

/// Individual metric result.
#[derive(Debug, Clone, Deserialize)]
struct PrometheusResult {
    metric: HashMap<String, String>,
    values: Option<Vec<(f64, String)>>,
    value: Option<(f64, String)>,
}

/// Cached query result.
#[derive(Debug, Clone)]
struct CachedResult<T> {
    data: T,
    timestamp: DateTime<Utc>,
}

/// LRU cache for query results with automatic eviction.
type QueryCache<T> = Arc<Mutex<LruCache<String, CachedResult<T>>>>;

fn new_cache<T>() -> QueryCache<T> {
    let size = NonZeroUsize::new(PROMETHEUS_CACHE_SIZE).expect("cache size > 0");
    Arc::new(Mutex::new(LruCache::new(size)))
}

/// Prometheus HTTP client for querying metrics.
///
/// This client queries the Prometheus HTTP API to retrieve historical time-series data.
/// It includes built-in caching (1 minute TTL) to avoid hammering Prometheus with repeated
/// queries for the same data.
#[derive(Clone)]
pub struct PrometheusClient {
    /// Base URL of the Prometheus server.
    base_url: String,

    /// HTTP client with configured timeouts.
    client: reqwest::Client,

    /// Results of [`Self::query_range`].
    range_cache: QueryCache<Vec<TimeSeriesPoint>>,

    /// Results of [`Self::query_instant_vector`].
    instant_cache: QueryCache<Vec<PrometheusResult>>,

    /// Cache TTL in seconds.
    cache_ttl: Duration,

    /// Conditions that every query contains, see [`Self::with_labels`].
    matchers: Vec<String>,
}

impl PrometheusClient {
    /// Creates a new Prometheus client.
    ///
    /// # Arguments
    ///
    /// * `base_url` - Base URL of the Prometheus server (e.g., `http://localhost:9090`)
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be created.
    ///
    /// # Panics
    ///
    /// Panics if `NonZeroUsize` cannot be created (will not happen as we use a constant).
    pub fn new(base_url: impl Into<String>) -> Result<Self, PrometheusError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .connect_timeout(Duration::from_secs(2))
            .build()
            .map_err(PrometheusError::RequestFailed)?;

        Ok(Self {
            base_url: base_url.into(),
            client,
            range_cache: new_cache(),
            instant_cache: new_cache(),
            cache_ttl: Duration::from_secs(PROMETHEUS_CACHE_TTL_SECS),
            matchers: Vec::new(),
        })
    }

    /// Only uses time series with these labels. Without them, the numbers of all Prism servers in
    /// this Prometheus are added up.
    #[must_use]
    pub fn with_labels(mut self, labels: &BTreeMap<String, String>) -> Self {
        self.matchers = labels.iter().map(|(label, value)| matcher(label, value)).collect();
        self
    }

    /// Returns the selector for the time series of a metric that belong to this server and meet
    /// this condition.
    fn series(&self, metric: &str, condition: Option<&str>) -> String {
        let conditions: Vec<_> =
            condition.into_iter().chain(self.matchers.iter().map(String::as_str)).collect();
        if conditions.is_empty() {
            metric.to_string()
        } else {
            format!("{metric}{{{}}}", conditions.join(","))
        }
    }

    /// Queries Prometheus for a range of time-series data.
    ///
    /// # Arguments
    ///
    /// * `query` - `PromQL` query string
    /// * `start` - Start time for the query range
    /// * `end` - End time for the query range
    /// * `step` - Step interval (e.g., `1m`, `5m`, `1h`)
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or the response cannot be parsed.
    pub async fn query_range(
        &self,
        query: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        step: &str,
    ) -> Result<Vec<TimeSeriesPoint>, PrometheusError> {
        // Check cache first
        // Requests for the last hour have a new end every second, so the key contains it only
        // rounded down. Otherwise there would never be a hit.
        let range_secs = (end - start).num_seconds();
        let rounded_end = end.timestamp() / self.cache_ttl.as_secs().max(1).cast_signed();
        let cache_key = format!("{query}:{range_secs}:{rounded_end}:{step}");
        if let Some(cached) = self.get_cached(&self.range_cache, &cache_key) {
            return Ok(cached);
        }

        let params = [
            ("query", query),
            ("start", &start.timestamp().to_string()),
            ("end", &end.timestamp().to_string()),
            ("step", step),
        ];
        let results = self.fetch("query_range", &params).await?;

        let mut points = Vec::new();
        for result in results {
            if let Some(values) = result.values {
                for (timestamp, value_str) in values {
                    let value = value_str
                        .parse::<f64>()
                        .map_err(|e| PrometheusError::ParseError(e.to_string()))?;

                    // Rates and percentiles are NaN for times without requests
                    if !value.is_finite() {
                        continue;
                    }

                    points.push(TimeSeriesPoint {
                        timestamp: DateTime::from_timestamp(timestamp as i64, 0)
                            .unwrap_or_else(Utc::now)
                            .to_rfc3339(),
                        value,
                    });
                }
            }
        }

        // Cache the result
        Self::cache_result(&self.range_cache, cache_key, points.clone());

        Ok(points)
    }

    /// Sends a query to this endpoint of the Prometheus API.
    async fn fetch(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
    ) -> Result<Vec<PrometheusResult>, PrometheusError> {
        let url = format!("{}/api/v1/{endpoint}", self.base_url);
        let response = self.client.get(&url).query(params).send().await?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(PrometheusError::PrometheusError(format!("HTTP {status}: {text}")));
        }

        let prom_response: PrometheusResponse = response.json().await?;

        // Check for Prometheus-level errors
        if prom_response.status != "success" {
            return Err(PrometheusError::PrometheusError(
                prom_response.error.unwrap_or_else(|| "Unknown error".to_string()),
            ));
        }

        prom_response
            .data
            .map(|data| data.result)
            .ok_or_else(|| PrometheusError::InvalidResponse("Missing data field".to_string()))
    }

    /// Queries Prometheus for the current values of a query, one for each time series.
    async fn query_instant_vector(
        &self,
        query: &str,
    ) -> Result<Vec<PrometheusResult>, PrometheusError> {
        if let Some(cached) = self.get_cached(&self.instant_cache, query) {
            return Ok(cached);
        }
        let results = self.fetch("query", &[("query", query)]).await?;
        Self::cache_result(&self.instant_cache, query.to_string(), results.clone());
        Ok(results)
    }

    /// Queries Prometheus for a single instant value.
    ///
    /// # Arguments
    ///
    /// * `query` - `PromQL` query string
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or the response cannot be parsed.
    pub async fn query_instant(&self, query: &str) -> Result<f64, PrometheusError> {
        let results = self.query_instant_vector(query).await?;
        match results.first().and_then(|result| result.value.as_ref()) {
            Some((_, value)) => {
                value.parse().map_err(|e| PrometheusError::ParseError(format!("{e}")))
            }
            None => Ok(0.0),
        }
    }

    /// Returns the count and the percentage for each value of a label, with the highest first.
    ///
    /// The result is empty if Prometheus answers with an error.
    async fn query_distribution(
        &self,
        query: &str,
        label: &str,
        missing_label: &str,
    ) -> Result<Vec<(String, u64, f64)>, PrometheusError> {
        let results = match self.query_instant_vector(query).await {
            Err(PrometheusError::PrometheusError(_) | PrometheusError::InvalidResponse(_)) => {
                return Ok(Vec::new());
            }
            results => results?,
        };

        let mut counts: HashMap<String, u64> = HashMap::new();
        for result in results {
            let value = result.value.and_then(|(_, value)| value.parse::<f64>().ok());
            if let Some(count) = value {
                let name =
                    result.metric.get(label).map_or_else(|| missing_label.into(), Clone::clone);
                *counts.entry(name).or_insert(0) += count as u64;
            }
        }

        let total: u64 = counts.values().sum();
        let mut distribution: Vec<_> = counts
            .into_iter()
            .map(|(name, count)| {
                let percentage = if total > 0 {
                    (count as f64 / total as f64) * 100.0
                } else {
                    0.0
                };
                (name, count, percentage)
            })
            .collect();
        distribution.sort_by_key(|(_, count, _)| std::cmp::Reverse(*count));
        Ok(distribution)
    }

    /// Returns how often each method was counted in these time series.
    async fn query_by_method(
        &self,
        series: &str,
        time_range: Duration,
    ) -> Result<Vec<RequestMethodData>, PrometheusError> {
        let query = format!("sum by (method) (increase({series}[{}s]))", time_range.as_secs());
        let distribution = self.query_distribution(&query, "method", "unknown").await?;
        Ok(distribution
            .into_iter()
            .map(|(method, count, percentage)| RequestMethodData { method, count, percentage })
            .collect())
    }

    /// Gets the request rate time series for the specified time range.
    ///
    /// # Arguments
    ///
    /// * `time_range` - Duration to look back (e.g., 1 hour, 24 hours)
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_request_rate(
        &self,
        time_range: Duration,
    ) -> Result<Vec<TimeSeriesPoint>, PrometheusError> {
        let end = Utc::now();
        let start = end - chrono::Duration::from_std(time_range).unwrap_or_default();

        // Query the rate of RPC requests per second
        // Note: metric name is "rpc_requests_total" (exported by MetricsCollector)
        let step = Self::calculate_step(time_range);
        let window = Self::window_of(&step);
        let query = format!("sum(rate({}[{window}]))", self.series("rpc_requests_total", None));

        self.query_range(&query, start, end, &step).await
    }

    /// Gets latency percentiles over the specified time range.
    ///
    /// # Arguments
    ///
    /// * `time_range` - Duration to look back
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_latency_percentiles(
        &self,
        time_range: Duration,
    ) -> Result<Vec<LatencyDataPoint>, PrometheusError> {
        let end = Utc::now();
        let start = end - chrono::Duration::from_std(time_range).unwrap_or_default();
        let step = Self::calculate_step(time_range);

        // Query histogram quantiles for p50, p95, p99
        // Note: metric name is "rpc_request_duration_seconds" (exported by MetricsCollector)
        let buckets = self.series("rpc_request_duration_seconds_bucket", None);
        self.query_latency_percentiles(&buckets, start, end, &step).await
    }

    /// Queries the 50th, 95th and 99th percentile of the latency.
    ///
    /// `buckets` are the time series. They are added up first, because percentiles cannot be
    /// combined afterwards.
    async fn query_latency_percentiles(
        &self,
        buckets: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        step: &str,
    ) -> Result<Vec<LatencyDataPoint>, PrometheusError> {
        let window = Self::window_of(step);
        let mut merged: HashMap<String, LatencyDataPoint> = HashMap::new();

        for quantile in ["0.50", "0.95", "0.99"] {
            let query =
                format!("histogram_quantile({quantile}, sum by (le) (rate({buckets}[{window}])))");
            for point in self.query_range(&query, start, end, step).await? {
                let entry = merged.entry(point.timestamp.clone()).or_insert_with(|| {
                    LatencyDataPoint { timestamp: point.timestamp, p50: 0.0, p95: 0.0, p99: 0.0 }
                });

                // Convert seconds to milliseconds
                let value_ms = point.value * 1000.0;
                match quantile {
                    "0.50" => entry.p50 = value_ms,
                    "0.95" => entry.p95 = value_ms,
                    _ => entry.p99 = value_ms,
                }
            }
        }

        let mut result: Vec<_> = merged.into_values().collect();
        result.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));

        Ok(result)
    }

    /// Gets latency percentiles for a specific upstream over the specified time range.
    ///
    /// # Arguments
    ///
    /// * `upstream` - Upstream name to filter by
    /// * `time_range` - Duration to look back
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_upstream_latency_percentiles(
        &self,
        upstream: &str,
        time_range: Duration,
    ) -> Result<Vec<LatencyDataPoint>, PrometheusError> {
        let end = Utc::now();
        let start = end - chrono::Duration::from_std(time_range).unwrap_or_default();
        let step = Self::calculate_step(time_range);

        // Query histogram quantiles for p50, p95, p99 filtered by upstream label
        let condition = matcher("upstream", upstream);
        let buckets = self.series("rpc_upstream_call_duration_seconds_bucket", Some(&condition));
        self.query_latency_percentiles(&buckets, start, end, &step).await
    }

    /// Gets cache hit rate over the specified time range.
    ///
    /// # Arguments
    ///
    /// * `time_range` - Duration to look back
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_cache_hit_rate(
        &self,
        time_range: Duration,
    ) -> Result<Vec<CacheHitDataPoint>, PrometheusError> {
        let end = Utc::now();
        let start = end - chrono::Duration::from_std(time_range).unwrap_or_default();
        let step = Self::calculate_step(time_range);

        // Query cache hit/miss rates
        // Note: metric names are "rpc_cache_hits_total" and "rpc_cache_misses_total" (exported by
        // MetricsCollector) We calculate: hits / (hits + misses) * 100
        let window = Self::window_of(&step);
        let rate = |metric: &str| {
            format!("(sum(rate({}[{window}])) or vector(0))", self.series(metric, None))
        };
        let hits = rate("rpc_cache_hits_total");
        let partial = rate("rpc_partial_cache_fulfillments_total");
        let misses = rate("rpc_cache_misses_total");
        // Partial hits are counted as hits, too
        let full = format!("({hits} - {partial})");
        let queries = [("hit", &full), ("partial", &partial), ("miss", &misses)]
            .map(|(label, part)| (label, format!("{part} / ({hits} + {misses}) * 100")));

        let mut results = Vec::new();
        for (label, query) in queries {
            let points = self.query_range(&query, start, end, &step).await.unwrap_or_default();
            results.push((label, points));
        }

        // Merge results
        let mut merged: HashMap<String, CacheHitDataPoint> = HashMap::new();

        for (label, points) in results {
            for point in points {
                let entry =
                    merged.entry(point.timestamp.clone()).or_insert_with(|| CacheHitDataPoint {
                        timestamp: point.timestamp.clone(),
                        hit: 0.0,
                        partial: 0.0,
                        miss: 0.0,
                    });

                match label {
                    "hit" => entry.hit = point.value,
                    "partial" => entry.partial = point.value,
                    "miss" => entry.miss = point.value,
                    _ => {}
                }
            }
        }

        let mut result: Vec<_> = merged.into_values().collect();
        result.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));

        Ok(result)
    }

    /// Gets error distribution over the specified time range.
    ///
    /// # Arguments
    ///
    /// * `time_range` - Duration to look back
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_error_distribution(
        &self,
        time_range: Duration,
    ) -> Result<Vec<ErrorDistribution>, PrometheusError> {
        // Query error counts by type
        // Note: metric name is "rpc_upstream_errors_by_type_total" (exported by MetricsCollector)
        let query = format!(
            "sum by (error_type) (increase({}[{}s]))",
            self.series("rpc_upstream_errors_by_type_total", None),
            time_range.as_secs()
        );
        let distribution = self.query_distribution(&query, "error_type", "Unknown").await?;
        Ok(distribution
            .into_iter()
            .map(|(error_type, count, percentage)| ErrorDistribution {
                error_type,
                count,
                percentage,
            })
            .collect())
    }

    /// Gets request distribution by method over the specified time range.
    ///
    /// # Arguments
    ///
    /// * `time_range` - Duration to look back
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_request_by_method(
        &self,
        time_range: Duration,
    ) -> Result<Vec<RequestMethodData>, PrometheusError> {
        self.query_by_method(&self.series("rpc_requests_total", None), time_range).await
    }

    /// Gets the calls to a specific upstream by method over the specified time range. Only those
    /// for requests of clients count, also if they failed.
    ///
    /// # Arguments
    ///
    /// * `upstream` - Upstream name to filter by
    /// * `time_range` - Duration to look back
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_upstream_request_by_method(
        &self,
        upstream: &str,
        time_range: Duration,
    ) -> Result<Vec<RequestMethodData>, PrometheusError> {
        // `rpc_requests_total` only has the upstream if its answer was used
        let condition =
            format!("{},{}", matcher("upstream", upstream), matcher("reason", "client"));
        let series = self.series("rpc_upstream_calls_total", Some(&condition));
        self.query_by_method(&series, time_range).await
    }

    /// Gets hedging statistics over the specified time range.
    ///
    /// # Arguments
    ///
    /// * `time_range` - Duration to look back
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_hedging_stats(
        &self,
        time_range: Duration,
    ) -> Result<HedgingStats, PrometheusError> {
        let time_secs = time_range.as_secs();

        let total = |metric: &str, condition: Option<&str>| {
            format!("sum(increase({}[{time_secs}s]))", self.series(metric, condition))
        };
        let wins = |kind: &str| total("rpc_hedge_wins_total", Some(&matcher("type", kind)));

        let hedged_query = total("rpc_hedged_requests_total", None);
        let primary_wins_query = wins("primary");
        let hedged_wins_query = wins("hedged");
        // Triggers that did not result in a hedge
        let skipped_query = total("rpc_hedge_skipped_total", None);

        // Execute queries
        let hedged_requests = self.query_instant(&hedged_query).await?;
        let primary_wins = self.query_instant(&primary_wins_query).await?;
        let hedged_wins = self.query_instant(&hedged_wins_query).await?;
        let hedge_skipped = self.query_instant(&skipped_query).await?;

        // Calculate percentages
        let total_wins = primary_wins + hedged_wins;
        let (primary_pct, hedged_pct) = if total_wins > 0.0 {
            ((primary_wins / total_wins) * 100.0, (hedged_wins / total_wins) * 100.0)
        } else {
            (100.0, 0.0) // Default: all primary wins if no data
        };

        // Hedge triggers = hedged requests + skipped (requests that triggered hedge evaluation)
        let hedge_triggers = hedged_requests + hedge_skipped;

        // P99 improvement is hard to calculate without historical comparison
        // For now, estimate based on hedged win percentage (higher hedged wins = better
        // improvement)
        let p99_improvement = hedged_pct * 0.5; // Rough approximation

        Ok(HedgingStats {
            hedged_requests,
            hedge_triggers,
            primary_wins,
            p99_improvement,
            winner_distribution: WinnerDistribution { primary: primary_pct, hedged: hedged_pct },
        })
    }

    /// Calculates an appropriate step interval based on the time range.
    fn calculate_step(time_range: Duration) -> String {
        if time_range.as_secs() <= 3600 {
            // 1 hour or less: 1 minute steps
            "1m".to_string()
        } else if time_range.as_secs() <= 86400 {
            // 24 hours or less: 5 minute steps
            "5m".to_string()
        } else if time_range.as_secs() <= 604_800 {
            // 7 days or less: 1 hour steps
            "1h".to_string()
        } else {
            // More than 7 days: 6 hour steps
            "6h".to_string()
        }
    }

    /// Returns how much time before it each point of a chart is about.
    ///
    /// This is at least the step between two points. Otherwise most of the time would be in no
    /// point at all, so a chart would not show what happened then.
    fn window_of(step: &str) -> &str {
        match step {
            "1m" => "5m",
            step => step,
        }
    }

    /// Gets a cached result if it exists and is still fresh.
    fn get_cached<T: Clone>(&self, cache: &QueryCache<T>, key: &str) -> Option<T> {
        let mut cache = cache.lock();
        cache.get(key).and_then(|cached| {
            if Utc::now() - cached.timestamp < chrono::Duration::from_std(self.cache_ttl).ok()? {
                Some(cached.data.clone())
            } else {
                None
            }
        })
    }

    /// Caches a query result.
    ///
    /// The LRU cache automatically evicts the least recently used entry when capacity is exceeded.
    fn cache_result<T>(cache: &QueryCache<T>, key: String, data: T) {
        cache.lock().put(key, CachedResult { data, timestamp: Utc::now() });
    }
}

/// Parses a time range string (e.g., "1h", "24h", "7d") into a Duration.
///
/// # Arguments
///
/// * `time_range` - Time range string
///
/// # Returns
///
/// A `Duration` representing the time range, or 24 hours if parsing fails. It is at least a minute
/// and at most a year.
#[must_use]
pub fn parse_time_range(time_range: &str) -> Duration {
    let time_range = time_range.trim();

    if time_range.is_empty() {
        return Duration::from_hours(24); // Default to 24h
    }

    let (num_str, unit) = if let Some(pos) = time_range.find(|c: char| !c.is_ascii_digit()) {
        time_range.split_at(pos)
    } else {
        return Duration::from_hours(24);
    };

    // Only fails if the number is too large, or missing, which the unit check handles
    let num: u64 = num_str.parse().unwrap_or(u64::MAX);

    let unit_secs = match unit {
        _ if num_str.is_empty() => return Duration::from_hours(24),
        "m" | "min" => 60,
        "h" | "hr" | "hour" => 3600,
        "d" | "day" => 86400,
        "w" | "week" => 604_800,
        _ => return Duration::from_hours(24), // Default to 24h
    };

    Duration::from_secs(
        num.saturating_mul(unit_secs).clamp(MIN_TIME_RANGE_SECS, MAX_TIME_RANGE_SECS),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_time_range() {
        assert_eq!(parse_time_range("1h").as_secs(), 3600);
        assert_eq!(parse_time_range("24h").as_secs(), 86400);
        assert_eq!(parse_time_range("7d").as_secs(), 604_800);
        assert_eq!(parse_time_range("30m").as_secs(), 1800);
        assert_eq!(parse_time_range("1w").as_secs(), 604_800);
        assert_eq!(parse_time_range("").as_secs(), 86400); // Default
        assert_eq!(parse_time_range("invalid").as_secs(), 86400); // Default
        assert_eq!(parse_time_range("h").as_secs(), 86400); // Default
        assert_eq!(parse_time_range("0h").as_secs(), MIN_TIME_RANGE_SECS);
        for too_long in ["400d", "99999999999999d", "99999999999999999999999w"] {
            assert_eq!(parse_time_range(too_long).as_secs(), MAX_TIME_RANGE_SECS);
        }
    }

    /// Starts a server that records the queries and answers with one `NaN` and one real value.
    async fn start_prometheus() -> (PrometheusClient, Arc<Mutex<Vec<String>>>) {
        let queries = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&queries);
        let app = axum::Router::new().route(
            "/api/v1/query_range",
            axum::routing::get(
                move |axum::extract::Query(params): axum::extract::Query<
                    HashMap<String, String>,
                >| async move {
                    recorded.lock().push(params["query"].clone());
                    axum::Json(serde_json::json!({
                        "status": "success",
                        "data": {"result": [
                            {"metric": {}, "values": [[1_700_000_000, "NaN"], [1_700_000_060, "0.25"]]}
                        ]}
                    }))
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (PrometheusClient::new(url).unwrap(), queries)
    }

    #[tokio::test]
    async fn test_time_series_are_added_up() {
        let (client, queries) = start_prometheus().await;
        let hour = Duration::from_secs(3600);

        let latency = client.get_upstream_latency_percentiles("node", hour).await.unwrap();
        assert_eq!(latency.len(), 1, "times without requests are left out");
        assert!((latency[0].p99 - 250.0).abs() < f64::EPSILON);
        client.get_request_rate(hour).await.unwrap();
        client.get_cache_hit_rate(hour).await.unwrap();

        let queries = queries.lock();
        assert_eq!(
            queries[2],
            r#"histogram_quantile(0.99, sum by (le) (rate(rpc_upstream_call_duration_seconds_bucket{upstream="node"}[5m])))"#
        );
        assert_eq!(queries[3], "sum(rate(rpc_requests_total[5m]))");
        let partial = "(sum(rate(rpc_partial_cache_fulfillments_total[5m])) or vector(0))";
        assert!(queries[4].starts_with(&format!(
            "((sum(rate(rpc_cache_hits_total[5m])) or vector(0)) - {partial}) / "
        )));
        assert!(queries[5].starts_with(&format!("{partial} / ")));
    }

    #[tokio::test]
    async fn test_long_charts_leave_out_no_time() {
        for (hours, window) in [(1, "[5m]"), (24, "[5m]"), (7 * 24, "[1h]"), (30 * 24, "[6h]")] {
            let (client, queries) = start_prometheus().await;
            let range = Duration::from_secs(hours * 3600);
            client.get_request_rate(range).await.unwrap();
            client.get_latency_percentiles(range).await.unwrap();
            client.get_upstream_latency_percentiles("node", range).await.unwrap();
            client.get_cache_hit_rate(range).await.unwrap();
            let queries = queries.lock();
            assert_eq!(queries.len(), 10);
            for query in queries.iter() {
                assert_eq!(query.matches('[').count(), query.matches(window).count(), "{query}");
            }
        }
    }

    #[tokio::test]
    async fn test_queries_contain_the_labels_of_this_server() {
        let queries = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&queries);
        let answer = move |axum::extract::Query(params): axum::extract::Query<
            HashMap<String, String>,
        >| async move {
            recorded.lock().push(params["query"].clone());
            axum::Json(serde_json::json!({"status": "success", "data": {"result": []}}))
        };
        let app = axum::Router::new()
            .route("/api/v1/query", axum::routing::get(answer.clone()))
            .route("/api/v1/query_range", axum::routing::get(answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let labels = [("job", "prism"), ("instance", "a\"b:3030")];
        let labels = labels.map(|(label, value)| (label.to_string(), value.to_string())).into();
        let client = PrometheusClient::new(url).unwrap().with_labels(&labels);
        let hour = Duration::from_secs(3600);
        client.get_request_rate(hour).await.unwrap();
        client.get_latency_percentiles(hour).await.unwrap();
        client.get_upstream_latency_percentiles("node", hour).await.unwrap();
        client.get_cache_hit_rate(hour).await.unwrap();
        client.get_error_distribution(hour).await.unwrap();
        client.get_request_by_method(hour).await.unwrap();
        client.get_upstream_request_by_method("node", hour).await.unwrap();
        client.get_hedging_stats(hour).await.unwrap();

        let queries = queries.lock();
        let own = r#"instance="a\"b:3030",job="prism"}["#;
        assert_eq!(queries[0], format!("sum(rate(rpc_requests_total{{{own}5m]))"));
        assert!(queries.contains(&format!(
            r#"sum by (method) (increase(rpc_upstream_calls_total{{upstream="node",reason="client",{own}3600s]))"#
        )));
        assert_eq!(queries.len(), 17);
        for query in queries.iter() {
            assert_eq!(query.matches('[').count(), query.matches(own).count(), "{query}");
        }
    }

    #[tokio::test]
    async fn test_instant_queries_are_cached() {
        let queries = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&queries);
        let app = axum::Router::new().route(
            "/api/v1/query",
            axum::routing::get(
                move |axum::extract::Query(params): axum::extract::Query<
                    HashMap<String, String>,
                >| async move {
                    let query = params["query"].clone();
                    recorded.lock().push(query.clone());
                    if query.contains("errors_by_type") {
                        return axum::Json(serde_json::json!({"status": "error"}));
                    }
                    axum::Json(serde_json::json!({"status": "success", "data": {"result": [
                        {"metric": {"method": "eth_chainId"}, "value": [1_700_000_000, "1.2"]},
                        {"metric": {"method": "eth_getLogs"}, "value": [1_700_000_000, "3"]},
                        {"metric": {}, "value": [1_700_000_000, "NaN"]}
                    ]}}))
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = PrometheusClient::new(url).unwrap();
        let hour = Duration::from_secs(3600);

        for _ in 0..3 {
            let methods = client.get_request_by_method(hour).await.unwrap();
            let methods: Vec<_> =
                methods.iter().map(|m| (m.method.as_str(), m.count, m.percentage)).collect();
            assert_eq!(
                methods,
                [("eth_getLogs", 3, 75.0), ("eth_chainId", 1, 25.0), ("unknown", 0, 0.0)]
            );
            client.get_upstream_request_by_method("no\"de", hour).await.unwrap();
            client.get_hedging_stats(hour).await.unwrap();
        }
        assert_eq!(
            queries.lock()[..2],
            [
                "sum by (method) (increase(rpc_requests_total[3600s]))",
                r#"sum by (method) (increase(rpc_upstream_calls_total{upstream="no\"de",reason="client"}[3600s]))"#
            ]
        );
        assert_eq!(queries.lock().len(), 6, "each query is sent once");

        // Another time range is another query, and errors are not cached
        client.get_request_by_method(hour * 2).await.unwrap();
        for _ in 0..2 {
            assert!(client.get_error_distribution(hour).await.unwrap().is_empty());
        }
        assert_eq!(queries.lock().len(), 9);
    }

    #[tokio::test]
    async fn test_hedging_stats_need_prometheus() {
        let client = PrometheusClient::new("http://127.0.0.1:1".to_string()).unwrap();
        assert!(client.get_hedging_stats(Duration::from_secs(3600)).await.is_err());
    }

    #[tokio::test]
    async fn test_results_are_cached_although_time_moves_on() {
        let (client, queries) = start_prometheus().await;
        let end = DateTime::from_timestamp(1_700_000_040, 0).unwrap();
        for seconds in [0, 5, 30] {
            let end = end + chrono::Duration::seconds(seconds);
            let start = end - chrono::Duration::hours(1);
            client.query_range("up", start, end, "1m").await.unwrap();
        }
        assert_eq!(queries.lock().len(), 1);

        let end = end + chrono::Duration::seconds(5);
        client
            .query_range("up", end - chrono::Duration::hours(2), end, "1m")
            .await
            .unwrap();
        assert_eq!(queries.lock().len(), 2, "another range is another query");
    }

    #[test]
    fn test_calculate_step() {
        assert_eq!(PrometheusClient::calculate_step(Duration::from_mins(30)), "1m");
        assert_eq!(PrometheusClient::calculate_step(Duration::from_secs(7200)), "5m");
        assert_eq!(PrometheusClient::calculate_step(Duration::from_hours(24)), "5m");
        assert_eq!(PrometheusClient::calculate_step(Duration::from_hours(72)), "1h");
        assert_eq!(PrometheusClient::calculate_step(Duration::from_hours(168)), "1h");
        assert_eq!(PrometheusClient::calculate_step(Duration::from_hours(336)), "6h");
    }

    #[test]
    fn test_escape_label_value() {
        assert_eq!(escape_label_value("My Node: 1.0"), "My Node: 1.0");
        assert_eq!(escape_label_value("a\\b\nc"), r"a\\b\nc");
        // Cannot end the string and add to the query
        assert_eq!(escape_label_value(r#"a"} or x{b="c"#), r#"a\"} or x{b=\"c"#);
    }
}
