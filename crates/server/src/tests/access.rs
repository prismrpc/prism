//! Checks which requests the RPC and the admin server accept.

use super::*;
use axum::{extract::connect_info::MockConnectInfo, http::Method, response::Response};
use prism_core::auth::{api_key::ApiKey, repository::ApiKeyRepository, ApiKeyScope};
use serde_json::{json, Value};

pub(super) const TOKEN: &str = "a-token-only-for-tests";

/// The RPC and the admin server with a shared API key service, as `main` sets them up.
pub(super) struct Servers {
    pub(super) engine: Arc<ProxyEngine>,
    repo: Option<Arc<SqliteRepository>>,
    rpc: Router,
    pub(super) admin: Router,
}

impl Servers {
    pub(super) async fn start(auth_enabled: bool, admin_token: Option<&str>) -> Self {
        let mut config = if auth_enabled {
            create_test_config_with_auth()
        } else {
            create_test_config_no_auth()
        };
        config.admin.admin_token = admin_token.map(String::from);
        Self::start_with(&config).await
    }

    pub(super) async fn start_with(config: &AppConfig) -> Self {
        let engine = create_test_proxy_engine();
        let keys = open_api_keys(config).await.expect("database can be created");
        let (repo, auth) = keys.unzip();
        let rpc = create_app_with_security(&engine, config, auth.clone());
        let admin = admin::create_admin_router(admin::AdminState::new(
            Arc::clone(&engine),
            Arc::new(config.clone()),
            Arc::new(ChainState::new()),
            repo.clone(),
            auth,
            Arc::new(server::admin::logging::LogBuffer::new(10)),
        ))
        .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1))));

        Self { engine, repo, rpc, admin }
    }

    /// Stores a key and returns its plaintext.
    async fn add_key(&self, methods: &[&str], change: impl FnOnce(&mut ApiKey)) -> String {
        let plaintext = ApiKey::generate().expect("key can be generated");
        let now = chrono::Utc::now();
        let mut key = ApiKey {
            id: 0,
            key_hash: ApiKey::hash_key(&plaintext).expect("key can be hashed"),
            blind_index: ApiKey::compute_blind_index(&plaintext),
            name: "test".to_string(),
            description: None,
            rate_limit_max_tokens: 100,
            rate_limit_refill_rate: 1,
            daily_request_limit: None,
            daily_requests_used: 0,
            quota_reset_at: now + chrono::Duration::days(1),
            created_at: now,
            updated_at: now,
            last_used_at: None,
            is_active: true,
            expires_at: None,
            scope: ApiKeyScope::Rpc,
        };
        change(&mut key);
        self.repo
            .as_ref()
            .expect("auth is enabled")
            .create(key, methods.iter().map(ToString::to_string).collect())
            .await
            .expect("key can be stored");
        plaintext
    }

    async fn rpc(&self, key: &str, body: &Value) -> (StatusCode, Value) {
        let response = send(&self.rpc, Method::POST, "/", ("X-API-Key", key), Some(body)).await;
        read(response).await
    }

    pub(super) async fn admin(
        &self,
        method: Method,
        path: &str,
        header: (&str, &str),
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        read(send(&self.admin, method, path, header, body).await).await
    }

    pub(super) async fn admin_status(&self, header: (&str, &str)) -> StatusCode {
        self.admin(Method::GET, "/admin/system/info", header, None).await.0
    }
}

pub(super) async fn send(
    app: &Router,
    method: Method,
    path: &str,
    header: (&str, &str),
    body: Option<&Value>,
) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header(header.0, header.1)
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .expect("valid request");
    app.clone().oneshot(request).await.expect("router always answers")
}

