//! Checks how the admin API manages upstreams, and that they are still there after a restart.

use super::{
    access::{Servers, TOKEN},
    *,
};
use axum::{http::Method, response::IntoResponse};
use prism_core::{types::UpstreamConfig, upstream::CircuitBreakerState};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};

const AUTH: (&str, &str) = ("X-Admin-Token", TOKEN);
const UPSTREAMS: &str = "/admin/upstreams";

/// Starts the servers with the configured upstream `alchemy`.
async fn start(url: &str) -> Servers {
    let servers = Servers::start(false, Some(TOKEN)).await;
    servers.engine.get_upstream_manager().add_upstream(UpstreamConfig {
        name: Arc::from("alchemy"),
        url: url.to_string(),
        ..UpstreamConfig::default()
    });
    servers
}

fn upstream(name: &str) -> Value {
    json!({"name": name, "url": "http://127.0.0.1:1", "weight": 1, "chainId": 1})
}

async fn request(
    servers: &Servers,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    servers.admin(method, &format!("{UPSTREAMS}{path}"), AUTH, body).await
}

async fn create(servers: &Servers, name: &str) -> String {
    let (status, created) = request(servers, Method::POST, "", Some(&upstream(name))).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    created["id"].as_str().expect("upstreams have an ID").to_string()
}

/// Returns the ID, the name and the weight of every upstream, and whether it is enabled.
async fn list(servers: &Servers) -> Vec<(String, String, u64, bool)> {
    let (status, body) = request(servers, Method::GET, "", None).await;
    assert_eq!(status, StatusCode::OK);
    body.as_array()
        .expect("a list")
        .iter()
        .map(|u| {
            let text = |key: &str| u[key].as_str().expect("text").to_string();
            let weight = u["weight"].as_u64().expect("a number");
            (text("id"), text("name"), weight, u["enabled"].as_bool().expect("a boolean"))
        })
        .collect()
}

