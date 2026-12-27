//! Keeps the `newHeads` subscriptions of all providers running.

use super::{consensus::ConsensusEngine, endpoint::UpstreamEndpoint, manager::UpstreamManager};
use crate::cache::{reorg_manager::ReorgManager, CacheManager};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::broadcast,
    task::{AbortHandle, JoinHandle, JoinSet},
    time::sleep,
};
use tracing::{debug, error, info, warn};

const MIN_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);

/// Subscribes to the new blocks of every provider with a WebSocket URL, until the shutdown.
///
/// Providers that are added, changed or removed later are taken into account. Connections that end
/// are opened again, after a delay that grows with each failure.
#[must_use]
pub fn start_head_subscriptions(
    cache_manager: Arc<CacheManager>,
    upstream_manager: Arc<UpstreamManager>,
    reorg_manager: Arc<ReorgManager>,
    mut shutdown_rx: broadcast::Receiver<()>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut upstreams_changed = upstream_manager.watch_upstreams();
        // Dropping the set ends all tasks in it
        let mut tasks = JoinSet::new();
        let mut running: Vec<(Arc<UpstreamEndpoint>, AbortHandle)> = Vec::new();

        loop {
            upstreams_changed.borrow_and_update();
            let upstreams = upstream_manager.get_all_upstreams();

            running.retain(|(endpoint, task)| {
                let keep = upstreams.iter().any(|upstream| Arc::ptr_eq(upstream, endpoint));
                if !keep {
                    task.abort();
                }
                keep
            });
            for upstream in upstreams.iter().filter(|upstream| {
                upstream.config().supports_websocket && upstream.config().ws_url.is_some()
            }) {
                if running.iter().any(|(endpoint, _)| Arc::ptr_eq(endpoint, upstream)) {
                    continue;
                }
                let task = tasks.spawn(keep_subscribed(
                    Arc::clone(upstream),
                    Arc::clone(&cache_manager),
                    Arc::clone(&reorg_manager),
                    upstream_manager.get_consensus_engine(),
                ));
                running.push((Arc::clone(upstream), task));
            }
            debug!(count = running.len(), "WebSocket subscriptions updated");

            tokio::select! {
                _ = shutdown_rx.recv() => break,
                result = upstreams_changed.changed() => {
                    if result.is_err() {
                        break;
                    }
                }
                Some(result) = tasks.join_next() => {
                    if let Err(e) = result {
                        if e.is_panic() {
                            error!(error = %e, "WebSocket subscription task failed");
                        }
                    }
                }
            }
        }

        tasks.shutdown().await;
        info!("WebSocket subscriptions stopped");
    })
}

/// Subscribes to the new blocks of a provider, again and again.
async fn keep_subscribed(
    upstream: Arc<UpstreamEndpoint>,
    cache_manager: Arc<CacheManager>,
    reorg_manager: Arc<ReorgManager>,
    consensus_engine: Arc<ConsensusEngine>,
) {
    let mut delay = MIN_RECONNECT_DELAY;
    loop {
        if upstream.should_attempt_websocket_subscription().await {
            let result = upstream
                .subscribe_to_new_heads(
                    Arc::clone(&cache_manager),
                    Arc::clone(&reorg_manager),
                    Arc::clone(&consensus_engine),
                )
                .await;
            if let Err(e) = result {
                warn!(
                    upstream = %upstream.config().name,
                    error = %e,
                    retry_in_secs = delay.as_secs(),
                    "WebSocket subscription failed"
                );
                upstream.record_websocket_failure().await;
                sleep(delay).await;
                delay = (delay * 2).min(MAX_RECONNECT_DELAY);
                continue;
            }
            upstream.record_websocket_success().await;
            delay = MIN_RECONNECT_DELAY;
        }
        sleep(delay).await;
    }
}
