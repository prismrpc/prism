//! Alert rule evaluation and background monitoring.
//!
//! Provides automatic evaluation of alert rules based on system metrics and
//! creates alerts when conditions are met.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use parking_lot::Mutex;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::{
    manager::AlertManager,
    types::{Alert, AlertCondition, AlertRule},
};
use crate::{
    metrics::{MetricsCollector, RequestTotals},
    upstream::{
        circuit_breaker::CircuitBreakerState, endpoint::UpstreamEndpoint, manager::UpstreamManager,
    },
};

/// Rates and average durations of fewer requests say too little.
const MIN_REQUESTS: u64 = 10;

/// How long the evaluator waits for [`MIN_REQUESTS`] before it starts to count again.
const MAX_WINDOW: Duration = Duration::from_mins(5);

/// Result of the evaluation of a rule.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// The condition is met. Contains the message of the alert.
    Triggered(String),
    /// The condition is not met, so open alerts of the rule are resolved.
    Clear,
    /// There is too little information, so nothing changes.
    Unknown,
}

impl Outcome {
    fn new(is_triggered: bool, message: impl FnOnce() -> String) -> Self {
        if is_triggered {
            Self::Triggered(message())
        } else {
            Self::Clear
        }
    }
}

/// The requests since the last evaluation.
struct Window {
    start: Instant,
    totals: RequestTotals,
}

/// Returns if the upstream is down, or `None` if that is not clear.
///
/// The circuit breaker alone does not tell. In an outage it is half-open most of the time, because
/// it only stays open for `circuit_breaker_timeout_seconds`.
///
/// A new upstream counts as healthy, but this is only known once it has answered. Otherwise a new
/// name for one that is down would end the alert.
async fn is_down(upstream: &UpstreamEndpoint) -> Option<bool> {
    let health = upstream.get_health().await;
    if !health.is_healthy {
        return Some(true);
    }
    match upstream.get_circuit_breaker_state().await {
        CircuitBreakerState::Open => Some(true),
        CircuitBreakerState::HalfOpen => None,
        CircuitBreakerState::Closed => health.response_time_ms.map(|_| false),
    }
}

/// Evaluates alert rules in the background and creates alerts when conditions are met.
///
/// The evaluator runs on a periodic interval, checking all enabled rules against
/// current system metrics. It respects cooldown periods to prevent alert spam and
/// handles errors gracefully to avoid crashing the server.
pub struct AlertEvaluator {
    alert_manager: Arc<AlertManager>,
    metrics_collector: Arc<MetricsCollector>,
    upstream_manager: Arc<UpstreamManager>,
    evaluation_interval: Duration,
    /// Tracks the last time each rule fired an alert
    last_alert_times: Arc<tokio::sync::RwLock<HashMap<String, chrono::DateTime<Utc>>>>,
    window: Mutex<Window>,
}

impl AlertEvaluator {
    /// Creates a new alert evaluator.
    ///
    /// # Arguments
    ///
    /// * `alert_manager` - Manager for storing and retrieving alerts
    /// * `metrics_collector` - Collector for system metrics
    /// * `upstream_manager` - Manager for upstream endpoints
    /// * `evaluation_interval` - How often to evaluate rules (e.g., 30 seconds)
    #[must_use]
    pub fn new(
        alert_manager: Arc<AlertManager>,
        metrics_collector: Arc<MetricsCollector>,
        upstream_manager: Arc<UpstreamManager>,
        evaluation_interval: Duration,
    ) -> Self {
        let window = Mutex::new(Window {
            start: Instant::now(),
            totals: metrics_collector.request_totals(),
        });
        Self {
            window,
            alert_manager,
            metrics_collector,
            upstream_manager,
            evaluation_interval,
            last_alert_times: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
        }
    }