/// Starts a provider that answers every request with `0x1`, and returns its URL.
async fn working_provider() -> String {
    let provider = Router::new().route(
        "/",
        post(|| async { json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"}).to_string() }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("free port");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move { axum::serve(listener, provider).await });
    url
}

/// An engine that stores upstreams and alert rules in this directory.
fn engine_with_storage(directory: &std::path::Path) -> Arc<ProxyEngine> {
    let chain_state = Arc::new(ChainState::new());
    let cache = CacheManager::new(&CacheManagerConfig::default(), chain_state.clone());
    let upstreams = prism_core::upstream::UpstreamManagerBuilder::new()
        .chain_state(chain_state)
        .dynamic_storage_path(directory.join("upstreams.json"))
        .build();
    let alerts = prism_core::alerts::AlertManager::with_rules_file(directory.join("rules.json"));
    Arc::new(ProxyEngine::new(
        Arc::new(cache.expect("valid cache config")),
        Arc::new(upstreams.expect("valid upstream config")),
        Arc::new(MetricsCollector::new().expect("valid metrics config")),
        Arc::new(alerts.expect("there is no file yet")),
    ))
}

/// Names of the upstreams that can get requests.
fn active(servers: &Servers) -> Vec<String> {
    let upstreams = servers.engine.get_upstream_manager().get_all_upstreams();
    upstreams.iter().map(|u| u.config().name.to_string()).collect()
}

#[tokio::test]
async fn ids_from_the_list_work_for_every_route() {
    let servers = start("http://127.0.0.1:1").await;
    let first = create(&servers, "first").await;
    let second = create(&servers, "second").await;
    let ids: Vec<_> = list(&servers).await.into_iter().map(|(id, ..)| id).collect();
    assert_eq!(ids, ["alchemy", &first, &second]);

    for id in &ids {
        for route in
            ["", "/metrics", "/health-history", "/latency-distribution", "/request-distribution"]
        {
            let (status, body) =
                request(&servers, Method::GET, &format!("/{id}{route}"), None).await;
            assert_eq!(status, StatusCode::OK, "{id}{route}: {body}");
        }
    }
    let (_, checks) = request(&servers, Method::POST, "/health-check", None).await;
    assert_eq!(checks["results"][1]["upstreamId"], first);

    // The ID still means the same upstream after another one is gone
    let (status, _) = request(&servers, Method::DELETE, &format!("/{first}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let path = format!("/{second}/weight");
    let (status, _) = request(&servers, Method::PUT, &path, Some(&json!({"weight": 7}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        list(&servers).await,
        [
            ("alchemy".to_string(), "alchemy".to_string(), 1, true),
            (second.clone(), "second".to_string(), 7, true)
        ]
    );

    // Positions in the list were used as IDs before
    for id in ["0", &first] {
        let (status, _) = request(&servers, Method::GET, &format!("/{id}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
    }
}

#[tokio::test]
async fn masked_urls_do_not_replace_the_real_ones() {
    const URL: &str = "http://127.0.0.1:1/v3/0123456789abcdef0123456789abcdef";
    let servers = start("http://127.0.0.1:1").await;
    let mut new = upstream("added");
    new["url"] = json!(URL);
    let (_, created) = request(&servers, Method::POST, "", Some(&new)).await;
    let path = format!("/{}", created["id"].as_str().expect("upstreams have an ID"));
    let urls = || {
        let manager = servers.engine.get_upstream_manager();
        let stored = manager.get_dynamic_registry().get_by_name("added").expect("still there");
        let used = manager.get_all_upstreams()[1].config().url.clone();
        (stored.url, used)
    };

    // What the API returned can be sent back with another weight
    let (_, mut current) = request(&servers, Method::GET, &path, None).await;
    assert_ne!(current["url"], URL);
    current["weight"] = json!(5);
    let (status, changed) = request(&servers, Method::PUT, &path, Some(&current)).await;
    assert_eq!((status, &changed["weight"]), (StatusCode::OK, &json!(5)), "{changed}");
    assert_eq!(urls(), (URL.to_string(), URL.to_string()));

    for masked in ["http://127.0.0.1:1/v3/aaaa...bbbb", "http://127.0.0.1:1/***"] {
        let change = json!({"url": masked});
        let (status, _) = request(&servers, Method::PUT, &path, Some(&change)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{masked}");
        let mut other = upstream("other");
        other["url"] = json!(masked);
        let (status, _) = request(&servers, Method::POST, "", Some(&other)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{masked}");
    }
    assert_eq!(urls(), (URL.to_string(), URL.to_string()));

    let change = json!({"url": "http://127.0.0.1:2/v3/new"});
    let (status, _) = request(&servers, Method::PUT, &path, Some(&change)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(urls().0, "http://127.0.0.1:2/v3/new");
}

#[tokio::test]
async fn websocket_url_can_be_changed_and_belongs_to_the_url() {
    const WS: &str = "ws://127.0.0.1:1/v3/0123456789abcdef0123456789abcdef";
    let servers = start("http://127.0.0.1:1").await;
    let mut new = upstream("added");
    new["wsUrl"] = json!(WS);
    let (_, created) = request(&servers, Method::POST, "", Some(&new)).await;
    let path = format!("/{}", created["id"].as_str().expect("upstreams have an ID"));
    let used = || {
        let upstreams = servers.engine.get_upstream_manager().get_all_upstreams();
        upstreams[1].config().ws_url.clone()
    };
    let (_, shown) = request(&servers, Method::GET, &path, None).await;
    let masked = shown["wsUrl"].as_str().expect("the WebSocket URL is shown");
    assert_eq!(masked, "ws://127.0.0.1:1/v3/0123...cdef");

    let other = "ws://127.0.0.1:2/";
    for (change, expected) in [
        (json!({"weight": 3}), Some(WS)),
        // What the API returned can be sent back, also with a new URL
        (json!({"url": "http://127.0.0.1:2/", "wsUrl": masked}), Some(WS)),
        (json!({"wsUrl": other}), Some(other)),
        (json!({"url": "http://127.0.0.1:2/"}), Some(other)),
        (json!({"url": "http://127.0.0.1:3/"}), None),
        (json!({"url": "http://127.0.0.1:4/", "wsUrl": other}), Some(other)),
        (json!({"wsUrl": null}), None),
    ] {
        let (status, body) = request(&servers, Method::PUT, &path, Some(&change)).await;
        assert_eq!(status, StatusCode::OK, "{change}: {body}");
        assert_eq!(used().as_deref(), expected, "{change}");
    }
    for invalid in ["http://127.0.0.1:2/", "ws://127.0.0.1/***", ""] {
        let change = json!({"wsUrl": invalid});
        let (status, _) = request(&servers, Method::PUT, &path, Some(&change)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    }
}

#[tokio::test]
async fn reset_of_the_circuit_breaker_says_whether_the_upstream_works() {
    let servers = start("http://127.0.0.1:1").await;
    let path = "/alchemy/circuit-breaker/reset";
    let (status, body) = request(&servers, Method::PUT, path, None).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"success": true, "healthy": false})));
}

#[tokio::test]
async fn config_export_has_the_current_weights() {
    let mut config = create_test_config_no_auth();
    config.upstreams.providers[0].weight = 1;
    let provider = config.to_legacy_upstreams().remove(0);
    let path = format!("/admin/upstreams/{}/weight", provider.name);
    let servers = Servers::start_with(&config).await;
    servers.engine.get_upstream_manager().add_upstream(provider);

    let none = super::access::NO_HEADER;
    let (status, _) = servers.admin(Method::PUT, &path, none, Some(&json!({"weight": 7}))).await;
    assert_eq!(status, StatusCode::OK);
    let (_, export) =
        servers.admin(Method::GET, "/admin/config/export?format=json", none, None).await;
    assert_eq!(export["upstreams"]["providers"][0]["weight"], 7);
}

#[tokio::test]
async fn configured_upstreams_cannot_be_replaced_or_deleted() {
    let servers = start("http://127.0.0.1:1").await;
    let id = create(&servers, "added").await;
    let rename = json!({"name": "alchemy"});

    for (method, path, body, expected) in [
        (Method::POST, "", Some(&upstream("alchemy")), StatusCode::CONFLICT),
        (Method::POST, "", Some(&upstream("added")), StatusCode::CONFLICT),
        (Method::PUT, &*format!("/{id}"), Some(&rename), StatusCode::CONFLICT),
        (Method::PUT, "/alchemy", Some(&json!({"enabled": false})), StatusCode::FORBIDDEN),
        (Method::DELETE, "/alchemy", None, StatusCode::FORBIDDEN),
        (Method::DELETE, "/unknown", None, StatusCode::NOT_FOUND),
    ] {
        let (status, body) = request(&servers, method.clone(), path, body).await;
        assert_eq!(status, expected, "{method} {path}: {body}");
    }
    assert_eq!(active(&servers), ["alchemy", "added"]);

    let (status, _) = request(&servers, Method::DELETE, &format!("/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(active(&servers), ["alchemy"]);
}

#[tokio::test]
async fn disabled_upstreams_get_no_requests_and_can_be_enabled_again() {
    let servers = start("http://127.0.0.1:1").await;
    let id = create(&servers, "added").await;
    let path = format!("/{id}");

    let (status, changed) =
        request(&servers, Method::PUT, &path, Some(&json!({"enabled": false}))).await;
    assert_eq!((status, &changed["enabled"]), (StatusCode::OK, &json!(false)));
    assert_eq!(active(&servers), ["alchemy"]);
    assert_eq!(list(&servers).await[1], (id.clone(), "added".to_string(), 1, false));
    assert_eq!(request(&servers, Method::GET, &path, None).await.1["enabled"], false);

    let (status, _) = request(&servers, Method::POST, &format!("{path}/health-check"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = request(&servers, Method::POST, "", Some(&upstream("added"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "the name is still in use");

    let change = json!({"enabled": true, "weight": 3});
    let (status, _) = request(&servers, Method::PUT, &path, Some(&change)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(active(&servers), ["alchemy", "added"]);
    assert_eq!(list(&servers).await[1], (id, "added".to_string(), 3, true));
}

#[tokio::test]
async fn a_new_weight_does_not_reset_the_circuit_breaker() {
    let servers = start("http://127.0.0.1:1").await;
    let id = create(&servers, "added").await;

    for name in ["alchemy", "added"] {
        let upstreams = servers.engine.get_upstream_manager().get_all_upstreams();
        let upstream = upstreams.iter().find(|u| *u.config().name == *name).expect("exists");
        for _ in 0..10 {
            upstream.circuit_breaker().on_failure().await;
        }
        let id = if name == "added" { id.as_str() } else { name };
        let weight = json!({"weight": 9});

        let (status, _) =
            request(&servers, Method::PUT, &format!("/{id}/weight"), Some(&weight)).await;
        assert_eq!(status, StatusCode::OK);

        let (_, body) = request(&servers, Method::GET, &format!("/{id}"), None).await;
        assert_eq!((&body["weight"], &body["circuitBreakerState"]), (&json!(9), &json!("open")));
    }

    // Other changes keep the new weight
    let (_, changed) =
        request(&servers, Method::PUT, &format!("/{id}"), Some(&json!({"name": "new"}))).await;
    assert_eq!(changed["weight"], 9);
}

#[tokio::test]
async fn a_reset_brings_a_recovered_upstream_back_at_once() {
    let is_down = Arc::new(AtomicBool::new(true));
    let state = Arc::clone(&is_down);
    let provider = Router::new().route(
        "/",
        post(move || async move {
            if state.load(Ordering::SeqCst) {
                return (StatusCode::INTERNAL_SERVER_ERROR, String::new());
            }
            (StatusCode::OK, json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"}).to_string())
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("free port");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move { axum::serve(listener, provider).await });

    let servers = start(&url).await;
    let upstream = Arc::clone(&servers.engine.get_upstream_manager().get_all_upstreams()[0]);
    while upstream.get_circuit_breaker_state().await != CircuitBreakerState::Open {
        upstream.health_check().await;
    }
    upstream.health_check().await;
    assert!(!upstream.get_health().await.is_healthy);

    is_down.store(false, Ordering::SeqCst);
    let (status, _) = request(&servers, Method::PUT, "/alchemy/circuit-breaker/reset", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(upstream.is_healthy().await);
}

#[tokio::test]
async fn calls_are_shown_next_to_the_requests() {
    let url = working_provider().await;
    let servers = start("http://127.0.0.1:1").await;
    let mut added = upstream("added");
    added["url"] = json!(url);
    let (_, created) = request(&servers, Method::POST, "", Some(&added)).await;
    let path = format!("/{}", created["id"].as_str().expect("upstreams have an ID"));

    let upstreams = servers.engine.get_upstream_manager().get_all_upstreams();
    let call = prism_core::types::JsonRpcRequest::new("eth_chainId", None, json!(1));
    upstreams[1].send_request(&call).await.expect("an answer");
    // Asks for the latest and for the finalized block, as the first check of a new upstream did
    assert!(upstreams[1].health_check().await);
    servers
        .engine
        .get_metrics_collector()
        .record_request("eth_chainId", "added", true, 5)
        .await;

    let kpis = || async {
        let (_, kpis) = servers.admin(Method::GET, "/admin/metrics/kpis", AUTH, None).await;
        let value = |id: &str| {
            let kpi = kpis.as_array().expect("a list").iter().find(|kpi| kpi["id"] == id);
            kpi.expect("exists")["value"].as_u64().expect("a number")
        };
        [
            value("total-requests"),
            value("upstream-calls"),
            value("upstream-calls-client"),
            value("upstream-calls-internal"),
        ]
    };
    assert_eq!(kpis().await, [1, 5, 1, 4]);

    let (_, list) = request(&servers, Method::GET, "", None).await;
    assert_eq!(list[0]["calls"], json!({"client": 0, "internal": 0}));
    assert_eq!(list[1]["calls"], json!({"client": 1, "internal": 4}));

    // A changed or disabled upstream keeps its calls, and a deleted one still counts in the total
    let change = json!({"weight": 3, "enabled": false});
    let (_, changed) = request(&servers, Method::PUT, &path, Some(&change)).await;
    assert_eq!(changed["enabled"], false);
    let (_, disabled) = request(&servers, Method::GET, &path, None).await;
    assert_eq!(disabled["calls"], json!({"client": 1, "internal": 4}));
    let (status, _) = request(&servers, Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(kpis().await, [1, 5, 1, 4]);
}

#[tokio::test]
async fn the_total_of_requests_is_complete_under_load() {
    let servers = start("http://127.0.0.1:1").await;
    let metrics = servers.engine.get_metrics_collector();
    metrics.record_request("eth_chainId", "alchemy", true, 5).await;
    let blocked = metrics.block_summary().await;
    metrics.record_request("eth_chainId", "alchemy", true, 5).await;
    drop(blocked);
    assert_eq!(metrics.get_metrics_summary().await.total_requests, 2);

    let (_, kpis) = servers.admin(Method::GET, "/admin/metrics/kpis", AUTH, None).await;
    let total = kpis
        .as_array()
        .expect("a list")
        .iter()
        .find(|kpi| kpi["id"] == "total-requests");
    assert_eq!(total.expect("exists")["value"], 2);

    let path = "/admin/metrics/request-volume";
    let (_, volume) = servers.admin(Method::GET, path, AUTH, None).await;
    assert_eq!(volume["data"][0]["value"], 2.0);
}

#[tokio::test]
async fn added_upstreams_are_restored_after_a_restart() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let file = directory.path().join("dynamic_upstreams.json");
    let mut config = create_test_config_no_auth();
    config.admin.dynamic_upstreams_file = file.display().to_string();
    config.upstreams.providers.truncate(1);
    config.upstreams.providers[0].name = "alchemy".to_string();

    let names = |services: &CoreServices| -> Vec<String> {
        let upstreams = services.upstream_manager.get_all_upstreams();
        upstreams.iter().map(|u| u.config().name.to_string()).collect()
    };
    let new = |name: &str| prism_core::upstream::CreateUpstreamRequest {
        name: name.to_string(),
        url: "http://127.0.0.1:1/key".to_string(),
        ws_url: None,
        weight: 1,
        chain_id: 1,
        timeout_seconds: 30,
    };
    let (shutdown_tx, _) = broadcast::channel(1);

    let services = init_core_services(&config, &shutdown_tx).expect("start");
    let manager = &services.upstream_manager;
    assert!(manager.add_dynamic_upstream(new("alchemy")).is_err());
    for name in ["kept", "disabled", "moved"] {
        manager.add_dynamic_upstream(new(name)).expect("can be added");
    }
    manager.set_weight("kept", 5).expect("exists");
    let id = manager.get_dynamic_registry().get_by_name("disabled").expect("exists").id;
    let disable =
        prism_core::upstream::UpdateUpstreamRequest { enabled: Some(false), ..Default::default() };
    manager.update_dynamic_upstream(&id, &disable).expect("can be disabled");

    // One was moved to the configuration file in the meantime
    let mut moved = config.upstreams.providers[0].clone();
    moved.name = "moved".to_string();
    config.upstreams.providers.push(moved);
    let services = init_core_services(&config, &shutdown_tx).expect("restart");
    assert_eq!(names(&services), ["alchemy", "moved", "kept"]);
    let manager = &services.upstream_manager;
    assert_eq!(manager.get_all_upstreams()[2].weight(), 5);
    let stored: Vec<_> = manager.list_dynamic_upstreams().into_iter().map(|u| u.name).collect();
    assert_eq!(stored, ["kept", "disabled"]);

    // One of another chain can be stored, but not used
    let id = &manager.get_dynamic_registry().get_by_name("disabled").expect("exists").id;
    let stored = std::fs::read_to_string(&file).expect("file exists");
    let mut stored: Value = serde_json::from_str(&stored).expect("JSON");
    let find_disabled = |value: &mut Value| {
        let items = value.as_array_mut().map(|items| items.iter_mut());
        let mut items = items.into_iter().flatten();
        items.find(|item| item["id"] == **id).map(|item| item["chain_id"] = 137.into())
    };
    let found = match &mut stored {
        Value::Object(fields) => fields.values_mut().find_map(find_disabled),
        list => find_disabled(list),
    };
    found.expect("the file contains the upstream");
    std::fs::write(&file, stored.to_string()).expect("file can be written");
    let other = init_core_services(&config, &shutdown_tx).expect("restart").upstream_manager;
    let enable =
        prism_core::upstream::UpdateUpstreamRequest { enabled: Some(true), ..Default::default() };
    let error = other.update_dynamic_upstream(id, &enable).unwrap_err().to_string();
    assert!(error.contains("same chain ID"), "{error}");
    assert_eq!(other.get_all_upstreams().len(), 3);
    let rename = prism_core::upstream::UpdateUpstreamRequest {
        name: Some("renamed".into()),
        ..Default::default()
    };
    assert!(other.update_dynamic_upstream(id, &rename).is_ok());

    std::fs::write(&file, "not JSON").expect("file can be written");
    let error = init_core_services(&config, &shutdown_tx).err().expect("file is invalid");
    assert!(error.to_string().contains("dynamic_upstreams.json"), "{error}");

    config.admin.dynamic_upstreams_file = String::new();
    let services = init_core_services(&config, &shutdown_tx).expect("start without a file");
    assert_eq!(names(&services), ["alchemy", "moved"]);
    assert!(services.cache_manager.is_enabled());

    config.cache.enabled = false;
    let services = init_core_services(&config, &shutdown_tx).expect("start without a cache");
    assert!(!services.cache_manager.is_enabled());
}

#[tokio::test]
async fn alert_rules_are_restored_after_a_restart() {
    use prism_core::alerts::{AlertCondition, AlertRule, AlertSeverity};

    let directory = tempfile::tempdir().expect("temporary directory");
    let file = directory.path().join("alert_rules.json");
    let mut config = create_test_config_no_auth();
    config.admin.dynamic_upstreams_file = String::new();
    config.admin.alert_rules_file = file.display().to_string();
    let (shutdown_tx, _) = broadcast::channel(1);
    let rule = AlertRule::new(
        "id".to_string(),
        "All down".to_string(),
        AlertCondition::AllUpstreamsDown,
        AlertSeverity::Critical,
        true,
        300,
    );

    let services = init_core_services(&config, &shutdown_tx).expect("start");
    assert!(services.proxy_engine.get_alert_manager().add_rule(rule));

    let services = init_core_services(&config, &shutdown_tx).expect("restart");
    let rules = services.proxy_engine.get_alert_manager().get_rules();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "All down");

    std::fs::write(&file, "not JSON").expect("file can be written");
    let error = init_core_services(&config, &shutdown_tx).err().expect("file is invalid");
    assert!(error.to_string().contains("alert_rules.json"), "{error}");

    config.admin.alert_rules_file = String::new();
    let services = init_core_services(&config, &shutdown_tx).expect("start without a file");
    assert!(services.proxy_engine.get_alert_manager().get_rules().is_empty());
}

#[tokio::test]
async fn persisting_cannot_overwrite_other_files() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let victim = directory.path().join("config.toml");
    std::fs::write(&victim, "content").expect("file can be written");
    let servers = start("http://127.0.0.1:1").await;

    let body = json!({"path": victim.display().to_string()});
    let (status, _) = servers.admin(Method::POST, "/admin/config/persist", AUTH, Some(&body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read_to_string(&victim).expect("still there"), "content");
}

#[tokio::test]
async fn system_info_matches_the_server() {
    let servers = start("http://127.0.0.1:1").await;
    let (_, info) = servers.admin(Method::GET, "/admin/system/info", AUTH, None).await;
    assert_eq!(info["capabilities"]["maxBatchSize"], router::MAX_BATCH_ITEMS);
    assert_eq!(info["capabilities"]["supportsWebSocket"], false);
}

#[tokio::test]
async fn a_new_upstream_is_checked_at_once() {
    let servers = Servers::start(false, Some(TOKEN)).await;
    let id = create(&servers, "added").await;
    let path = format!("/{id}");
    let is_down = || async {
        let (_, upstream) = request(&servers, Method::GET, &path, None).await;
        assert_eq!(upstream["status"], "unhealthy");
        let health = server::router::handle_health(axum::extract::State(servers.engine.clone()));
        let status = health.await.into_response().status();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    };
    is_down().await;

    for change in [
        json!({"name": "renamed"}),
        json!({"url": "http://127.0.0.1:2"}),
        json!({"enabled": false}),
        json!({"enabled": true}),
    ] {
        let (status, answer) = request(&servers, Method::PUT, &path, Some(&change)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        is_down().await;
    }

    // One that works gets requests again right after it has the right URL
    let url = working_provider().await;
    let (status, _) = request(&servers, Method::PUT, &path, Some(&json!({"url": url}))).await;
    assert_eq!(status, StatusCode::OK);
    let (_, upstream) = request(&servers, Method::GET, &path, None).await;
    assert_eq!(upstream["status"], "healthy");
}

#[tokio::test]
async fn a_pause_is_not_shown_as_healthy() {
    let servers = start("http://127.0.0.1:1").await;
    let upstream = Arc::clone(&servers.engine.get_upstream_manager().get_all_upstreams()[0]);
    for _ in 0..upstream.config().circuit_breaker_threshold {
        upstream.circuit_breaker().on_failure().await;
    }
    let (_, upstream) = request(&servers, Method::GET, "/alchemy", None).await;
    assert_eq!(upstream["status"], "degraded");
    assert_eq!(upstream["circuitBreakerState"], "open");
}

#[tokio::test]
async fn changes_that_cannot_be_stored_are_reported() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let blocked = directory.path().join("blocked");
    let mut servers = Servers::start(false, Some(TOKEN)).await;
    servers.engine = engine_with_storage(&blocked);
    std::fs::write(&blocked, "").expect("file can be written");
    servers.admin = admin::create_admin_router(admin::AdminState::new(
        Arc::clone(&servers.engine),
        Arc::new({
            let mut config = create_test_config_no_auth();
            config.admin.admin_token = Some(TOKEN.to_string());
            config
        }),
        Arc::new(ChainState::new()),
        None,
        None,
        Arc::new(server::admin::logging::LogBuffer::new(10)),
    ))
    .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1))));

    let (status, added) = request(&servers, Method::POST, "", Some(&upstream("added"))).await;
    assert_eq!((status, &added["unsavedChanges"]), (StatusCode::OK, &json!(true)), "{added}");
    let path = format!("/{}", added["id"].as_str().expect("upstreams have an ID"));
    let rule = json!({
        "name": "test",
        "condition": {"type": "all_upstreams_down"},
        "severity": "warning",
        "enabled": true,
        "cooldownSeconds": 60
    });
    let rules = "/admin/alerts/rules";
    let (_, rule) = servers.admin(Method::POST, rules, AUTH, Some(&rule)).await;
    assert_eq!((&rule["name"], &rule["unsavedChanges"]), (&json!("test"), &json!(true)));
    let (_, changed) = request(&servers, Method::PUT, &path, Some(&json!({"weight": 2}))).await;
    assert_eq!(changed["unsavedChanges"], true);

    // Nothing is lost if it works later
    std::fs::remove_file(&blocked).expect("file can be removed");
    let weight = format!("{path}/weight");
    let (_, changed) = request(&servers, Method::PUT, &weight, Some(&json!({"weight": 3}))).await;
    assert_eq!(changed, json!({"success": true, "unsavedChanges": false}));

    std::fs::remove_dir_all(&blocked).expect("directory can be removed");
    std::fs::write(&blocked, "").expect("file can be written");
    let (_, deleted) = request(&servers, Method::DELETE, &path, None).await;
    assert_eq!(deleted, json!({"success": true, "unsavedChanges": true}));
    assert!(active(&servers).is_empty(), "it is not used anymore in any case");
}
