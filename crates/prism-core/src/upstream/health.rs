use crate::{
    cache::reorg_manager::{Head, ReorgManager},
    chain::{state::MAX_TIP_JUMP, ChainState},
    metrics::MetricsCollector,
    types::JsonRpcRequest,
    utils::hex_buffer::with_hex_u64,
};

use super::{
    endpoint::{HealthCheckResult, UpstreamEndpoint},
    manager::UpstreamManager,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::broadcast,
    time::{interval, Instant},
};
use tracing::{error, info, warn};

/// Health checks that have to miss the chain tip before it is rolled back.
const CHECKS_BEFORE_ROLLBACK: u32 = 2;

/// Health checks that have to find only blocks below the finalized one before Prism starts over.
const CHECKS_BEFORE_RESET: u32 = 3;

/// The chain tip that no provider had in the last health checks.
#[derive(Default)]
struct MissedTip {
    tip: u64,
    checks: u32,
    /// The chain tip while a provider reports a block far above it, and since when it has not
    /// moved
    stuck: Option<(u64, Instant)>,
}

impl MissedTip {
    fn restart(&mut self, tip: u64) {
        self.tip = tip;
        self.checks = 0;
    }
}

/// After this time without a new block, a provider that is far above the chain tip is probably
/// right, and the others are not.
const STUCK_TIP_AGE: Duration = Duration::from_secs(120);

/// Returns for each of these heights if it can be right.
///
/// It is not if two other providers are near each other, but not near this one. With only one other
/// provider nobody knows who is right, so a height far above the chain tip has to wait until the
/// tip does not move anymore.
fn find_plausible_heights(
    heights: &[u64],
    previous_tip: u64,
    stuck: &mut Option<(u64, Instant)>,
) -> Vec<bool> {
    let is_near = |a: u64, b: u64| a.abs_diff(b) <= MAX_TIP_JUMP;
    let mut has_waiting = false;
    let plausible = heights
        .iter()
        .enumerate()
        .map(|(index, height)| {
            let others = || {
                let others = heights.iter().enumerate().filter(move |(other, _)| *other != index);
                others.map(|(_, other)| *other)
            };
            // A provider that is behind is not wrong
            let is_above = others().all(|other| other < *height);
            if others().next().is_none() || others().any(|other| is_near(other, *height)) {
                return true;
            }
            let highest_other = others().max().unwrap_or(0);
            if !is_above {
                return true;
            }
            if others().filter(|other| is_near(*other, highest_other)).count() > 1 {
                return false;
            }
            if previous_tip == 0 || *height <= previous_tip.saturating_add(MAX_TIP_JUMP) {
                return true;
            }
            has_waiting = true;
            let since = match stuck {
                Some((tip, since)) if *tip == previous_tip => *since,
                _ => stuck.insert((previous_tip, Instant::now())).1,
            };
            since.elapsed() >= STUCK_TIP_AGE
        })
        .collect();
    if !has_waiting {
        *stuck = None;
    }
    plausible
}

/// Periodically monitors upstream endpoints and records health metrics.
///
/// Runs health checks at configured intervals, updating the `MetricsCollector`
/// with the results. Also manages WebSocket failure tracking to enable recovery
/// after upstream failures.
///
/// # `ChainState` Integration
///
/// Uses shared [`ChainState`] for direct chain tip reads (avoiding indirection through
/// [`ReorgManager`]), while mutations still go through `ReorgManager` to properly
/// handle cache invalidation on reorgs.
pub struct HealthChecker {
    upstream_manager: Arc<UpstreamManager>,
    metrics_collector: Arc<MetricsCollector>,
    reorg_manager: Option<Arc<ReorgManager>>,
    /// Direct access to chain state for reads (mutations go through `ReorgManager`)
    chain_state: Option<Arc<ChainState>>,
    check_interval: Duration,
}

impl HealthChecker {
    #[must_use]
    pub fn new(
        upstream_manager: Arc<UpstreamManager>,
        metrics_collector: Arc<MetricsCollector>,
        check_interval: Duration,
    ) -> Self {
        Self {
            upstream_manager,
            metrics_collector,
            reorg_manager: None,
            chain_state: None,
            check_interval,
        }
    }

    #[must_use]
    pub fn with_reorg_manager(mut self, reorg_manager: Arc<ReorgManager>) -> Self {
        self.reorg_manager = Some(reorg_manager);
        self
    }

    #[must_use]
    pub fn with_chain_state(mut self, chain_state: Arc<ChainState>) -> Self {
        self.chain_state = Some(chain_state);
        self
    }

