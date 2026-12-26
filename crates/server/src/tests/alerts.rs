//! Checks how the admin API manages alerts and alert rules.

use super::{
    access::{Servers, TOKEN},
    *,
};
use axum::http::Method;
use prism_core::{
    alerts::{Alert, AlertSeverity},
    types::UpstreamConfig,
    upstream::CreateUpstreamRequest,
};
use serde_json::{json, Value};
use server::admin::{
    logging::{LogBuffer, LogBufferLayer},
    types::LogQueryParams,
};
use tracing_subscriber::layer::SubscriberExt;

const AUTH: (&str, &str) = ("X-Admin-Token", TOKEN);
const RULES: &str = "/admin/alerts/rules";

async fn start() -> Servers {
    let servers = Servers::start(false, Some(TOKEN)).await;
    for name in ["alchemy", "infura"] {
        servers
            .engine
            .get_upstream_manager()
            .add_upstream(UpstreamConfig { name: Arc::from(name), ..UpstreamConfig::default() });
    }
    servers
}

fn rule(condition: &Value) -> Value {
    json!({
        "name": "test",
        "condition": condition,
        "severity": "warning",
        "enabled": true,
        "cooldownSeconds": 60
    })
}

fn unhealthy(upstream: &str) -> Value {
    json!({"type": "upstream_unhealthy", "upstream_id": upstream})
}

#[tokio::test]
async fn rules_store_the_name_of_an_upstream() {
    let servers = start().await;
    let added = servers
        .engine
        .get_upstream_manager()
        .add_dynamic_upstream(CreateUpstreamRequest {
            name: "added".to_string(),
            url: "http://127.0.0.1:1".to_string(),
            ws_url: None,
            weight: 1,
            chain_id: 1,
            timeout_seconds: 30,
        })
        .expect("can be added");
    for (id, name) in [("infura", "infura"), (added.id.as_str(), "added")] {
        let (status, created) =
            servers.admin(Method::POST, RULES, AUTH, Some(&rule(&unhealthy(id)))).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        assert_eq!(created["condition"], unhealthy(name));
    }

    let (path, new_name) = (format!("/admin/upstreams/{}", added.id), json!({"name": "renamed"}));
    let (status, _) = servers.admin(Method::PUT, &path, AUTH, Some(&new_name)).await;
    assert_eq!(status, StatusCode::OK);
    let (_, rules) = servers.admin(Method::GET, RULES, AUTH, None).await;
    let conditions: Vec<_> = rules
        .as_array()
        .expect("a list")
        .iter()
        .map(|rule| &rule["condition"])
        .collect();
    assert_eq!(conditions, [&unhealthy("infura"), &unhealthy("renamed")]);
}

#[tokio::test]
async fn rules_that_cannot_work_are_rejected() {
    let servers = start().await;
    for condition in [
        unhealthy("typo"),
        unhealthy("0"),
        json!({"type": "high_error_rate", "threshold": 50.0}),
        json!({"type": "cache_hit_rate_low", "threshold": -0.1}),
    ] {
        let (status, body) =
            servers.admin(Method::POST, RULES, AUTH, Some(&rule(&condition))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{condition}: {body}");
    }
}

#[tokio::test]
async fn a_rule_can_be_sent_back_to_change_it() {
    let servers = start().await;
    let (_, mut created) = servers
        .admin(Method::POST, RULES, AUTH, Some(&rule(&unhealthy("alchemy"))))
        .await;
    let path = format!("{RULES}/{}", created["id"].as_str().expect("rules have an ID"));

    // This also works if the upstream is gone
    servers.engine.get_upstream_manager().remove_upstream("alchemy");
    created["enabled"] = json!(false);
    let (status, updated) = servers.admin(Method::PUT, &path, AUTH, Some(&created)).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated, created);

    let changed = rule(&unhealthy("typo"));
    let (status, _) = servers.admin(Method::PUT, &path, AUTH, Some(&changed)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = servers.admin(Method::PUT, &format!("{RULES}/x"), AUTH, Some(&changed)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bulk_changes_are_in_the_audit_log() {
    let servers = start().await;
    let log = Arc::new(LogBuffer::new(100));
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(LogBufferLayer::new(Arc::clone(&log))),
    );
    let alert = Alert::new("alert-1".into(), "rule".into(), AlertSeverity::Info, "message".into());
    servers.engine.get_alert_manager().create_alert(alert);

    let ids = json!({"ids": ["alert-1", "unknown"]});
    for (action, operation) in [("resolve", "Update"), ("dismiss", "Delete")] {
        let path = format!("/admin/alerts/bulk-{action}");
        let (status, _) = servers.admin(Method::POST, &path, AUTH, Some(&ids)).await;
        assert_eq!(status, StatusCode::OK);

        let query: LogQueryParams =
            serde_json::from_value(json!({"target": "audit"})).expect("valid query");
        let entries = log.query(&query);
        let fields: Vec<_> = entries
            .entries
            .iter()
            .map(|entry| entry.fields.to_string())
            .filter(|fields| fields.contains(operation))
            .collect();
        assert_eq!(fields.len(), 1, "only alerts that existed: {fields:?}");
        assert!(fields[0].contains("alert-1") && fields[0].contains("127.0.0.1"), "{fields:?}");
    }
}

#[tokio::test]
async fn logs_are_not_returned_for_invalid_timestamps() {
    let servers = start().await;
    for (path, status) in [
        ("/admin/logs?from=2099-01-01T00:00:00%2B00:00", StatusCode::OK),
        // The plus sign means a space
        ("/admin/logs?from=2099-01-01T00:00:00+00:00", StatusCode::BAD_REQUEST),
        ("/admin/logs/export?to=2099-01-01", StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(servers.admin(Method::GET, path, AUTH, None).await.0, status, "{path}");
    }
}
