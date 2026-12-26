//! A small HTTP server on top of `PrismRuntime`, which starts and stops all components.
//!
//! Run with: `cargo run -p server --example server_with_runtime`

use anyhow::{anyhow, Result};
use axum::{
    routing::{get, post},
    Router,
};
use prism_core::{
    config::AppConfig,
    runtime::{shutdown_signal, PrismRuntime},
};
use rustls::crypto::{aws_lc_rs::default_provider, CryptoProvider};
use server::router::{self, RpcState};
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<()> {
    CryptoProvider::install_default(default_provider())
        .map_err(|e| anyhow!("Failed to install crypto provider: {e:?}"))?;
    tracing_subscriber::fmt().init();

    let config = AppConfig::load().map_err(|e| anyhow!("Invalid configuration: {e}"))?;
    let limits = (config.server.max_concurrent_requests, config.request_timeout());
    let address = (config.server.bind_address.clone(), config.server.bind_port);
    let runtime = PrismRuntime::builder()
        .with_config(config)
        .enable_health_checker()
        .enable_websocket_subscriptions()
        .build()?;

    let app = Router::new()
        .route("/", post(router::handle_rpc))
        .route("/health", get(router::handle_health))
        .route("/metrics", get(router::handle_metrics))
        .with_state(RpcState::new(runtime.proxy_engine().clone(), limits.0, limits.1));
    let listener = tokio::net::TcpListener::bind(address).await?;
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    runtime.shutdown().await;
    Ok(())
}
