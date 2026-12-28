//! Request hedging for tail latency optimization.
//!
//! Automatically sends duplicate requests to different upstreams when the primary request
//! exceeds expected latency thresholds based on historical percentiles (P90/P95/P99).
//! Returns the first successful response. Slower requests finish in the background, so that the
//! failures and the latency of a slow upstream are still recorded.

use crate::{
    metrics::{record_hedge_delay, record_hedge_skip, record_hedge_winner, record_hedged_request},
    types::{JsonRpcRequest, JsonRpcResponse},
    upstream::{
        answers::CheckedResponse, endpoint::UpstreamEndpoint, errors::UpstreamError,
        latency_tracker::LatencyTracker, scoring::ScoringEngine,
    },
};
use arc_swap::ArcSwap;
use dashmap::DashMap;
use futures_util::{future::BoxFuture, stream::FuturesUnordered, FutureExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::{debug, info, warn};

/// How many upstreams are tried for one request, if `max_parallel` does not allow more.
const MAX_ATTEMPTS: usize = 3;

/// After this time no further upstream is tried. Attempts that are running can still finish.
const FAILOVER_WINDOW: Duration = Duration::from_secs(45);

type Trackers = Arc<DashMap<String, LatencyTracker>>;
type Attempt = BoxFuture<'static, Result<CheckedResponse, UpstreamError>>;

/// Requests that were not needed for the result.
#[derive(Default)]
pub(super) struct RunningRequests(FuturesUnordered<Attempt>);

impl RunningRequests {
    /// Returns the next result, or `None` if there are no other requests.
    pub(super) async fn next(&mut self) -> Option<Result<CheckedResponse, UpstreamError>> {
        self.0.next().await
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Lets them finish, so that the failures and the latency of a slow upstream are still
    /// recorded. Without this, they are cancelled.
    pub(super) fn finish_in_background(self) {
        if !self.is_empty() {
            tokio::spawn(self.0.for_each(|_| std::future::ready(())));
        }
    }
}

/// The result of a hedged request.
pub(super) struct Hedged {
    pub(super) result: Result<JsonRpcResponse, UpstreamError>,
    pub(super) running: RunningRequests,
    /// How many of the upstreams got the request
    pub(super) asked: usize,
}

/// Waits for the delay, or forever if there is none.
async fn sleep_or_never(delay: Option<Duration>) {
    match delay {
        Some(delay) => tokio::time::sleep(delay).await,
        None => std::future::pending().await,
    }
}

/// Configuration for hedged request execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HedgeConfig {
    /// Whether hedging is enabled (default: true)
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Latency percentile to use as hedge trigger (0.0-1.0, default: 0.95)
    #[serde(default = "default_latency_quantile")]
    pub latency_quantile: f64,

    /// Minimum delay before issuing hedged request in milliseconds (default: 50)
    #[serde(default = "default_min_delay_ms")]
    pub min_delay_ms: u64,

    /// Maximum delay before issuing hedged request in milliseconds (default: 2000). Also the delay
    /// while nothing is known about the latency of an upstream
    #[serde(default = "default_max_delay_ms")]
    pub max_delay_ms: u64,

    /// Maximum parallel requests including primary (default: 2)
    #[serde(default = "default_max_parallel")]
    pub max_parallel: usize,
}

fn default_enabled() -> bool {
    true
}

fn default_latency_quantile() -> f64 {
    0.95
}

fn default_min_delay_ms() -> u64 {
    50
}

fn default_max_delay_ms() -> u64 {
    2000
}

fn default_max_parallel() -> usize {
    2
}

impl Default for HedgeConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            latency_quantile: default_latency_quantile(),
            min_delay_ms: default_min_delay_ms(),
            max_delay_ms: default_max_delay_ms(),
            max_parallel: default_max_parallel(),
        }
    }
}