async fn read(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn call(id: u32, method: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": []})
}

pub(super) const NO_HEADER: (&str, &str) = ("X-Unrelated", "1");

#[tokio::test]
async fn admin_rate_limit_can_be_disabled() {
    let mut config = create_test_config_no_auth();
    for (max_tokens, expected) in [(100, 100), (0, 150)] {
        config.admin.rate_limit_max_tokens = Some(max_tokens);
        config.admin.rate_limit_refill_rate = Some(0);
        let servers = Servers::start_with(&config).await;

        let mut accepted = 0;
        for _ in 0..150 {
            if servers.admin_status(NO_HEADER).await == StatusCode::OK {
                accepted += 1;
            }
        }
        assert_eq!(accepted, expected);
    }
}

#[tokio::test]
async fn admin_token_is_required() {
    for auth_enabled in [false, true] {
        let servers = Servers::start(auth_enabled, Some(TOKEN)).await;

        assert_eq!(servers.admin_status(NO_HEADER).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            servers.admin_status(("X-Admin-Token", "a-token-only-for-testz")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(servers.admin_status(("X-Admin-Token", "")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(servers.admin_status(("X-Admin-Token", TOKEN)).await, StatusCode::OK);
    }
}

#[tokio::test]
async fn admin_api_is_open_only_without_token_and_keys() {
    let servers = Servers::start(false, None).await;
    assert_eq!(servers.admin_status(NO_HEADER).await, StatusCode::OK);

    let servers = Servers::start(true, None).await;
    assert_eq!(servers.admin_status(NO_HEADER).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn key_scope_decides_which_server_accepts_it() {
    for (scope, rpc_allowed, admin_allowed) in [
        (ApiKeyScope::Rpc, true, false),
        (ApiKeyScope::Admin, false, true),
        (ApiKeyScope::Full, true, true),
    ] {
        let servers = Servers::start(true, Some(TOKEN)).await;
        let key = servers.add_key(&[], |key| key.scope = scope).await;

        let (rpc_status, _) = servers.rpc(&key, &call(1, "eth_blockNumber")).await;
        assert_eq!(rpc_status != StatusCode::FORBIDDEN, rpc_allowed, "RPC with {scope}");

        let expected = if admin_allowed {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(servers.admin_status(("X-API-Key", &key)).await, expected, "admin with {scope}");
    }
}

#[tokio::test]
async fn other_methods_are_rejected() {
    let servers = Servers::start(true, None).await;
    let key = servers.add_key(&["eth_blockNumber"], |_| {}).await;

    let (status, body) = servers.rpc(&key, &call(5, "eth_chainId")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], -32001);
    assert_eq!(body["id"], 5);

    let batch = json!([call(1, "eth_blockNumber"), call(2, "eth_chainId")]);
    let (status, body) = servers.rpc(&key, &batch).await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(body[0]["error"]["code"], -32001);
    assert_eq!(body[1]["error"]["code"], -32001);
    assert_eq!(body[1]["id"], 2);
}

#[tokio::test]
async fn rate_limit_counts_every_request_of_a_batch() {
    let servers = Servers::start(true, None).await;
    let key = servers.add_key(&[], |key| key.rate_limit_max_tokens = 2).await;

    let batch =
        json!([call(1, "eth_blockNumber"), call(2, "eth_blockNumber"), call(3, "eth_blockNumber")]);
    let (_, body) = servers.rpc(&key, &batch).await;
    let limited: Vec<bool> = body
        .as_array()
        .expect("batch response")
        .iter()
        .map(|response| response["error"]["code"] == -32005)
        .collect();
    assert_eq!(limited.iter().filter(|limited| **limited).count(), 1, "{body}");

    let (status, body) = servers.rpc(&key, &call(4, "eth_blockNumber")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], -32005);
    assert_eq!(body["id"], 4);
}

#[tokio::test]
async fn daily_limit_is_enforced() {
    let servers = Servers::start(true, None).await;
    let key = servers.add_key(&[], |key| key.daily_request_limit = Some(1)).await;

    let (status, _) = servers.rpc(&key, &call(1, "eth_blockNumber")).await;
    assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);
    let (status, _) = servers.rpc(&key, &call(2, "eth_blockNumber")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn admin_api_manages_keys() {
    let servers = Servers::start(true, Some(TOKEN)).await;
    let token = ("X-Admin-Token", TOKEN);

    let request =
        json!({"name": "app", "allowedMethods": ["eth_blockNumber"], "rateLimitMaxTokens": 50});
    let (status, created) =
        servers.admin(Method::POST, "/admin/apikeys", token, Some(&request)).await;
    assert_eq!(status, StatusCode::OK);
    let key = created["key"].as_str().expect("plaintext key").to_string();
    let path = format!("/admin/apikeys/{}", created["id"]);

    let (status, _) = servers.admin(Method::POST, "/admin/apikeys", token, Some(&request)).await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (_, details) = servers.admin(Method::GET, &path, token, None).await;
    assert_eq!(details["rateLimitMaxTokens"], 50);
    assert_eq!(details["rateLimitRefillRate"], 10);
    assert_eq!(details["dailyRequestLimit"], Value::Null);
    assert_eq!(details["scope"], "rpc");

    // Usage and changes are visible at once, although both are kept in memory
    assert_eq!(servers.rpc(&key, &call(1, "eth_chainId")).await.0, StatusCode::FORBIDDEN);
    let update = json!({"allowedMethods": ["eth_chainId"]});
    let (status, _) = servers.admin(Method::PUT, &path, token, Some(&update)).await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(servers.rpc(&key, &call(1, "eth_chainId")).await.0, StatusCode::FORBIDDEN);

    let (_, usage) = servers.admin(Method::GET, &format!("{path}/usage"), token, None).await;
    assert_eq!(usage["requestsToday"], 1);
    assert_eq!(usage["totalRequests"], 1);

    let (status, _) = servers.admin(Method::DELETE, &path, token, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(servers.rpc(&key, &call(1, "eth_chainId")).await.0, StatusCode::UNAUTHORIZED);

    // The name of a revoked key can be used again
    let (status, new) = servers.admin(Method::POST, "/admin/apikeys", token, Some(&request)).await;
    assert_eq!(status, StatusCode::OK);
    let new_key = new["key"].as_str().expect("plaintext key");
    assert_ne!(servers.rpc(new_key, &call(1, "eth_blockNumber")).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(servers.rpc(&key, &call(1, "eth_chainId")).await.0, StatusCode::UNAUTHORIZED);
    let (_, details) = servers.admin(Method::GET, &path, token, None).await;
    assert_eq!(details["name"], format!("app (revoked #{})", created["id"]));
}

#[tokio::test]
async fn admin_api_rejects_keys_that_cannot_work() {
    let servers = Servers::start(true, Some(TOKEN)).await;

    for request in [
        json!({"name": "a", "allowedMethods": ["eth_blocknumber"]}),
        json!({"name": "a", "rateLimitMaxTokens": 0}),
        json!({"name": "a", "rateLimitRefillRate": 0}),
        json!({"name": "a", "dailyRequestLimit": -1}),
    ] {
        let (status, _) = servers
            .admin(Method::POST, "/admin/apikeys", ("X-Admin-Token", TOKEN), Some(&request))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{request}");
    }
}

/// Collects what is logged.
#[derive(Clone, Default)]
struct LogText(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogText {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("no panic").write(text)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn api_keys_cannot_read_the_admin_token() {
    let servers = Servers::start(true, Some(TOKEN)).await;
    let key = servers
        .add_key(&[], |key| {
            key.name = "contractor".to_string();
            key.scope = ApiKeyScope::Admin;
        })
        .await;

    for (header, include_secrets, expected) in [
        (("X-API-Key", key.as_str()), true, "***"),
        (("X-API-Key", key.as_str()), false, "***"),
        (("X-Admin-Token", TOKEN), true, TOKEN),
        (("X-Admin-Token", TOKEN), false, "***"),
    ] {
        let log = LogText::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);

        let path = format!("/admin/config/export?format=json&includeSecrets={include_secrets}");
        let (status, export) = servers.admin(Method::GET, &path, header, None).await;
        drop(guard);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(export["admin"]["admin_token"], expected, "{} {include_secrets}", header.0);

        let log = String::from_utf8(log.0.lock().expect("no panic").clone()).expect("text");
        let audit: Vec<_> = log.lines().filter(|line| line.contains(" audit: ")).collect();
        assert_eq!(audit.len(), usize::from(include_secrets), "{log}");
        if let [line] = audit[..] {
            assert!(line.contains("Export") && line.contains("127.0.0.1"), "{line}");
            assert_eq!(line.contains("contractor"), header.0 == "X-API-Key", "{line}");
        }
        assert!(!log.contains(TOKEN), "{log}");
    }
}

#[tokio::test]
async fn requests_are_counted_if_the_client_gives_up() {
    let provider = TcpListener::bind("127.0.0.1:0").await.expect("free port");
    let servers = Servers::start(true, Some(TOKEN)).await;
    servers
        .engine
        .get_upstream_manager()
        .add_upstream(prism_core::types::UpstreamConfig {
            url: format!("http://{}/", provider.local_addr().expect("bound")),
            ..Default::default()
        });
    let key = servers.add_key(&[], |_| {}).await;
    let token = ("X-Admin-Token", TOKEN);

    let request =
        json!({"jsonrpc": "2.0", "id": 1, "method": "eth_call", "params": [{}, "latest"]});
    // The first request takes longer, because the key is verified
    assert_eq!(servers.rpc(&key, &json!({})).await.0, StatusCode::BAD_REQUEST);
    let answer = tokio::time::timeout(Duration::from_millis(3500), servers.rpc(&key, &request));
    answer.await.expect_err("the provider does not answer");

    let totals = servers.engine.get_metrics_collector().request_totals();
    assert_eq!((totals.requests, totals.failed), (1, 1));
    let (_, usage) = servers.admin(Method::GET, "/admin/apikeys/1/usage", token, None).await;
    assert_eq!(usage["totalRequests"], 1, "{usage}");
    assert!(usage.to_string().contains("eth_call"), "{usage}");
}
