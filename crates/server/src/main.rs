use anyhow::Result;
use axum::{
    middleware as axum_middleware,
    routing::{get, post},
    Router,
};
use prism_core::{
    alerts::AlertManager,
    auth::repository::SqliteRepository,
    cache::{reorg_manager::ReorgManager, CacheManager},
    chain::ChainState,
    config::AppConfig,
    light_client,
    metrics::MetricsCollector,
    middleware::ApiKeyAuth,
    proxy::ProxyEngine,
    runtime::shutdown_signal,
    upstream::{
        health::HealthChecker, manager::UpstreamManager, subscriptions::start_head_subscriptions,
    },
};
use rustls::crypto::{aws_lc_rs::default_provider, CryptoProvider};
use server::{
    admin,
    connections::{self, IDLE_TIMEOUT},
    middleware, router,
};
use std::{future::Future, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{broadcast, watch},
    task::JoinSet,
};
use tower_http::{compression::CompressionLayer, limit::RequestBodyLimitLayer};
use tracing::{debug, error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Large answers need a lot of memory for a short time. The allocator of glibc keeps much of it
/// afterwards, up to several times of what is really used. This one gives it back to the system.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Returns the log filter: `RUST_LOG` if it is set, otherwise the level from the configuration.
///
/// A plain level from the configuration, and `debug` or `trace` in `RUST_LOG`, only apply to
/// Prism itself. Libraries log warnings and errors.
fn log_filter(rust_log: Option<&str>, level: &str) -> EnvFilter {
    let prism_level = |level: &str| {
        EnvFilter::new(format!(
            "warn,prism_core={level},server={level},cli={level},tests={level},audit={level}"
        ))
    };
    match rust_log.map(str::trim).filter(|value| !value.is_empty()) {
        Some(level @ ("debug" | "trace")) => prism_level(level),
        Some(directives) => EnvFilter::try_new(directives).unwrap_or_else(|_| prism_level("debug")),
        None if level.eq_ignore_ascii_case("off") => EnvFilter::new("off"),
        None => prism_level(level),
    }
}

/// Initializes the logging system based on the configuration.
///
/// If a `LogBuffer` is provided, logs will also be captured into the buffer
/// for querying via the admin API.
fn init_logging(config: &AppConfig, log_buffer: Option<Arc<server::admin::logging::LogBuffer>>) {
    let filter = log_filter(std::env::var("RUST_LOG").ok().as_deref(), &config.logging.level);

    // Create the base registry with filter
    let registry = tracing_subscriber::registry().with(filter);

    // Optionally add the log buffer layer
    let log_buffer_layer = log_buffer.map(server::admin::logging::LogBufferLayer::new);

    if config.logging.format.as_str() == "json" {
        let fmt_layer = tracing_subscriber::fmt::layer().json();
        registry.with(fmt_layer).with(log_buffer_layer).init();
    } else {
        // "pretty" and any other format default to pretty logging
        let fmt_layer = tracing_subscriber::fmt::layer()
            .pretty()
            .with_file(true)
            .with_line_number(true)
            .with_target(false);
        registry.with(fmt_layer).with(log_buffer_layer).init();
    }
}

/// Container for initialized core services.
struct CoreServices {
    cache_manager: Arc<CacheManager>,
    upstream_manager: Arc<UpstreamManager>,
    reorg_manager: Arc<ReorgManager>,
    proxy_engine: Arc<ProxyEngine>,
    health_checker: Arc<HealthChecker>,
    chain_state: Arc<ChainState>,
    alert_evaluator: Arc<prism_core::alerts::AlertEvaluator>,
}

/// Initializes all core services (cache, upstream, reorg managers, proxy engine).
fn init_core_services(
    config: &AppConfig,
    shutdown_tx: &broadcast::Sender<()>,
) -> Result<CoreServices> {
    let metrics_collector = Arc::new(
        MetricsCollector::new()
            .map_err(|e| anyhow::anyhow!("Failed to initialize metrics: {e}"))?,
    );
    let chain_state = Arc::new(ChainState::new());

    let cache_manager = Arc::new(
        CacheManager::new(&config.cache.manager_config, chain_state.clone())
            .map_err(|e| anyhow::anyhow!("Cache manager initialization failed: {e}"))?
            .with_enabled(config.cache.enabled),
    );
    if !config.cache.enabled {
        info!("Cache is disabled, every request is sent to a provider");
    }
    cache_manager.start_all_background_tasks(shutdown_tx);

    let reorg_manager = Arc::new(ReorgManager::new(
        config.cache.manager_config.reorg_manager.clone(),
        chain_state.clone(),
        cache_manager.clone(),
    ));

    let mut upstream_manager = prism_core::upstream::UpstreamManagerBuilder::new()
        .chain_state(chain_state.clone())
        .concurrency_limit(config.server.max_concurrent_requests)
        .routing_config(config);
    let dynamic_upstreams_file = config.admin.dynamic_upstreams_file.as_str();
    if !dynamic_upstreams_file.is_empty() {
        upstream_manager = upstream_manager.dynamic_storage_path(dynamic_upstreams_file.into());
    }
    let upstream_manager = Arc::new(
        upstream_manager
            .build()
            .map_err(|e| anyhow::anyhow!("Upstream manager initialization failed: {e}"))?,
    );

    for upstream_config in config.to_legacy_upstreams() {
        upstream_manager.add_upstream(upstream_config);
    }
    let dynamic_upstreams = upstream_manager.restore_dynamic_upstreams().map_err(|e| {
        anyhow::anyhow!("Cannot load upstreams from '{dynamic_upstreams_file}': {e}")
    })?;
    info!(
        endpoints_count = config.upstreams.providers.len(),
        dynamic_upstreams, "Upstream manager initialized"
    );

    let health_checker = Arc::new(
        HealthChecker::new(
            upstream_manager.clone(),
            metrics_collector.clone(),
            config.health_check_interval(),
        )
        .with_reorg_manager(reorg_manager.clone()),
    );

    let alert_manager = Arc::new(load_alert_rules(&config.admin.alert_rules_file)?);

    let proxy_engine = Arc::new(ProxyEngine::new(
        cache_manager.clone(),
        upstream_manager.clone(),
        metrics_collector.clone(),
        alert_manager.clone(),
    ));

    // Create alert evaluator with 30 second evaluation interval
    let alert_evaluator = Arc::new(prism_core::alerts::AlertEvaluator::new(
        alert_manager.clone(),
        metrics_collector.clone(),
        upstream_manager.clone(),
        std::time::Duration::from_secs(30),
    ));

    Ok(CoreServices {
        cache_manager,
        upstream_manager,
        reorg_manager,
        proxy_engine,
        health_checker,
        chain_state,
        alert_evaluator,
    })
}

/// Creates the alert manager with the rules from the last run. An empty path turns the storage off.
///
/// # Errors
///
/// Returns an error if the file is not valid.
fn load_alert_rules(file: &str) -> Result<AlertManager> {
    if file.is_empty() {
        return Ok(AlertManager::new());
    }
    AlertManager::with_rules_file(file.into())
        .map_err(|e| anyhow::anyhow!("Cannot load alert rules from '{file}': {e}"))
}

/// Binds the RPC listener to the configured address and port.
///
/// # Errors
///
/// Returns an error if the address is invalid or already in use.
async fn bind_rpc_listener(config: &AppConfig) -> Result<TcpListener> {
    let address = config.server.bind_address.as_str();
    let port = config.server.bind_port;

    TcpListener::bind((address, port))
        .await
        .map_err(|e| anyhow::anyhow!("Failed to bind RPC server to {address}:{port}: {e}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args()
        .nth(1)
        .is_some_and(|option| option == "--version" || option == "-V")
    {
        println!("prism-server {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    CryptoProvider::install_default(default_provider())
        .map_err(|e| anyhow::anyhow!("Failed to install crypto provider: {e:?}"))?;

    let config =
        AppConfig::load().map_err(|e| anyhow::anyhow!("Configuration validation failed: {e}"))?;

    let (shutdown_tx, _) = broadcast::channel::<()>(1);

    // Initialize log buffer early so it can capture all logs from startup
    let log_buffer = Arc::new(server::admin::logging::LogBuffer::new(10000));

    init_logging(&config, Some(log_buffer.clone()));
    info!("Starting RPC Aggregator");
    debug!(
        upstreams_count = config.upstreams.providers.len(),
        auth_enabled = config.auth.enabled,
        bind_port = config.server.bind_port,
        "Configuration loaded"
    );

    config.validate().map_err(|e| anyhow::anyhow!("Invalid configuration: {e}"))?;

    let services = init_core_services(&config, &shutdown_tx)?;
    let metrics_handle = services.proxy_engine.get_metrics_collector().start_upkeep();
    let health_handle = services.health_checker.start_with_shutdown(shutdown_tx.subscribe());

    // Start alert evaluator background task
    let alert_evaluator_handle = services.alert_evaluator.clone().start();
    info!("Alert evaluator started");

    let websocket_handle = start_head_subscriptions(
        services.cache_manager.clone(),
        services.upstream_manager.clone(),
        services.reorg_manager.clone(),
        shutdown_tx.subscribe(),
    );

    let light_client_handle = if config.light_client.enabled {
        let handle = light_client::start(
            &config.light_client,
            services.upstream_manager.clone(),
            services.reorg_manager.clone(),
            shutdown_tx.subscribe(),
        );
        Some(handle.map_err(|e| anyhow::anyhow!("Light client initialization failed: {e}"))?)
    } else {
        None
    };

    // Both servers share one key service, because it counts the usage of each key
    let api_keys = open_api_keys(&config).await?;
    let usage_flush_handle = api_keys.as_ref().map(|(_, auth)| auth.clone().start_usage_flush());
    let api_key_auth = api_keys.as_ref().map(|(_, auth)| auth.clone());

    let app = create_app_with_security(&services.proxy_engine, &config, api_key_auth.clone());
    let listener = bind_rpc_listener(&config).await?;
    info!(address = %listener.local_addr()?, "RPC server listening");

    let mut servers = vec![("RPC", listener, app)];

    // Start admin server if enabled
    if config.admin.enabled {
        // Use the log_buffer created earlier (shared with tracing layer)
        let admin_state = admin::AdminState::new(
            services.proxy_engine,
            Arc::new(config.clone()),
            services.chain_state,
            api_keys.as_ref().map(|(repo, _)| repo.clone()),
            api_key_auth,
            log_buffer,
        );
        let admin_app = admin::create_admin_router(admin_state);
        let admin_addr: SocketAddr = format!("{}:{}", config.admin.bind_address, config.admin.port)
            .parse()
            .map_err(|e| anyhow::anyhow!("Invalid admin bind address: {e}"))?;

        let has_ui = config.admin.ui_enabled && !admin::ui::FILES.is_empty();
        info!(address = %admin_addr, ui = has_ui, "Admin server listening");

        let admin_listener = TcpListener::bind(admin_addr).await?;
        servers.push(("Admin", admin_listener, admin_app));
    }

    let result = run_servers(servers, shutdown_signal(), GRACEFUL_SHUTDOWN_TIMEOUT).await;

    let _ = shutdown_tx.send(());
    let _ = websocket_handle.await;
    if let Some(handle) = light_client_handle {
        let _ = handle.await;
    }
    health_handle.abort();
    alert_evaluator_handle.abort();
    metrics_handle.abort();
    if let Some(handle) = usage_flush_handle {
        handle.abort();
    }
    if let Some((_, auth)) = api_keys {
        auth.flush_usage().await;
    }
    info!("Server shutdown complete");

    result
}

/// How long running requests may take after the shutdown signal, before they are cut off.
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs all servers until the shutdown signal, then lets them finish their running requests.
///
/// # Errors
///
/// Returns an error if one of the servers fails. The others are then stopped as well.
async fn run_servers(
    servers: Vec<(&'static str, TcpListener, Router)>,
    shutdown: impl Future<Output = ()>,
    timeout: Duration,
) -> Result<()> {
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut running = JoinSet::new();
    for (name, listener, app) in servers {
        let mut stop_rx = stop_rx.clone();
        running.spawn(async move {
            let stop = async move {
                let _ = stop_rx.wait_for(|stop| *stop).await;
            };
            connections::serve(listener, app, IDLE_TIMEOUT, stop).await;
            debug!(server = name, "server stopped");
            Ok(())
        });
    }

    let mut result = Ok(());
    tokio::select! {
        () = shutdown => {}
        Some(ended) = running.join_next() => {
            result = ended.unwrap_or_else(|e| Err(e.into()));
        }
    }

    info!(timeout_secs = timeout.as_secs(), "Waiting for running requests");
    stop_tx.send_replace(true);
    let finished = tokio::time::timeout(timeout, async {
        while let Some(ended) = running.join_next().await {
            if let Err(e) = ended.unwrap_or_else(|e| Err(e.into())) {
                error!(error = %e, "Server error occurred");
            }
        }
    });
    if finished.await.is_err() {
        warn!("Requests were still running at the end of the shutdown timeout");
        running.shutdown().await;
    }
    result
}

/// Opens the API key database and creates the service that checks keys, if API keys are enabled.
async fn open_api_keys(
    config: &AppConfig,
) -> Result<Option<(Arc<SqliteRepository>, Arc<ApiKeyAuth>)>> {
    if !config.auth.enabled {
        return Ok(None);
    }

    let repo = SqliteRepository::new(&config.auth.database_url)
        .await
        .map_err(|e| anyhow::anyhow!("Auth repo init failed: {e}"))?;
    let repo = Arc::new(repo);
    let auth = Arc::new(ApiKeyAuth::new(repo.clone()));
    Ok(Some((repo, auth)))
}

fn create_app_with_security(
    proxy_engine: &Arc<ProxyEngine>,
    config: &AppConfig,
    api_key_auth: Option<Arc<ApiKeyAuth>>,
) -> Router {
    // Create request ID layers for distributed tracing
    let (set_request_id, propagate_request_id) = middleware::create_request_id_layers();
    let (set_request_id_public, propagate_request_id_public) =
        middleware::create_request_id_layers();

    let mut public = Router::new().route("/health", get(router::handle_health));
    if config.metrics.enabled {
        public = public.route("/metrics", get(router::handle_metrics));
    }
    let public = public
        .with_state(proxy_engine.clone())
        .layer(propagate_request_id_public)
        .layer(set_request_id_public);

    let mut rpc = Router::new().route("/", post(router::handle_rpc)).with_state(
        router::RpcState::new(
            proxy_engine.clone(),
            config.server.max_concurrent_requests,
            config.request_timeout(),
        )
        .with_max_batch_size(config.max_response_size()),
    );

    if let Some(api_auth) = api_key_auth {
        rpc = rpc
            .layer(axum_middleware::from_fn_with_state(api_auth, middleware::api_key_middleware));
    }

    // Limit request body size to 1MB to prevent memory exhaustion attacks
    rpc = rpc.layer(RequestBodyLimitLayer::new(1024 * 1024));

    rpc = rpc.layer(CompressionLayer::new());

    // Add correlation ID middleware for distributed tracing
    // Layers are applied in reverse order, so propagate runs after set
    rpc = rpc.layer(propagate_request_id).layer(set_request_id);

    public.merge(rpc)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    mod access;
    mod alerts;
    mod ui;
    mod upstreams;

    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use prism_core::{
        cache::CacheManagerConfig,
        config::{AdminConfig, AuthConfig, ServerConfig, UpstreamsConfig},
        metrics::MetricsCollector,
    };
    use tower::ServiceExt;

    fn create_test_config_no_auth() -> AppConfig {
        AppConfig {
            environment: "test".to_string(),
            server: ServerConfig {
                bind_address: "127.0.0.1".to_string(),
                bind_port: 3030,
                max_concurrent_requests: 100,
                request_timeout_seconds: 30,
            },
            upstreams: UpstreamsConfig::default(),
            cache: prism_core::config::CacheConfig {
                enabled: true,
                cache_ttl_seconds: None,
                manager_config: CacheManagerConfig::default(),
            },
            health_check: prism_core::config::HealthCheckConfig { interval_seconds: 60 },
            auth: AuthConfig { enabled: false, database_url: "sqlite::memory:".to_string() },
            metrics: prism_core::config::MetricsConfig::default(),
            logging: prism_core::config::LoggingConfig {
                level: "info".to_string(),
                format: "pretty".to_string(),
            },
            hedging: prism_core::upstream::HedgeConfig::default(),
            scoring: prism_core::upstream::ScoringConfig::default(),
            consensus: prism_core::upstream::ConsensusConfig::default(),
            verification: prism_core::verification::VerificationConfig::default(),
            light_client: prism_core::light_client::LightClientConfig::default(),
            admin: AdminConfig::default(),
            unknown_settings: Vec::new(),
        }
    }

    fn create_test_config_with_auth() -> AppConfig {
        let mut config = create_test_config_no_auth();
        config.auth.enabled = true;
        config.auth.database_url = "sqlite::memory:".to_string();
        config
    }

    fn create_test_proxy_engine() -> Arc<ProxyEngine> {
        let chain_state = Arc::new(ChainState::new());
        let cache_manager = Arc::new(
            CacheManager::new(&CacheManagerConfig::default(), chain_state.clone())
                .expect("valid test cache config"),
        );
        let upstream_manager = Arc::new(
            prism_core::upstream::UpstreamManagerBuilder::new()
                .chain_state(chain_state)
                .concurrency_limit(100)
                .build()
                .expect("valid test upstream config"),
        );
        let metrics_collector =
            Arc::new(MetricsCollector::new().expect("valid test metrics config"));
        let alert_manager = Arc::new(prism_core::alerts::AlertManager::new());

        Arc::new(ProxyEngine::new(
            cache_manager,
            upstream_manager,
            metrics_collector,
            alert_manager,
        ))
    }

    #[test]
    fn test_log_filter() {
        let config = "warn,prism_core=debug,server=debug,cli=debug,tests=debug,audit=debug";
        let same = |filter: EnvFilter, expected: &str| {
            assert_eq!(filter.to_string(), EnvFilter::new(expected).to_string());
        };
        same(log_filter(None, "debug"), config);
        same(log_filter(None, "DEBUG"), config);
        same(log_filter(None, "off"), "off");
        same(log_filter(Some(""), "debug"), config);
        same(log_filter(Some("debug"), "info"), config);
        same(log_filter(Some("info,hyper=error"), "debug"), "info,hyper=error");
    }

    #[tokio::test]
    async fn test_metrics_can_be_disabled() {
        for (enabled, expected) in [(true, StatusCode::OK), (false, StatusCode::NOT_FOUND)] {
            let mut config = create_test_config_no_auth();
            config.metrics.enabled = enabled;
            let app = create_app(create_test_proxy_engine(), &config).await.unwrap();
            let request = Request::builder().uri("/metrics").body(Body::empty()).unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    async fn create_app(proxy_engine: Arc<ProxyEngine>, config: &AppConfig) -> Result<Router> {
        let auth = open_api_keys(config).await?.map(|(_, auth)| auth);
        Ok(create_app_with_security(&proxy_engine, config, auth))
    }

    #[tokio::test]
    async fn test_rpc_listener_uses_configured_bind_address() {
        let mut config = create_test_config_no_auth();
        config.server.bind_port = 0;

        for address in ["127.0.0.1", "0.0.0.0"] {
            config.server.bind_address = address.to_string();
            let listener = bind_rpc_listener(&config).await.expect("address is valid");
            let bound = listener.local_addr().expect("listener is bound");
            assert_eq!(bound.ip().to_string(), address);
        }

        config.server.bind_address = "0.0.0.0:3030".to_string();
        assert!(bind_rpc_listener(&config).await.is_err());
    }

    /// The release archive ships this file as `config.example.toml`.
    /// A server with a request that takes 300 ms.
    async fn slow_server(name: &'static str) -> (String, (&'static str, TcpListener, Router)) {
        let app = Router::new().route(
            "/",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                "done"
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        (format!("http://{}/", listener.local_addr().unwrap()), (name, listener, app))
    }

    /// Sends a request to the first of two servers and stops both while it runs. Returns the
    /// answer, if it had arrived when the servers were done.
    async fn request_during_shutdown(limit: Duration) -> Option<String> {
        let (url, rpc) = slow_server("RPC").await;
        let (_, admin) = slow_server("Admin").await;
        let request =
            tokio::spawn(async move { reqwest::get(url).await.unwrap().text().await.unwrap() });

        let stop = tokio::time::sleep(Duration::from_millis(100));
        run_servers(vec![rpc, admin], stop, limit).await.unwrap();
        tokio::time::timeout(Duration::from_millis(50), request).await.ok()?.ok()
    }

    #[tokio::test]
    async fn test_shutdown_waits_for_running_requests() {
        let answer = request_during_shutdown(Duration::from_secs(5)).await;
        assert_eq!(answer.as_deref(), Some("done"), "the request was cut off");
    }

    #[tokio::test]
    async fn test_shutdown_does_not_wait_forever() {
        assert_eq!(request_during_shutdown(Duration::from_millis(20)).await, None);
    }

    #[tokio::test]
    async fn test_example_config_starts_as_shipped() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/example.toml");
        let config = AppConfig::from_file(path).expect("example config is valid");

        assert!(!config.upstreams.providers.is_empty());
        assert_eq!(config.server.bind_address, "127.0.0.1");
        assert!(create_app(create_test_proxy_engine(), &config).await.is_ok());
    }

    #[tokio::test]
    async fn test_create_app_without_auth() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_no_auth();

        let result = create_app(proxy_engine, &config).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_create_app_with_auth() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_with_auth();

        let result = create_app(proxy_engine, &config).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_public_health_route_registered() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_no_auth();

        let app = create_app(proxy_engine, &config).await.expect("Failed to create app");

        let request = Request::builder().uri("/health").method("GET").body(Body::empty()).unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert!(
            response.status() == StatusCode::OK ||
                response.status() == StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn test_public_metrics_route_registered() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_no_auth();

        let app = create_app(proxy_engine, &config).await.expect("Failed to create app");

        let request = Request::builder().uri("/metrics").method("GET").body(Body::empty()).unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_rpc_route_registered() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_no_auth();

        let app = create_app(proxy_engine, &config).await.expect("Failed to create app");

        let request = Request::builder()
            .uri("/")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_ne!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_rpc_body_limits() {
        async fn send(body: Body) -> (StatusCode, String) {
            let config = create_test_config_no_auth();
            let app = create_app(create_test_proxy_engine(), &config).await.unwrap();
            let request = Request::post("/")
                .header("content-type", "application/json")
                .body(body)
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8(bytes.to_vec()).unwrap())
        }
        let request_with = |params: &str| {
            format!(r#"{{"jsonrpc":"2.0","method":"unsupported","params":{params},"id":1}}"#)
        };
        let request_of_size = |size: usize| {
            let filler = size - request_with(r#"[""]"#).len();
            request_with(&format!(r#"["{}"]"#, "a".repeat(filler)))
        };
        // Without a content length, so that the size is only known while reading
        let in_chunks = |text: String| {
            let chunks: Vec<_> = text
                .into_bytes()
                .chunks(64 * 1024)
                .map(|chunk| Ok::<_, std::io::Error>(chunk.to_vec()))
                .collect();
            Body::from_stream(futures::stream::iter(chunks))
        };
        let limit = 1024 * 1024;

        // These are read completely and rejected only because of their method
        for body in [Body::from(request_of_size(limit)), in_chunks(request_of_size(limit))] {
            let (_, answer) = send(body).await;
            assert!(answer.contains("-32601"), "{answer}");
        }
        for body in [Body::from(request_of_size(limit + 1)), in_chunks(request_of_size(limit + 1))]
        {
            let (status, answer) = send(body).await;
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{answer}");
        }

        // Deeply nested values would otherwise overflow the stack
        let nested = request_with(&format!("{}{}", "[".repeat(100_000), "]".repeat(100_000)));
        let (status, answer) = send(Body::from(nested)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(answer.contains("recursion limit exceeded"), "{answer}");
    }

    #[tokio::test]
    async fn test_batch_rpc_route_registered() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_no_auth();

        let app = create_app(proxy_engine, &config).await.expect("Failed to create app");

        // Batch requests are handled through the same "/" endpoint by detecting arrays
        let request = Request::builder()
            .uri("/")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from("[]"))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        // Should return OK (200) for empty batch, not NOT_FOUND (404)
        assert_ne!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_routing_settings_are_applied() {
        let mut config = create_test_config_no_auth();
        config.admin.dynamic_upstreams_file = String::new();
        config.hedging.enabled = true;
        config.hedging.max_parallel = 3;
        config.scoring.enabled = true;
        config.scoring.top_n = 7;
        config.consensus.enabled = true;
        config.consensus.max_count = 5;
        config.verification.strict = true;

        let (shutdown_tx, _) = broadcast::channel(1);
        let services = init_core_services(&config, &shutdown_tx).expect("services");
        let manager = services.upstream_manager;

        let hedging = manager.get_hedge_config();
        assert_eq!((hedging.enabled, hedging.max_parallel), (true, 3));
        let scoring = manager.get_scoring_config();
        assert_eq!((scoring.enabled, scoring.top_n), (true, 7));
        let consensus = manager.get_consensus_config().await;
        assert_eq!((consensus.enabled, consensus.max_count), (true, 5));
        assert_eq!(manager.get_verification_config(), config.verification);
    }

    #[tokio::test]
    async fn test_concurrency_limit_applied() {
        let proxy_engine = create_test_proxy_engine();
        let mut config = create_test_config_no_auth();
        config.server.max_concurrent_requests = 50;

        let result = create_app(proxy_engine, &config).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_compression_layer_applied() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_no_auth();

        let app = create_app(proxy_engine, &config).await.expect("Failed to create app");

        let request = Request::builder()
            .uri("/health")
            .method("GET")
            .header("accept-encoding", "gzip")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert!(
            response.status() == StatusCode::OK ||
                response.status() == StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn test_auth_middleware_not_applied_to_public_routes() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_with_auth();

        let app = create_app(proxy_engine, &config).await.expect("Failed to create app");

        let health_request =
            Request::builder().uri("/health").method("GET").body(Body::empty()).unwrap();

        let health_response = app.clone().oneshot(health_request).await.unwrap();
        assert!(health_response.status() != StatusCode::UNAUTHORIZED);

        let metrics_request =
            Request::builder().uri("/metrics").method("GET").body(Body::empty()).unwrap();

        let metrics_response = app.oneshot(metrics_request).await.unwrap();
        assert_eq!(metrics_response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_rpc_endpoint_requires_auth_when_enabled() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_with_auth();

        let app = create_app(proxy_engine, &config).await.expect("Failed to create app");

        let request = Request::builder()
            .uri("/")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":1}"#))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_different_concurrency_limits() {
        let test_cases = vec![10, 50, 100, 200, 500];

        for max_concurrent in test_cases {
            let proxy_engine = create_test_proxy_engine();
            let mut config = create_test_config_no_auth();
            config.server.max_concurrent_requests = max_concurrent;

            let result = create_app(proxy_engine, &config).await;

            assert!(result.is_ok());
        }
    }

    #[tokio::test]
    async fn test_correlation_id_generated_when_missing() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_no_auth();

        let app = create_app(proxy_engine, &config).await.expect("Failed to create app");

        let request = Request::builder().uri("/health").method("GET").body(Body::empty()).unwrap();

        let response = app.oneshot(request).await.unwrap();

        // Should have X-Request-ID header in response
        let header = response.headers().get("x-request-id");
        assert!(header.is_some(), "Response should have x-request-id header");

        // Should be a valid UUID
        let id = header.unwrap().to_str().unwrap();
        assert!(uuid::Uuid::parse_str(id).is_ok(), "Generated ID should be valid UUID, got: {id}");
    }

    #[tokio::test]
    async fn test_correlation_id_preserved_from_request() {
        let proxy_engine = create_test_proxy_engine();
        let config = create_test_config_no_auth();

        let app = create_app(proxy_engine, &config).await.expect("Failed to create app");

        let custom_id = "my-custom-request-id-12345";
        let request = Request::builder()
            .uri("/health")
            .method("GET")
            .header("x-request-id", custom_id)
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        // Should preserve the original ID
        let header = response.headers().get("x-request-id");
        assert!(header.is_some(), "Response should have x-request-id header");
        assert_eq!(header.unwrap().to_str().unwrap(), custom_id);
    }
}