impl HedgeConfig {
    /// Checks the values. Without hedging they do not matter.
    ///
    /// # Errors
    /// Returns a message that names the invalid setting.
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if !(0.0..=1.0).contains(&self.latency_quantile) {
            return Err("hedging.latency_quantile must be between 0 and 1".to_string());
        }
        if self.min_delay_ms > self.max_delay_ms {
            return Err("hedging.min_delay_ms must not exceed hedging.max_delay_ms".to_string());
        }
        if self.max_parallel == 0 {
            return Err("hedging.max_parallel must be greater than 0".to_string());
        }
        Ok(())
    }
}

/// Executes hedged requests with latency-based triggering.
///
/// Sends primary request, waits for hedge delay based on latency percentiles,
/// then sends hedged requests if needed. Returns first successful response.
/// A request that fails because of the upstream is sent to the next one without waiting.
///
/// # Lock-Free Config Access
///
/// Configuration is stored in an `ArcSwap` for lock-free reads on the hot path.
/// Config updates are rare (admin operations) while reads happen on every request.
pub struct HedgeExecutor {
    config: ArcSwap<HedgeConfig>,
    latency_trackers: Trackers,
}

impl HedgeExecutor {
    /// Creates a new hedge executor with the given configuration.
    #[must_use]
    pub fn new(config: HedgeConfig) -> Self {
        Self { config: ArcSwap::from_pointee(config), latency_trackers: Arc::default() }
    }

    /// Updates the configuration at runtime.
    ///
    /// This is a lock-free operation using `ArcSwap::store`.
    pub fn update_config(&self, config: HedgeConfig) {
        self.config.store(Arc::new(config));
        info!("hedge executor configuration updated");
    }

    /// Returns a copy of the current configuration.
    ///
    /// Lock-free read via `ArcSwap::load`.
    #[must_use]
    pub fn get_config(&self) -> HedgeConfig {
        (**self.config.load()).clone()
    }

    /// Records a latency measurement for an upstream.
    pub fn record_latency(&self, upstream_name: &str, latency_ms: u64) {
        Self::record(&self.latency_trackers, upstream_name, latency_ms);
    }

    fn record(trackers: &Trackers, upstream_name: &str, latency_ms: u64) {
        if let Some(tracker) = trackers.get(upstream_name) {
            tracker.record(latency_ms);
        } else {
            trackers
                .entry(upstream_name.to_string())
                .or_insert_with(|| LatencyTracker::new(1000))
                .record(latency_ms);
        }
        debug!(upstream = %upstream_name, latency_ms = latency_ms, "recorded upstream latency");
    }

    /// Calculates the hedge delay for a specific upstream based on latency percentiles.
    ///
    /// Lock-free read of config via `ArcSwap::load`.
    #[must_use]
    pub fn calculate_hedge_delay(&self, upstream_name: &str) -> Option<Duration> {
        let config = self.config.load();

        let tracker = self.latency_trackers.get(upstream_name)?;
        let percentile_ms = tracker.percentile(config.latency_quantile)?;
        let delay_ms = percentile_ms.max(config.min_delay_ms).min(config.max_delay_ms);
        Some(Duration::from_millis(delay_ms))
    }

    /// Executes a request with hedging across multiple upstreams.
    ///
    /// The upstreams are used in the given order. The answer names the one that sent it.
    ///
    /// # Errors
    /// Returns the last error if all requests fail, preferably one of an upstream that does not
    /// serve the request. Invalid requests and reverts are returned immediately, because they are
    /// the same everywhere, and so is the first answer that does not match its hash. Returns
    /// [`UpstreamError::NoHealthyUpstreams`] if there are no upstreams.
    pub async fn execute_hedged(
        &self,
        request: Arc<JsonRpcRequest>,
        upstreams: Vec<Arc<UpstreamEndpoint>>,
    ) -> Result<JsonRpcResponse, UpstreamError> {
        let Hedged { result, running, .. } = self.hedge(&request, &upstreams, None).await;
        running.finish_in_background();
        result
    }