    /// Starts the background evaluation task.
    ///
    /// Spawns a tokio task that periodically evaluates all enabled alert rules.
    /// The task runs indefinitely until the returned `JoinHandle` is aborted or
    /// the process terminates.
    ///
    /// The task uses a panic-safe wrapper to catch panics and recover gracefully,
    /// preventing a single evaluation failure from crashing the entire server.
    #[must_use]
    pub fn start(self: Arc<Self>) -> JoinHandle<()> {
        let interval = self.evaluation_interval;

        tokio::spawn(async move {
            info!(
                interval_seconds = interval.as_secs(),
                "Starting alert evaluator background task"
            );

            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                ticker.tick().await;

                // Use tokio::spawn to isolate each evaluation run
                // This allows panics to be caught at the task boundary
                let evaluator = Arc::clone(&self);
                let eval_handle = tokio::spawn(async move {
                    evaluator.evaluate_rules().await;
                });

                // Wait for the evaluation to complete, catching any panics
                match eval_handle.await {
                    Ok(()) => {
                        // Evaluation completed successfully
                    }
                    Err(e) => {
                        if e.is_panic() {
                            error!(
                                error = ?e,
                                "Alert evaluation panicked - recovering"
                            );
                        } else if e.is_cancelled() {
                            warn!("Alert evaluation task was cancelled");
                        }
                    }
                }
            }
        })
    }

    /// Evaluates all enabled rules, creates alerts for them and resolves alerts that are over.
    ///
    /// A rule has at most one open alert. While its condition is met, no further alert is
    /// created, also after the alert was acknowledged. The cooldown applies to a new alert after
    /// the last one was resolved.
    async fn evaluate_rules(&self) {
        // Also without rules, so that a new rule does not judge old requests
        let requests = self.recent_requests();

        let mut rules = self.alert_manager.get_rules();
        rules.retain(|rule| rule.enabled);
        let resolved = self.alert_manager.resolve_alerts_without_rule(&rules);
        if resolved > 0 {
            info!(count = resolved, "resolved alerts of rules that are not active anymore");
        }
        self.last_alert_times
            .write()
            .await
            .retain(|id, _| self.alert_manager.get_rule(id).is_some());

        debug!(count = rules.len(), "evaluating alert rules");
        for rule in rules {
            match self.evaluate_condition(&rule.condition, requests).await {
                Outcome::Triggered(message) => {
                    if !self.alert_manager.has_open_alert(&rule.id) &&
                        self.is_cooldown_expired(&rule.id, rule.cooldown_seconds).await
                    {
                        self.create_alert(&rule, message).await;
                    }
                }
                Outcome::Clear => {
                    let count = self.alert_manager.resolve_alerts_of_rule(&rule.id);
                    if count > 0 {
                        info!(rule_id = %rule.id, rule_name = %rule.name, "alert resolved");
                    }
                }
                Outcome::Unknown => {}
            }
        }
    }

    /// Returns the totals of the requests since this function last returned some, or `None` if
    /// there were too few.
    fn recent_requests(&self) -> Option<RequestTotals> {
        let totals = self.metrics_collector.request_totals();
        let mut window = self.window.lock();
        let recent = totals.since(window.totals);

        let is_enough = recent.requests >= MIN_REQUESTS;
        if is_enough || window.start.elapsed() >= MAX_WINDOW {
            *window = Window { start: Instant::now(), totals };
        }
        is_enough.then_some(recent)
    }

    /// Evaluates a single rule condition. `requests` are the requests since the last evaluation.
    #[allow(clippy::cast_precision_loss)]
    async fn evaluate_condition(
        &self,
        condition: &AlertCondition,
        requests: Option<RequestTotals>,
    ) -> Outcome {
        match (condition, requests) {
            (AlertCondition::HighErrorRate { threshold }, Some(recent)) => {
                let error_rate = recent.failed as f64 / recent.requests as f64;
                Outcome::new(error_rate > *threshold, || {
                    format!(
                        "High error rate detected: {:.2}% (threshold: {:.2}%)",
                        error_rate * 100.0,
                        threshold * 100.0
                    )
                })
            }
            (AlertCondition::HighLatency { threshold_ms }, Some(recent)) => {
                let latency_ms = recent.latency_ms / recent.requests;
                Outcome::new(latency_ms > *threshold_ms, || {
                    format!("High latency detected: {latency_ms}ms (threshold: {threshold_ms}ms)")
                })
            }
            (AlertCondition::CacheHitRateLow { threshold }, Some(recent)) => {
                let hit_rate = recent.cache_hits as f64 / recent.requests as f64;
                Outcome::new(hit_rate < *threshold, || {
                    format!(
                        "Low cache hit rate: {:.2}% (threshold: {:.2}%)",
                        hit_rate * 100.0,
                        threshold * 100.0
                    )
                })
            }
            (
                AlertCondition::HighErrorRate { .. } |
                AlertCondition::HighLatency { .. } |
                AlertCondition::CacheHitRateLow { .. },
                None,
            ) => Outcome::Unknown,
            (AlertCondition::AllUpstreamsDown, _) => self.evaluate_all_upstreams_down().await,
            (AlertCondition::UpstreamUnhealthy { upstream_id }, _) => {
                let upstreams = self.upstream_manager.get_all_upstreams();
                let Some(upstream) =
                    upstreams.iter().find(|upstream| *upstream.config().name == **upstream_id)
                else {
                    warn!(upstream = %upstream_id, "alert rule for an upstream that does not exist");
                    return Outcome::Clear;
                };
                match is_down(upstream).await {
                    Some(is_down) => {
                        Outcome::new(is_down, || format!("Upstream '{upstream_id}' is unhealthy"))
                    }
                    None => Outcome::Unknown,
                }
            }
        }
    }

    async fn evaluate_all_upstreams_down(&self) -> Outcome {
        let upstreams = self.upstream_manager.get_all_upstreams();
        let mut is_unknown = false;
        for upstream in upstreams.iter() {
            match is_down(upstream).await {
                Some(true) => {}
                Some(false) => return Outcome::Clear,
                None => is_unknown = true,
            }
        }
        if is_unknown {
            return Outcome::Unknown;
        }
        Outcome::new(!upstreams.is_empty(), || {
            format!("All {} upstream endpoints are unhealthy", upstreams.len())
        })
    }

    /// Checks if the cooldown period has expired for a given rule.
    async fn is_cooldown_expired(&self, rule_id: &str, cooldown_seconds: u64) -> bool {
        let last_alert_times = self.last_alert_times.read().await;

        if let Some(last_time) = last_alert_times.get(rule_id) {
            let elapsed = Utc::now().signed_duration_since(*last_time).num_seconds();

            #[allow(clippy::cast_sign_loss)]
            let elapsed_u64 = elapsed.max(0) as u64;

            elapsed_u64 >= cooldown_seconds
        } else {
            // No previous alert, cooldown is expired
            true
        }
    }

    /// Creates an alert for a rule and starts its cooldown.
    async fn create_alert(&self, rule: &AlertRule, message: String) {
        let alert_id = Uuid::new_v4().to_string();
        info!(
            alert_id = %alert_id,
            rule_id = %rule.id,
            rule_name = %rule.name,
            severity = ?rule.severity,
            message = %message,
            "alert created"
        );
        self.alert_manager.create_alert(Alert::new(
            alert_id,
            rule.id.clone(),
            rule.severity,
            message,
        ));
        self.last_alert_times.write().await.insert(rule.id.clone(), Utc::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        alerts::types::{AlertSeverity, AlertStatus},
        chain::ChainState,
        types::UpstreamConfig,
        upstream::UpstreamManagerBuilder,
    };

    fn create_test_evaluator() -> Arc<AlertEvaluator> {
        let alert_manager = Arc::new(AlertManager::new());
        let metrics_collector = Arc::new(MetricsCollector::new().expect("metrics init"));
        let chain_state = Arc::new(ChainState::new());
        let upstream_manager = Arc::new(
            UpstreamManagerBuilder::new()
                .chain_state(chain_state)
                .concurrency_limit(100)
                .build()
                .expect("upstream manager init"),
        );

        Arc::new(AlertEvaluator::new(
            alert_manager,
            metrics_collector,
            upstream_manager,
            Duration::from_secs(30),
        ))
    }

    #[tokio::test]
    async fn test_evaluator_creation() {
        let evaluator = create_test_evaluator();
        assert_eq!(evaluator.evaluation_interval, Duration::from_secs(30));
    }

    #[tokio::test]
    async fn test_cooldown_expired() {
        let evaluator = create_test_evaluator();

        // No previous alert - cooldown should be expired
        assert!(evaluator.is_cooldown_expired("rule1", 60).await);

        // Add a recent alert
        {
            let mut last_times = evaluator.last_alert_times.write().await;
            last_times.insert("rule1".to_string(), Utc::now());
        }

        // Cooldown should not be expired yet
        assert!(!evaluator.is_cooldown_expired("rule1", 60).await);

        // Add an old alert
        {
            let mut last_times = evaluator.last_alert_times.write().await;
            let old_time = Utc::now() - chrono::Duration::seconds(120);
            last_times.insert("rule2".to_string(), old_time);
        }

        // Cooldown should be expired
        assert!(evaluator.is_cooldown_expired("rule2", 60).await);
    }

    fn add_rule(evaluator: &AlertEvaluator, condition: AlertCondition, cooldown_seconds: u64) {
        assert!(evaluator.alert_manager.add_rule(AlertRule::new(
            "rule".to_string(),
            "Test Rule".to_string(),
            condition,
            AlertSeverity::Warning,
            true,
            cooldown_seconds,
        )));
    }

    fn add_upstream(evaluator: &AlertEvaluator, name: &str) -> Arc<UpstreamEndpoint> {
        add_upstream_at(evaluator, name, String::new())
    }

    /// Adds an upstream that has answered already.
    async fn add_working_upstream(
        evaluator: &AlertEvaluator,
        name: &str,
    ) -> (Arc<UpstreamEndpoint>, mockito::ServerGuard) {
        let mut server = mockito::Server::new_async().await;
        let answer = r#"{"jsonrpc":"2.0","id":1,"result":"0x5"}"#;
        server
            .mock("POST", "/")
            .with_body(answer)
            .expect_at_least(1)
            .create_async()
            .await;
        let upstream = add_upstream_at(evaluator, name, server.url());
        assert!(upstream.health_check().await);
        (upstream, server)
    }

    fn add_upstream_at(
        evaluator: &AlertEvaluator,
        name: &str,
        url: String,
    ) -> Arc<UpstreamEndpoint> {
        evaluator.upstream_manager.add_upstream(UpstreamConfig {
            url,
            name: Arc::from(name),
            circuit_breaker_threshold: 1,
            circuit_breaker_timeout_seconds: 60,
            ..UpstreamConfig::default()
        });
        let upstreams = evaluator.upstream_manager.get_all_upstreams();
        Arc::clone(upstreams.last().expect("an upstream was added"))
    }

    async fn record(evaluator: &AlertEvaluator, count: usize, success: bool, latency_ms: u64) {
        for _ in 0..count {
            evaluator
                .metrics_collector
                .record_request("eth_blockNumber", "test", success, latency_ms)
                .await;
        }
    }

    /// Runs an evaluation and returns the status of all alerts so far.
    async fn evaluate(evaluator: &AlertEvaluator) -> Vec<AlertStatus> {
        evaluator.evaluate_rules().await;
        evaluator.alert_manager.get_alerts().iter().map(|alert| alert.status).collect()
    }

    #[tokio::test]
    async fn test_error_rate_only_counts_recent_requests() {
        let evaluator = create_test_evaluator();
        add_rule(&evaluator, AlertCondition::HighErrorRate { threshold: 0.5 }, 0);

        record(&evaluator, 1000, true, 1).await;
        assert_eq!(evaluate(&evaluator).await, []);

        record(&evaluator, 10, false, 1).await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);
        let message = &evaluator.alert_manager.get_alerts()[0].message;
        assert!(message.contains("100.00%"), "{message}");

        record(&evaluator, 10, true, 1).await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Resolved]);
    }

    #[tokio::test]
    async fn test_too_few_requests_change_nothing() {
        let evaluator = create_test_evaluator();
        add_rule(&evaluator, AlertCondition::HighErrorRate { threshold: 0.5 }, 0);

        // Requests are collected until there are enough
        record(&evaluator, 6, false, 1).await;
        assert_eq!(evaluate(&evaluator).await, []);
        record(&evaluator, 6, false, 1).await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);

        record(&evaluator, 1, true, 1).await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);
    }

    #[tokio::test]
    async fn test_old_requests_are_forgotten() {
        let evaluator = create_test_evaluator();
        add_rule(&evaluator, AlertCondition::HighErrorRate { threshold: 0.5 }, 0);

        record(&evaluator, 9, false, 1).await;
        let start = Instant::now().checked_sub(MAX_WINDOW).expect("the system runs long enough");
        evaluator.window.lock().start = start;
        assert_eq!(evaluate(&evaluator).await, []);

        record(&evaluator, 9, false, 1).await;
        assert_eq!(evaluate(&evaluator).await, []);
    }

    #[tokio::test]
    async fn test_latency_only_counts_recent_requests() {
        let evaluator = create_test_evaluator();
        add_rule(&evaluator, AlertCondition::HighLatency { threshold_ms: 1000 }, 0);

        record(&evaluator, 1000, true, 10).await;
        assert_eq!(evaluate(&evaluator).await, []);
        record(&evaluator, 10, true, 2000).await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);
    }

    #[tokio::test]
    async fn test_cache_hit_rate() {
        let evaluator = create_test_evaluator();
        add_rule(&evaluator, AlertCondition::CacheHitRateLow { threshold: 0.5 }, 0);

        // Without requests there is no hit rate
        assert_eq!(evaluate(&evaluator).await, []);

        record(&evaluator, 10, true, 1).await;
        evaluator.metrics_collector.record_cache_hit("eth_blockNumber");
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);
    }

    #[tokio::test]
    async fn test_lasting_problem_has_one_alert() {
        let evaluator = create_test_evaluator();
        let (upstream, _server) = add_working_upstream(&evaluator, "alchemy").await;
        add_rule(&evaluator, AlertCondition::AllUpstreamsDown, 0);

        upstream.circuit_breaker().on_failure().await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);

        let id = evaluator.alert_manager.get_alerts()[0].id.clone();
        assert!(evaluator.alert_manager.acknowledge_alert(&id));
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Acknowledged]);

        upstream.circuit_breaker().on_success().await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Resolved]);

        upstream.circuit_breaker().on_failure().await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Resolved, AlertStatus::Active]);
    }

    #[tokio::test]
    async fn test_cooldown_applies_after_recovery() {
        let evaluator = create_test_evaluator();
        let (upstream, _server) = add_working_upstream(&evaluator, "alchemy").await;
        let condition = AlertCondition::UpstreamUnhealthy { upstream_id: "alchemy".to_string() };
        add_rule(&evaluator, condition, 300);

        upstream.circuit_breaker().on_failure().await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);
        upstream.circuit_breaker().on_success().await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Resolved]);
        upstream.circuit_breaker().on_failure().await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Resolved]);
    }

    #[tokio::test]
    async fn test_outage_with_a_half_open_circuit_breaker() {
        let evaluator = create_test_evaluator();
        evaluator.upstream_manager.add_upstream(UpstreamConfig {
            url: "http://127.0.0.1:1".to_string(),
            name: Arc::from("alchemy"),
            circuit_breaker_threshold: 1,
            circuit_breaker_timeout_seconds: 0,
            ..UpstreamConfig::default()
        });
        add_rule(&evaluator, AlertCondition::AllUpstreamsDown, 0);

        let upstream = Arc::clone(&evaluator.upstream_manager.get_all_upstreams()[0]);
        assert!(!upstream.health_check().await);
        assert!(upstream.circuit_breaker().can_execute().await);
        assert_eq!(upstream.get_circuit_breaker_state().await, CircuitBreakerState::HalfOpen);
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);
    }

    #[tokio::test]
    async fn test_one_working_upstream_is_enough() {
        let evaluator = create_test_evaluator();
        add_upstream(&evaluator, "alchemy").circuit_breaker().on_failure().await;
        add_upstream(&evaluator, "infura");
        add_rule(&evaluator, AlertCondition::AllUpstreamsDown, 0);

        assert_eq!(evaluate(&evaluator).await, []);
    }

    #[tokio::test]
    async fn test_alerts_end_with_their_rule() {
        let evaluator = create_test_evaluator();
        add_upstream(&evaluator, "alchemy").circuit_breaker().on_failure().await;
        add_rule(&evaluator, AlertCondition::AllUpstreamsDown, 0);
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);

        // A disabled rule is not evaluated, so nobody would resolve its alert
        assert_eq!(evaluator.alert_manager.toggle_rule("rule"), Some(false));
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Resolved]);

        assert_eq!(evaluator.alert_manager.toggle_rule("rule"), Some(true));
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Resolved, AlertStatus::Active]);
        assert!(evaluator.alert_manager.remove_rule("rule"));
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Resolved, AlertStatus::Resolved]);
        assert!(evaluator.last_alert_times.read().await.is_empty());
    }

    #[tokio::test]
    async fn test_a_new_upstream_does_not_end_an_outage() {
        let evaluator = create_test_evaluator();
        add_upstream(&evaluator, "alchemy").circuit_breaker().on_failure().await;
        add_rule(&evaluator, AlertCondition::AllUpstreamsDown, 0);
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);

        // It is not known yet if it works
        let new = add_upstream(&evaluator, "infura");
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);
        new.wait_for_health_check().await;
        assert_eq!(evaluate(&evaluator).await, [AlertStatus::Active]);
    }
}