    #[must_use]
    pub fn start_with_shutdown(
        &self,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> tokio::task::JoinHandle<()> {
        let upstream_manager = self.upstream_manager.clone();
        let metrics_collector = self.metrics_collector.clone();
        let check_interval = self.check_interval;

        let reorg_manager_clone = self.reorg_manager.clone();
        let chain_state_clone = self.chain_state.clone();

        tokio::spawn(async move {
            let mut interval = interval(check_interval);
            let mut missed_tip = MissedTip::default();

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if let Err(e) = Self::check_all_upstreams(
                            &upstream_manager,
                            &metrics_collector,
                            reorg_manager_clone.as_ref(),
                            chain_state_clone.as_ref(),
                            &mut missed_tip,
                        ).await {
                            error!(error = %e, "health check failed");
                        }
                    }
                    _ = shutdown_rx.recv() => {
                        tracing::info!("health checker shutting down");
                        break;
                    }
                }
            }
        })
    }

    /// Performs health checks on all registered upstream endpoints.
    ///
    /// For each upstream, records the health status in metrics and resets WebSocket
    /// failure tracking on successful checks to enable reconnection after recovery.
    /// Also tracks latency percentiles for hedging decisions and block numbers for
    /// scoring-based upstream selection.
    ///
    /// **Reorg Detection**: Also asks the provider with the highest block for this block, so that
    /// reorgs are found without a WebSocket connection. If all providers stay below the chain tip,
    /// the tip is rolled back. `missed_tip` tells which tip the previous checks did not find.
    ///
    /// # `ChainState` Usage
    ///
    /// When `chain_state` is provided, reads chain tip directly for efficiency.
    /// Falls back to `ReorgManager.get_current_tip()` if `chain_state` is not available.
    /// Mutations always go through `ReorgManager` to ensure proper cache invalidation.
    ///
    /// # Complexity Note
    ///
    /// This function exceeds the line limit due to coordinating multiple subsystems
    /// (metrics, health, reorg detection, finality tracking) in a single pass over
    /// upstreams. Splitting into smaller functions would require passing many
    /// intermediate values between them, reducing rather than improving clarity.
    /// The linear structure with clear section comments makes the flow easy to follow.
    #[allow(clippy::too_many_lines)]
    async fn check_all_upstreams(
        upstream_manager: &UpstreamManager,
        metrics_collector: &MetricsCollector,
        reorg_manager: Option<&Arc<ReorgManager>>,
        chain_state: Option<&Arc<ChainState>>,
        missed_tip: &mut MissedTip,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let get_tip = |reorg_manager: &Arc<ReorgManager>| {
            chain_state.map_or_else(|| reorg_manager.get_current_tip(), |state| state.current_tip())
        };
        // The checks take a while, and the tip can move on meanwhile
        let previous_tip = reorg_manager.map(get_tip);
        let upstreams = upstream_manager.get_all_upstreams();
        let mut healthy_count = 0usize;
        let known_tip = upstream_manager.get_chain_tip();
        // The blocks that the healthy upstreams reported, and if they are recorded already
        let mut reported = Vec::new();

        for upstream in upstreams.iter() {
            let upstream_name = Arc::clone(&upstream.config().name);
            let HealthCheckResult { is_healthy, block_number, latency_ms } =
                upstream.health_check_with_details().await;

            if is_healthy {
                healthy_count += 1;
                metrics_collector.record_upstream_health(&upstream_name, true);
                metrics_collector.record_health_check(&upstream_name, true, latency_ms);

                upstream.record_websocket_success().await;
                upstream.check_chain_id().await;

                if let Some(latency_ms) = latency_ms {
                    let hedge_executor = upstream_manager.get_hedge_executor();
                    hedge_executor.record_latency(&upstream_name, latency_ms);

                    upstream_manager.record_scoring_success(&upstream_name, latency_ms);
                }

                if let Some(block) = block_number {
                    let tip = upstream_manager.get_chain_tip();
                    let is_usual = tip > 0 && block <= tip.saturating_add(MAX_TIP_JUMP);
                    if is_usual && !upstream.has_other_chain_id() {
                        upstream_manager.record_block_number(&upstream_name, block).await;
                    }
                    let finalized_block = upstream.get_health().await.finalized_block;
                    reported.push((Arc::clone(upstream), block, is_usual, finalized_block));
                }

                if let Some((p50, p95, p99, avg)) =
                    upstream_manager.get_upstream_latency_stats(&upstream_name)
                {
                    metrics_collector.record_upstream_latency_percentiles(
                        &upstream_name,
                        p50,
                        p95,
                        p99,
                        avg,
                    );
                }

                let cb_state = upstream.get_circuit_breaker_state().await;
                let cb_failures = upstream.get_circuit_breaker_failure_count().await;
                metrics_collector.record_circuit_breaker_state(
                    &upstream_name,
                    cb_state,
                    cb_failures,
                );

                if let Some(score) = upstream_manager.get_upstream_score(&upstream_name) {
                    metrics_collector.record_upstream_score(
                        &upstream_name,
                        score.composite_score,
                        score.latency_factor,
                        score.error_rate_factor,
                        score.throttle_factor,
                        score.block_lag_factor,
                    );
                    metrics_collector.record_upstream_error_rate(&upstream_name, score.error_rate);
                    metrics_collector
                        .record_upstream_throttle_rate(&upstream_name, score.throttle_rate);
                    metrics_collector
                        .record_upstream_block_lag(&upstream_name, score.block_head_lag);
                }

                if let Some(rt) = latency_ms {
                    if let Some(block) = block_number {
                        info!(
                            upstream = %upstream_name,
                            response_time_ms = rt,
                            block_number = block,
                            "health check passed for upstream"
                        );
                    } else {
                        info!(
                            upstream = %upstream_name,
                            response_time_ms = rt,
                            "health check passed for upstream"
                        );
                    }
                } else {
                    info!(upstream = %upstream_name, "health check passed for upstream");
                }
            } else {
                metrics_collector.record_upstream_health(&upstream_name, false);
                metrics_collector.record_health_check(&upstream_name, false, latency_ms);

                if latency_ms.is_some() {
                    upstream_manager.record_scoring_error(&upstream_name);
                }

                let cb_state = upstream.get_circuit_breaker_state().await;
                let cb_failures = upstream.get_circuit_breaker_failure_count().await;
                metrics_collector.record_circuit_breaker_state(
                    &upstream_name,
                    cb_state,
                    cb_failures,
                );

                if let Some(rt) = latency_ms {
                    warn!(
                        upstream = %upstream_name,
                        response_time_ms = rt,
                        "health check failed for upstream"
                    );
                } else {
                    warn!(upstream = %upstream_name, "health check failed for upstream");
                }
            }
        }

        // Without an upstream of the configured chain, the configuration is probably wrong
        let is_chain_known = upstreams.iter().any(|upstream| upstream.has_right_chain_id());
        let (other_chain, reported): (Vec<_>, Vec<_>) = reported
            .into_iter()
            .partition(|(upstream, ..)| is_chain_known && upstream.has_other_chain_id());
        let heights: Vec<u64> = reported.iter().map(|(_, block, ..)| *block).collect();
        let plausible = find_plausible_heights(&heights, known_tip, &mut missed_tip.stuck);
        let mut max_finalized_block = 0u64;
        let mut highest: Option<(u64, Arc<UpstreamEndpoint>)> = None;
        let mut excluded: Vec<_> = other_chain.into_iter().map(|(upstream, ..)| upstream).collect();
        for ((upstream, block, is_recorded, finalized_block), is_plausible) in
            reported.into_iter().zip(plausible)
        {
            if !is_plausible {
                excluded.push(upstream);
                continue;
            }
            upstream.set_excluded(false);
            if !is_recorded || upstream.has_other_chain_id() {
                upstream_manager.record_block_number(&upstream.config().name, block).await;
            }
            max_finalized_block = max_finalized_block.max(finalized_block.unwrap_or(0));
            if highest.as_ref().is_none_or(|(number, _)| block > *number) {
                highest = Some((block, upstream));
            }
        }
        for upstream in excluded {
            upstream.set_excluded(true);
            healthy_count -= 1;
            metrics_collector.record_upstream_health(&upstream.config().name, false);
        }

        metrics_collector.record_healthy_upstream_count(healthy_count);
        // The first check after a start only knows it now
        let chain_tip = upstream_manager.get_chain_tip();
        if chain_tip > 0 {
            metrics_collector.record_chain_tip(chain_tip);
        }

        if max_finalized_block > 0 {
            if let Some(reorg_mgr) = reorg_manager {
                reorg_mgr.update_finalized_block(max_finalized_block).await;
            }
        }

        if let (Some(reorg_mgr), Some(previous_tip), Some((max_block, upstream))) =
            (reorg_manager, previous_tip, highest)
        {
            // Higher block numbers have already been recorded as the new tip above
            if max_block >= previous_tip || get_tip(reorg_mgr) != previous_tip {
                missed_tip.restart(0);
            } else {
                if missed_tip.tip != previous_tip {
                    missed_tip.restart(previous_tip);
                }
                missed_tip.checks += 1;
                // Finalized blocks are never replaced, so the providers have to be sure about it
                let is_reset = max_block <= reorg_mgr.get_finalized_block();
                if is_reset && missed_tip.checks >= CHECKS_BEFORE_RESET {
                    missed_tip.restart(0);
                    reorg_mgr.reset_chain(previous_tip, max_block).await;
                } else if !is_reset && missed_tip.checks >= CHECKS_BEFORE_ROLLBACK {
                    missed_tip.restart(0);
                    reorg_mgr.roll_back(previous_tip, max_block).await;
                } else {
                    // The provider with the latest block may just have failed or be a bit slower
                    info!(
                        current_tip = previous_tip,
                        max_block, "no provider has the latest block, checking again"
                    );
                }
            }
            Self::check_for_reorg(&upstream, reorg_mgr).await;
            reorg_mgr.trigger_cleanup();
        }

        Ok(())
    }

    /// Compares the latest block of an upstream with the known blocks.
    async fn check_for_reorg(upstream: &UpstreamEndpoint, reorg_manager: &ReorgManager) {
        let Some(head) = Self::fetch_head(upstream, "latest").await else {
            return;
        };
        // Heads are missing in between, so ask which part of the known chain is still valid. This
        // has to come second: a reorg after it is found by the next check
        if let Some(latest) = reorg_manager.latest_known_block() {
            if head.number > latest.saturating_add(1) {
                let known = with_hex_u64(latest, ToString::to_string);
                if let Some(known) = Self::fetch_head(upstream, &known).await {
                    reorg_manager.update_head_after(known, head).await;
                    return;
                }
            }
        }
        reorg_manager.update_head(head).await;
    }

    async fn fetch_head(upstream: &UpstreamEndpoint, block: &str) -> Option<Head> {
        let request = JsonRpcRequest::new(
            "eth_getBlockByNumber",
            Some(serde_json::json!([block, false])),
            serde_json::Value::Number(3.into()),
        );
        let response = upstream.send(&request).await.ok()?;
        Head::from_json(response.result.as_ref()?)
    }

    pub async fn check_upstream(&self, name: &str) -> Option<bool> {
        let upstreams = self.upstream_manager.get_all_upstreams();

        for upstream in upstreams.iter() {
            if upstream.config().name.as_ref() == name {
                let result = upstream.health_check().await;

                let health = upstream.get_health().await;
                let status = if result { "PASSED" } else { "FAILED" };

                if let Some(rt) = health.response_time_ms {
                    info!(
                        upstream = %name,
                        status = %status,
                        response_time_ms = rt,
                        "manual health check"
                    );
                } else {
                    info!(upstream = %name, status = %status, "manual health check");
                }

                return Some(result);
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::UpstreamConfig;

    fn create_test_upstream_manager() -> (Arc<UpstreamManager>, Arc<ChainState>) {
        let chain_state = Arc::new(ChainState::new());
        let upstream_manager = Arc::new(
            crate::upstream::UpstreamManagerBuilder::new()
                .chain_state(Arc::clone(&chain_state))
                .build()
                .unwrap(),
        );
        (upstream_manager, chain_state)
    }

    fn test_config(name: &str, url: &str) -> UpstreamConfig {
        UpstreamConfig {
            url: url.to_string(),
            name: Arc::from(name),
            weight: 100,
            timeout_seconds: 30,
            supports_websocket: false,
            ws_url: None,
            circuit_breaker_threshold: 5,
            circuit_breaker_timeout_seconds: 60,
            chain_id: 1,
        }
    }

    #[tokio::test]
    async fn test_health_checker_creation() {
        let chain_state = Arc::new(crate::chain::ChainState::new());
        let upstream_manager = Arc::new(
            crate::upstream::UpstreamManagerBuilder::new()
                .chain_state(chain_state)
                .build()
                .unwrap(),
        );
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());
        let config = UpstreamConfig {
            url: "https://example.com".to_string(),
            name: Arc::from("test"),
            weight: 1,
            timeout_seconds: 30,
            supports_websocket: false,
            ws_url: None,
            circuit_breaker_threshold: 2,
            circuit_breaker_timeout_seconds: 1,
            chain_id: 0,
        };

        upstream_manager.add_upstream(config);

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(60));

        assert!(health_checker.check_upstream("test").await.is_some());
    }

    #[tokio::test]
    async fn test_health_checker_new_basic() {
        let (upstream_manager, _chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(30));

        assert!(health_checker.reorg_manager.is_none());
        assert!(health_checker.chain_state.is_none());
        assert_eq!(health_checker.check_interval, Duration::from_secs(30));
    }

    #[tokio::test]
    async fn test_health_checker_with_chain_state() {
        let (upstream_manager, chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(30))
                .with_chain_state(chain_state);

        assert!(health_checker.chain_state.is_some());
    }

    #[tokio::test]
    async fn test_health_checker_builder_chain() {
        let (upstream_manager, chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(30))
                .with_chain_state(chain_state);

        assert!(health_checker.chain_state.is_some());
        assert!(health_checker.reorg_manager.is_none());
    }

    #[tokio::test]
    async fn test_check_upstream_not_found() {
        let (upstream_manager, _chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        upstream_manager.add_upstream(test_config("upstream1", "https://example.com"));

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(30));

        let result = health_checker.check_upstream("nonexistent").await;
        assert!(result.is_none(), "Non-existent upstream should return None");
    }

    #[tokio::test]
    async fn test_check_upstream_found() {
        let (upstream_manager, _chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        upstream_manager.add_upstream(test_config("test-upstream", "https://example.com"));

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(30));

        let result = health_checker.check_upstream("test-upstream").await;
        assert!(result.is_some(), "Existing upstream should return Some");
    }

    #[tokio::test]
    async fn test_check_upstream_multiple_upstreams() {
        let (upstream_manager, _chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        upstream_manager.add_upstream(test_config("upstream1", "https://example1.com"));
        upstream_manager.add_upstream(test_config("upstream2", "https://example2.com"));
        upstream_manager.add_upstream(test_config("upstream3", "https://example3.com"));

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(30));

        assert!(health_checker.check_upstream("upstream1").await.is_some());
        assert!(health_checker.check_upstream("upstream2").await.is_some());
        assert!(health_checker.check_upstream("upstream3").await.is_some());
        assert!(health_checker.check_upstream("upstream4").await.is_none());
    }

    #[tokio::test]
    async fn test_check_upstream_empty_name() {
        let (upstream_manager, _chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        upstream_manager.add_upstream(test_config("upstream1", "https://example.com"));

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(30));

        let result = health_checker.check_upstream("").await;
        assert!(result.is_none(), "Empty name should not match");
    }

    #[tokio::test]
    async fn test_start_with_shutdown_immediate() {
        let (upstream_manager, _chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(3600));

        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);

        let handle = health_checker.start_with_shutdown(shutdown_rx);

        shutdown_tx.send(()).expect("Send should succeed");

        let result = tokio::time::timeout(Duration::from_secs(1), handle).await;
        assert!(result.is_ok(), "Health checker should shut down promptly");
    }

    #[tokio::test]
    async fn test_start_with_shutdown_delayed() {
        let (upstream_manager, _chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(3600));

        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);

        let handle = health_checker.start_with_shutdown(shutdown_rx);

        tokio::time::sleep(Duration::from_millis(50)).await;

        shutdown_tx.send(()).expect("Send should succeed");

        let result = tokio::time::timeout(Duration::from_secs(1), handle).await;
        assert!(result.is_ok(), "Health checker should shut down");
    }

    #[tokio::test]
    async fn test_check_all_upstreams_empty() {
        let (upstream_manager, _chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        let result = HealthChecker::check_all_upstreams(
            &upstream_manager,
            &metrics_collector,
            None,
            None,
            &mut MissedTip::default(),
        )
        .await;

        assert!(result.is_ok(), "Empty check should succeed");
    }

    #[tokio::test]
    async fn test_check_all_upstreams_with_upstreams() {
        let (upstream_manager, chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        upstream_manager.add_upstream(test_config("upstream1", "https://example1.com"));
        upstream_manager.add_upstream(test_config("upstream2", "https://example2.com"));

        let result = HealthChecker::check_all_upstreams(
            &upstream_manager,
            &metrics_collector,
            None,
            Some(&chain_state),
            &mut MissedTip::default(),
        )
        .await;

        assert!(result.is_ok(), "Check with upstreams should succeed");
    }

    #[tokio::test]
    async fn test_check_all_upstreams_with_chain_state() {
        let (upstream_manager, chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        upstream_manager.add_upstream(test_config("upstream1", "https://example1.com"));

        let result = HealthChecker::check_all_upstreams(
            &upstream_manager,
            &metrics_collector,
            None,
            Some(&chain_state),
            &mut MissedTip::default(),
        )
        .await;

        assert!(result.is_ok(), "Check with chain state should succeed");
    }

    #[test]
    fn test_check_interval_various_durations() {
        let (upstream_manager, _chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        let hc1 = HealthChecker::new(
            Arc::clone(&upstream_manager),
            Arc::clone(&metrics_collector),
            Duration::from_secs(1),
        );
        assert_eq!(hc1.check_interval, Duration::from_secs(1));

        let hc2 = HealthChecker::new(
            Arc::clone(&upstream_manager),
            Arc::clone(&metrics_collector),
            Duration::from_secs(300),
        );
        assert_eq!(hc2.check_interval, Duration::from_secs(300));

        let hc3 =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_millis(500));
        assert_eq!(hc3.check_interval, Duration::from_millis(500));
    }

    #[tokio::test]
    async fn test_health_checker_full_setup() {
        let (upstream_manager, chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        let config1 = UpstreamConfig {
            circuit_breaker_threshold: 3,
            ..test_config("primary", "https://primary.com")
        };
        let config2 = UpstreamConfig {
            circuit_breaker_threshold: 5,
            ..test_config("secondary", "https://secondary.com")
        };

        upstream_manager.add_upstream(config1);
        upstream_manager.add_upstream(config2);

        let health_checker =
            HealthChecker::new(upstream_manager, metrics_collector, Duration::from_secs(30))
                .with_chain_state(chain_state);

        assert!(health_checker.chain_state.is_some());
        assert_eq!(health_checker.check_interval, Duration::from_secs(30));

        assert!(health_checker.check_upstream("primary").await.is_some());
        assert!(health_checker.check_upstream("secondary").await.is_some());
    }

    #[tokio::test]
    async fn test_health_checker_with_unhealthy_upstream() {
        let (upstream_manager, _chain_state) = create_test_upstream_manager();
        let metrics_collector = Arc::new(MetricsCollector::new().unwrap());

        let config = UpstreamConfig {
            circuit_breaker_threshold: 2,
            ..test_config("fragile", "https://fragile.com")
        };
        upstream_manager.add_upstream(config);

        let health_checker = HealthChecker::new(
            upstream_manager.clone(),
            metrics_collector,
            Duration::from_secs(30),
        );

        let upstreams = upstream_manager.get_all_upstreams();
        let upstream = upstreams.iter().find(|u| u.config().name.as_ref() == "fragile").unwrap();
        upstream.circuit_breaker().on_failure().await;
        upstream.circuit_breaker().on_failure().await;

        let result = health_checker.check_upstream("fragile").await;
        assert!(result.is_some(), "Should return Some even for unhealthy");
        assert!(!result.unwrap(), "Tripped circuit breaker should be unhealthy");
    }

    /// Chain of a mock provider: blocks from `fork` on have other hashes than before.
    #[derive(Clone, Copy)]
    struct MockChain {
        tip: u64,
        fork: u64,
        finalized: Option<u64>,
        chain_id: u64,
    }

    impl MockChain {
        fn new(tip: u64, fork: u64) -> Self {
            Self { tip, fork, finalized: None, chain_id: 1 }
        }

        fn hash(self, number: u64) -> [u8; 32] {
            let mut hash = [if number >= self.fork { 0xBB } else { 0xAA }; 32];
            hash[..8].copy_from_slice(&number.to_be_bytes());
            hash
        }

        fn answer(self, request: &serde_json::Value) -> serde_json::Value {
            let hex = |hash: [u8; 32]| crate::utils::hex_buffer::format_hash32(&hash);
            if request["method"] == "eth_chainId" {
                return serde_json::json!(format!("{:#x}", self.chain_id));
            }
            let number = match (request["params"][0].as_str(), self.finalized) {
                (None, _) => return serde_json::json!(format!("{:#x}", self.tip)),
                (Some("latest"), _) => self.tip,
                (Some("finalized"), None) => return serde_json::Value::Null,
                (Some("finalized"), Some(finalized)) => finalized,
                (Some(number), _) => crate::utils::hex_buffer::parse_hex_u64(number).unwrap(),
            };
            serde_json::json!({
                "number": format!("{number:#x}"),
                "hash": hex(self.hash(number)),
                "parentHash": hex(self.hash(number - 1)),
            })
        }
    }

    /// Prism with one provider and without a WebSocket. Blocks 90 to 100 are cached.
    struct HttpOnly {
        chain: Arc<std::sync::Mutex<MockChain>>,
        upstreams: Arc<UpstreamManager>,
        state: Arc<ChainState>,
        reorgs: Arc<ReorgManager>,
        cache: Arc<crate::cache::CacheManager>,
        missed_tip: MissedTip,
        servers: Vec<mockito::ServerGuard>,
    }

    impl HttpOnly {
        async fn new() -> Self {
            let chain = Arc::new(std::sync::Mutex::new(MockChain::new(100, u64::MAX)));
            let server = Self::start(&chain).await;

            let (upstreams, state) = create_test_upstream_manager();
            upstreams.add_upstream(test_config("provider", &server.url()));
            let cache = Arc::new(
                crate::cache::CacheManager::new(
                    &crate::cache::CacheManagerConfig::default(),
                    Arc::clone(&state),
                )
                .unwrap(),
            );
            let reorgs = Arc::new(ReorgManager::new(
                crate::cache::reorg_manager::ReorgManagerConfig::default(),
                Arc::clone(&state),
                Arc::clone(&cache),
            ));
            let mut setup = Self {
                chain,
                upstreams,
                state,
                reorgs,
                cache,
                missed_tip: MissedTip::default(),
                servers: vec![server],
            };
            setup.check().await;
            tokio::task::yield_now().await;
            for number in 90..=100 {
                let header = crate::cache::types::BlockHeader {
                    number,
                    hash: MockChain::new(100, u64::MAX).hash(number),
                    ..Default::default()
                };
                setup.cache.insert_header(header).await;
            }
            setup
        }

        async fn start(chain: &Arc<std::sync::Mutex<MockChain>>) -> mockito::ServerGuard {
            let answers = Arc::clone(chain);
            let mut server = mockito::Server::new_async().await;
            server
                .mock("POST", "/")
                .with_body_from_request(move |request| {
                    let request = serde_json::from_slice(request.body().unwrap()).unwrap();
                    let result = answers.lock().unwrap().answer(&request);
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                        .to_string()
                        .into_bytes()
                })
                .expect_at_least(1)
                .create_async()
                .await;
            server
        }

        async fn add_provider(
            &mut self,
            name: &str,
            chain: MockChain,
        ) -> Arc<std::sync::Mutex<MockChain>> {
            let chain = Arc::new(std::sync::Mutex::new(chain));
            let server = Self::start(&chain).await;
            self.upstreams.add_upstream(test_config(name, &server.url()));
            self.servers.push(server);
            chain
        }

        async fn healthy(&self) -> Vec<String> {
            let healthy = self.upstreams.get_healthy_upstreams().await;
            healthy.iter().map(|upstream| upstream.config().name.to_string()).collect()
        }

        async fn check(&mut self) {
            HealthChecker::check_all_upstreams(
                &self.upstreams,
                &MetricsCollector::new().unwrap(),
                Some(&self.reorgs),
                None,
                &mut self.missed_tip,
            )
            .await
            .unwrap();
        }

        fn set_chain(&self, tip: u64, fork: u64) {
            *self.chain.lock().unwrap() = MockChain::new(tip, fork);
        }

        fn cached(&self) -> Vec<u64> {
            (90..=100).filter(|n| self.cache.get_header_by_number(*n).is_some()).collect()
        }
    }

    #[tokio::test]
    async fn test_reorgs_are_found_without_websocket() {
        // Same height, next height, and with missed heads
        for tip in [100, 101, 105] {
            let mut setup = HttpOnly::new().await;
            assert_eq!(setup.state.current_tip(), 100);

            setup.set_chain(tip, 99);
            setup.check().await;

            let hash = MockChain::new(tip, 99).hash(tip);
            assert_eq!(setup.state.current_tip_with_hash(), (tip, hash));
            assert!(setup.cached().iter().all(|n| *n < 99), "{tip}: {:?}", setup.cached());
        }
    }

    #[tokio::test]
    async fn test_blocks_stay_cached_without_websocket() {
        let mut setup = HttpOnly::new().await;
        for tip in [100, 101, 105, 150] {
            setup.set_chain(tip, u64::MAX);
            setup.check().await;
            assert_eq!(setup.state.current_tip(), tip);
            assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());
        }
    }

    #[tokio::test]
    async fn test_rollback_needs_two_checks() {
        let mut setup = HttpOnly::new().await;

        setup.set_chain(97, u64::MAX);
        setup.check().await;
        assert_eq!(setup.state.current_tip(), 100, "the provider can just be slower");
        assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());

        setup.check().await;
        assert_eq!(setup.state.current_tip(), 97);
        assert_eq!(setup.cached(), (90..=96).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn test_reset_of_the_chain_needs_three_checks() {
        let mut setup = HttpOnly::new().await;
        // The first check reads the finalized block, the second one uses it
        setup.chain.lock().unwrap().finalized = Some(98);
        setup.check().await;
        setup.check().await;
        assert_eq!(setup.state.finalized_block(), 98);

        // The test network was started again
        *setup.chain.lock().unwrap() = MockChain { finalized: Some(94), ..MockChain::new(95, 0) };
        for _ in 0..2 {
            setup.check().await;
            assert_eq!(setup.state.current_tip(), 100);
            assert_eq!(setup.state.finalized_block(), 98);
        }
        setup.check().await;

        let hash = MockChain::new(95, 0).hash(95);
        assert_eq!(setup.state.current_tip_with_hash(), (95, hash));
        assert!(setup.cached().is_empty(), "the blocks belong to the old chain");

        setup.chain.lock().unwrap().tip = 96;
        setup.check().await;
        assert_eq!(setup.state.current_tip(), 96);
        assert_eq!(setup.state.finalized_block(), 94);
    }

    #[tokio::test]
    async fn test_a_single_provider_cannot_set_an_impossible_tip() {
        let mut setup = HttpOnly::new().await;
        setup.add_provider("second", MockChain::new(100, u64::MAX)).await;
        setup.add_provider("wrong", MockChain::new(5_000_000, u64::MAX)).await;
        for tip in 101..=106 {
            setup.set_chain(tip, u64::MAX);
            setup.check().await;
            assert_eq!(setup.state.current_tip(), tip);
        }
        assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn test_a_tip_far_ahead_is_used_if_it_can_be_right() {
        // The only provider
        let mut setup = HttpOnly::new().await;
        setup.set_chain(5_000_000, u64::MAX);
        setup.check().await;
        assert_eq!(setup.state.current_tip(), 5_000_000);

        // Two providers agree, for example because Prism had no connection for a while
        let mut setup = HttpOnly::new().await;
        setup.set_chain(5_000_000, u64::MAX);
        setup.add_provider("second", MockChain::new(5_000_003, u64::MAX)).await;
        setup.check().await;
        assert_eq!(setup.state.current_tip(), 5_000_003);

        // The other one still loads the chain, or is stuck
        let mut setup = HttpOnly::new().await;
        setup.add_provider("second", MockChain::new(5_000_000, u64::MAX)).await;
        setup.check().await;
        assert_eq!(setup.state.current_tip(), 100);
        assert_eq!(setup.healthy().await, ["provider"]);
        // The tip has not moved for a while
        let (_, since) = setup.missed_tip.stuck.as_mut().unwrap();
        *since = since.checked_sub(STUCK_TIP_AGE).unwrap();
        setup.check().await;
        assert_eq!(setup.state.current_tip(), 5_000_000);
        assert_eq!(setup.healthy().await, ["provider", "second"]);
    }

    #[tokio::test]
    async fn test_a_provider_of_another_chain_is_not_used() {
        let mut setup = HttpOnly::new().await;
        let other = MockChain { chain_id: 137, ..MockChain::new(5_000_000, u64::MAX) };
        let other = setup.add_provider("other", other).await;
        for _ in 0..4 {
            setup.check().await;
            assert_eq!(setup.healthy().await, ["provider"]);
            assert_eq!(setup.state.current_tip(), 100);
        }
        // The provider was corrected
        *other.lock().unwrap() = MockChain::new(100, u64::MAX);
        setup.check().await;
        setup.check().await;
        assert_eq!(setup.healthy().await, ["provider", "other"]);

        // Without a provider of the configured chain, this is probably an error in the
        // configuration
        let mut setup = HttpOnly::new().await;
        setup.upstreams.remove_upstream("provider");
        let other = MockChain { chain_id: 137, ..MockChain::new(200, u64::MAX) };
        setup.add_provider("other", other).await;
        setup.check().await;
        assert_eq!(setup.healthy().await, ["other"]);
        assert_eq!(setup.state.current_tip(), 200);
    }

    #[tokio::test]
    async fn test_old_logs_are_removed_without_websocket() {
        let mut setup = HttpOnly::new().await;
        assert_eq!(setup.cache.last_cleanup_block.load(std::sync::atomic::Ordering::Acquire), 100);

        for (tip, cleanup) in [(150, 100), (250, 250)] {
            setup.set_chain(tip, u64::MAX);
            setup.check().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                setup.cache.last_cleanup_block.load(std::sync::atomic::Ordering::Acquire),
                cleanup
            );
        }
    }

    #[tokio::test]
    async fn test_slow_provider_does_not_roll_back_a_moving_tip() {
        let mut setup = HttpOnly::new().await;

        for tip in 101..=105 {
            // A head from a WebSocket connection to a faster provider
            let chain = MockChain::new(tip, u64::MAX);
            setup.reorgs.update_tip(tip, chain.hash(tip)).await;
            setup.set_chain(tip - 1, u64::MAX);
            setup.check().await;
            assert_eq!(setup.state.current_tip(), tip);
            assert_eq!(setup.cached(), (90..=100).collect::<Vec<_>>());
        }
    }

    #[tokio::test]
    async fn test_duration_is_the_one_of_the_health_check() {
        const DELAY: Duration = Duration::from_millis(200);
        let mut server = mockito::Server::new_async().await;
        let mock = server.mock("POST", "/").with_chunked_body(|body| {
            std::thread::sleep(DELAY);
            body.write_all(br#"{"jsonrpc":"2.0","id":1,"result":"0x5"}"#)
        });
        mock.expect_at_least(1).create_async().await;
        let (upstreams, _) = create_test_upstream_manager();
        upstreams.add_upstream(test_config("slow", &server.url()));

        let collector = MetricsCollector::new().unwrap();
        let missed_tip = &mut MissedTip::default();
        HealthChecker::check_all_upstreams(&upstreams, &collector, None, None, missed_tip)
            .await
            .unwrap();
        let (p50, ..) = upstreams.get_upstream_latency_stats("slow").expect("was recorded");
        assert!(p50 >= 200, "{p50} ms");
        let metrics = collector.get_prometheus_metrics();
        assert!(metrics.contains("\nrpc_chain_tip_block "), "known after the first check");
    }
}