    /// Like [`Self::execute_hedged`], but also returns the requests that are still running.
    ///
    /// The outcome of each request is recorded in `scoring` for the upstream that got it.
    pub(super) async fn hedge(
        &self,
        request: &Arc<JsonRpcRequest>,
        upstreams: &[Arc<UpstreamEndpoint>],
        scoring: Option<&Arc<ScoringEngine>>,
    ) -> Hedged {
        let Some(primary) = upstreams.first() else {
            let result = Err(UpstreamError::NoHealthyUpstreams);
            return Hedged { result, running: RunningRequests::default(), asked: 0 };
        };

        let config = self.config.load();
        if !config.enabled || upstreams.len() == 1 {
            if config.enabled {
                record_hedge_skip("single_upstream");
            }
            let result = self.start(primary, request, scoring).await.map(|answer| answer.response);
            return Hedged { result, running: RunningRequests::default(), asked: 1 };
        }

        let max_parallel = config.max_parallel.max(1);
        let delay = (max_parallel > 1).then(|| {
            // An upstream can hang before anything is known about its latency
            self.calculate_hedge_delay(&primary.config().name)
                .unwrap_or(Duration::from_millis(config.max_delay_ms))
        });
        match delay {
            Some(delay) => record_hedge_delay(&primary.config().name, delay),
            None => record_hedge_skip("max_parallel"),
        }
        debug!(
            primary = %primary.config().name,
            hedge_delay_ms = ?delay.map(|delay| delay.as_millis()),
            max_parallel = max_parallel,
            "executing hedged request"
        );
        self.execute_with_hedging(request, upstreams, max_parallel, delay, scoring)
            .await
    }

    /// Prepares a request to this upstream. The result is recorded even if nobody waits for it.
    fn start(
        &self,
        upstream: &Arc<UpstreamEndpoint>,
        request: &Arc<JsonRpcRequest>,
        scoring: Option<&Arc<ScoringEngine>>,
    ) -> Attempt {
        let upstream = Arc::clone(upstream);
        let request = Arc::clone(request);
        let trackers = Arc::clone(&self.latency_trackers);
        let scoring = scoring.map(Arc::clone);

        async move {
            let name = &upstream.config().name;
            let start = Instant::now();
            let mut result = upstream.send_checked(&request).await;
            if let Some(scoring) = scoring {
                scoring.record_outcome(name, start.elapsed(), result.as_ref().err());
            }
            match &mut result {
                Ok(answer) => {
                    let latency_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                    Self::record(&trackers, name, latency_ms);
                    answer.response.serving_upstream = Some(Arc::clone(name));
                }
                Err(e) => {
                    // These say nothing about the upstream yet
                    if !matches!(e, UpstreamError::HashMismatch(_)) {
                        warn!(upstream = %name, error = %e, "request failed");
                    }
                    if e.is_timeout() {
                        let upstream = Arc::clone(&upstream);
                        tokio::spawn(async move { upstream.health_check().await });
                    }
                }
            }
            result
        }
        .boxed()
    }

    async fn execute_with_hedging(
        &self,
        request: &Arc<JsonRpcRequest>,
        upstreams: &[Arc<UpstreamEndpoint>],
        max_parallel: usize,
        hedge_delay: Option<Duration>,
        scoring: Option<&Arc<ScoringEngine>>,
    ) -> Hedged {
        let start = Instant::now();
        let limit = upstreams.len().min(MAX_ATTEMPTS.max(max_parallel));
        let mut next = upstreams[..limit].iter();
        let mut running = RunningRequests::default();
        running
            .0
            .extend(next.next().map(|upstream| self.start(upstream, request, scoring)));
        let mut hedge_delay = std::pin::pin!(sleep_or_never(hedge_delay));
        let mut waiting_for_hedge = true;
        let mut is_hedged = false;
        let primary = upstreams.first().map(|upstream| &upstream.config().name);
        let mut last_error = UpstreamError::NoHealthyUpstreams;

        loop {
            tokio::select! {
                biased;
                result = running.next() => match result {
                    // The router compares it with the answers of other upstreams
                    Some(Err(e))
                        if e.should_try_next_upstream(&request.method) &&
                            !matches!(e, UpstreamError::HashMismatch(_)) =>
                    {
                        last_error = last_error.or_more_useful(e);
                        if start.elapsed() < FAILOVER_WINDOW {
                            running.0.extend(next.next().map(|next| self.start(next, request, scoring)));
                        }
                    }
                    // Says nothing about the requests that are still running
                    Some(Err(e @ UpstreamError::ConcurrencyLimit(_))) if !running.is_empty() => {
                        last_error = last_error.or_more_useful(e);
                    }
                    Some(result) => {
                        let result = result.map(|answer| answer.response);
                        if let (true, Ok(response), Some(primary)) = (is_hedged, &result, primary) {
                            let winner = response.serving_upstream.as_ref().unwrap_or(primary);
                            record_hedge_winner(winner, winner == primary);
                        }
                        return Hedged { result, running, asked: limit - next.len() };
                    }
                    None => {
                        let result = Err(last_error);
                        return Hedged { result, running, asked: limit - next.len() };
                    }
                },
                () = hedge_delay.as_mut(), if waiting_for_hedge => {
                    waiting_for_hedge = false;
                    let hedges = max_parallel.saturating_sub(running.0.len());
                    debug!(hedges = hedges, "hedge delay elapsed, issuing hedged requests");
                    for upstream in next.by_ref().take(hedges) {
                        is_hedged = true;
                        if let Some(primary) = primary {
                            record_hedged_request(primary, &upstream.config().name);
                        }
                        running.0.push(self.start(upstream, request, scoring));
                    }
                }
            }
        }
    }

    /// Returns latency statistics (P50, P95, P99, average) for an upstream in milliseconds.
    #[must_use]
    pub fn get_latency_stats(&self, upstream_name: &str) -> Option<(u64, u64, u64, u64)> {
        let tracker = self.latency_trackers.get(upstream_name)?;

        let p50 = tracker.percentile(0.50)?;
        let p95 = tracker.percentile(0.95)?;
        let p99 = tracker.percentile(0.99)?;
        let avg = tracker.average()?;

        Some((p50, p95, p99, avg))
    }

    /// Removes latency tracker for a specific upstream.
    ///
    /// This is used when removing an upstream to clean up its tracking data.
    pub fn remove_latency_tracker(&self, upstream_name: &str) {
        self.latency_trackers.remove(upstream_name);
        debug!(upstream = %upstream_name, "removed upstream latency tracker");
    }

    /// Clears all latency tracking data.
    pub fn clear_latency_data(&self) {
        self.latency_trackers.clear();
        info!("cleared all latency tracking data");
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    #[test]
    fn test_hedge_config_defaults() {
        let config = HedgeConfig::default();

        assert!(config.enabled);
        assert_eq!(config.latency_quantile, 0.95);
        assert_eq!(config.min_delay_ms, 50);
        assert_eq!(config.max_delay_ms, 2000);
        assert_eq!(config.max_parallel, 2);
    }

    #[test]
    fn test_hedge_executor_creation() {
        let config = HedgeConfig::default();
        let executor = HedgeExecutor::new(config.clone());

        let retrieved_config = executor.get_config();
        assert_eq!(retrieved_config.enabled, config.enabled);
        assert_eq!(retrieved_config.latency_quantile, config.latency_quantile);
    }

    #[test]
    fn test_hedge_executor_latency_recording() {
        let executor = HedgeExecutor::new(HedgeConfig::default());

        executor.record_latency("test_upstream", 100);
        executor.record_latency("test_upstream", 200);
        executor.record_latency("test_upstream", 150);

        let stats = executor.get_latency_stats("test_upstream");
        assert!(stats.is_some());

        let (p50, _p95, _p99, avg) = stats.unwrap();
        assert_eq!(p50, 150);
        assert_eq!(avg, 150);
    }

    #[test]
    fn test_hedge_executor_config_update() {
        let executor = HedgeExecutor::new(HedgeConfig::default());

        let new_config = HedgeConfig {
            enabled: true,
            latency_quantile: 0.99,
            min_delay_ms: 100,
            max_delay_ms: 5000,
            max_parallel: 3,
        };

        executor.update_config(new_config.clone());

        let retrieved = executor.get_config();
        assert!(retrieved.enabled);
        assert_eq!(retrieved.latency_quantile, 0.99);
        assert_eq!(retrieved.max_parallel, 3);
    }

    #[test]
    fn test_hedge_executor_clear_data() {
        let executor = HedgeExecutor::new(HedgeConfig::default());

        executor.record_latency("test", 100);
        assert!(executor.get_latency_stats("test").is_some());

        executor.clear_latency_data();
        assert!(executor.get_latency_stats("test").is_none());
    }

    #[test]
    fn test_calculate_hedge_delay_basic() {
        let executor = HedgeExecutor::new(HedgeConfig::default());

        // Record some latency samples
        for latency in [100, 200, 150, 180, 220] {
            executor.record_latency("upstream-1", latency);
        }

        let delay = executor.calculate_hedge_delay("upstream-1");
        assert!(delay.is_some());

        #[allow(clippy::cast_possible_truncation)]
        let delay_ms = delay.unwrap().as_millis() as u64;
        // Should be clamped between min (50ms) and max (2000ms)
        assert!(delay_ms >= 50);
        assert!(delay_ms <= 2000);
    }

    #[test]
    fn test_calculate_hedge_delay_with_multiplier() {
        let executor = HedgeExecutor::new(HedgeConfig {
            enabled: true,
            latency_quantile: 0.99, // P99
            min_delay_ms: 100,
            max_delay_ms: 1000,
            max_parallel: 2,
        });

        // Record samples: 100ms repeated, P99 should be close to 500ms
        for _ in 0..95 {
            executor.record_latency("upstream-1", 100);
        }
        for _ in 0..5 {
            executor.record_latency("upstream-1", 500);
        }

        let delay = executor.calculate_hedge_delay("upstream-1");
        assert!(delay.is_some());

        #[allow(clippy::cast_possible_truncation)]
        let delay_ms = delay.unwrap().as_millis() as u64;
        // Should be at least min_delay_ms
        assert!(delay_ms >= 100);
        // P99 should be around 500ms, but at most max_delay_ms
        assert!(delay_ms <= 1000);
    }

    #[test]
    fn test_execute_hedged_first_wins() {
        let config = HedgeConfig {
            enabled: true,
            latency_quantile: 0.95,
            min_delay_ms: 50,
            max_delay_ms: 2000,
            max_parallel: 3,
        };
        let executor = HedgeExecutor::new(config);

        // Note: This test demonstrates the latency tracking logic
        // Full integration test with actual upstreams would require
        // mock HTTP clients, which is out of scope for unit tests

        // Record latency history with clear differences
        // Use enough samples to get reliable percentiles
        for _ in 0..100 {
            executor.record_latency("upstream-1", 100); // Fast
            executor.record_latency("upstream-2", 500); // Medium
            executor.record_latency("upstream-3", 1000); // Slow
        }

        // Verify latency data was recorded
        let stats1 = executor.get_latency_stats("upstream-1");
        let stats2 = executor.get_latency_stats("upstream-2");
        let stats3 = executor.get_latency_stats("upstream-3");

        assert!(stats1.is_some());
        assert!(stats2.is_some());
        assert!(stats3.is_some());

        // Verify P95 latencies are as expected
        let (_p50_1, p95_1, _p99_1, _avg_1) = stats1.unwrap();
        let (_p50_2, p95_2, _p99_2, _avg_2) = stats2.unwrap();
        let (_p50_3, p95_3, _p99_3, _avg_3) = stats3.unwrap();

        assert_eq!(p95_1, 100);
        assert_eq!(p95_2, 500);
        assert_eq!(p95_3, 1000);

        // Verify hedge delays reflect these latency differences
        let delay1 = executor.calculate_hedge_delay("upstream-1");
        let delay2 = executor.calculate_hedge_delay("upstream-2");
        let delay3 = executor.calculate_hedge_delay("upstream-3");

        assert!(delay1.is_some());
        assert!(delay2.is_some());
        assert!(delay3.is_some());

        // Delays should be based on P95, clamped by min/max
        assert_eq!(delay1.unwrap().as_millis(), 100);
        assert_eq!(delay2.unwrap().as_millis(), 500);
        assert_eq!(delay3.unwrap().as_millis(), 1000);
    }

    #[tokio::test]
    async fn test_execute_hedged_all_fail() {
        // Test that when all upstreams fail, hedging returns an error
        let executor = HedgeExecutor::new(HedgeConfig::default());

        // Verify empty upstreams returns error
        let request = Arc::new(crate::types::JsonRpcRequest::new(
            "eth_blockNumber",
            None,
            serde_json::json!(1),
        ));

        let result = executor.execute_hedged(request, vec![]).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            crate::upstream::errors::UpstreamError::NoHealthyUpstreams
        ));
    }

    #[test]
    fn test_hedge_timeout_configuration() {
        let config = HedgeConfig {
            enabled: true,
            latency_quantile: 0.95,
            min_delay_ms: 50,
            max_delay_ms: 2000,
            max_parallel: 2,
        };
        let executor = HedgeExecutor::new(config.clone());

        // Verify configuration is set correctly
        let retrieved = executor.get_config();
        assert_eq!(retrieved.min_delay_ms, 50);
        assert_eq!(retrieved.max_delay_ms, 2000);

        // Test with very high latency - should be capped at max_delay_ms
        for _ in 0..10 {
            executor.record_latency("slow-upstream", 5000);
        }

        let delay = executor.calculate_hedge_delay("slow-upstream");
        assert!(delay.is_some());
        #[allow(clippy::cast_possible_truncation)]
        let delay_ms = delay.unwrap().as_millis() as u64;
        assert_eq!(delay_ms, 2000); // Capped at max

        // Test with very low latency - should be at least min_delay_ms
        for _ in 0..10 {
            executor.record_latency("fast-upstream", 10);
        }

        let delay = executor.calculate_hedge_delay("fast-upstream");
        assert!(delay.is_some());
        #[allow(clippy::cast_possible_truncation)]
        let delay_ms = delay.unwrap().as_millis() as u64;
        assert!(delay_ms >= 50); // At least min
    }

    #[test]
    fn test_latency_recording_updates_percentiles() {
        let executor = HedgeExecutor::new(HedgeConfig::default());

        // Record initial low latency samples
        for _ in 0..50 {
            executor.record_latency("upstream-1", 100);
        }

        let stats_before = executor.get_latency_stats("upstream-1");
        assert!(stats_before.is_some());
        let (_p50_before, p95_before, _p99_before, _avg_before) = stats_before.unwrap();

        // Record high latency samples to shift percentiles
        for _ in 0..50 {
            executor.record_latency("upstream-1", 500);
        }

        let stats_after = executor.get_latency_stats("upstream-1");
        assert!(stats_after.is_some());
        let (_p50_after, p95_after, _p99_after, _avg_after) = stats_after.unwrap();

        // P95 should increase due to high latency samples
        assert!(p95_after > p95_before);

        // Verify the hedge delay is affected
        let delay = executor.calculate_hedge_delay("upstream-1");
        assert!(delay.is_some());
    }
}
