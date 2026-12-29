//! Simulated RPC providers for the load tests, see `k6/README.md`.
//!
//! All providers have the same chain. How fast and how reliable each of them is can be changed
//! while they run, with `POST /faults`. `GET /stats` says how many requests they got.

mod chain;
mod rpc;

use anyhow::{bail, Context, Result};
use axum::{
    body::Bytes,
    extract::State,
    http::{header::CONTENT_TYPE, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chain::Chain;
use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use rpc::Node;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

/// How long a hanging request takes. Longer than any timeout of the load tests.
const HANG: Duration = Duration::from_mins(2);

/// How a provider behaves.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Faults {
    /// Usual time for an answer. It varies by 10 percent
    latency_ms: f64,
    /// Share of the answers that take `slow_ms`, from 0 to 1
    slow: f64,
    slow_ms: f64,
    /// Share of the requests that get the HTTP status 500
    fail: f64,
    /// Share of the requests that get no answer
    hang: f64,
    /// Requests per second, the others get the HTTP status 429. 0 means no limit
    limit: u32,
    /// Whether all requests fail
    down: bool,
}

impl Default for Faults {
    fn default() -> Self {
        Self {
            latency_ms: 20.0,
            slow: 0.0,
            slow_ms: 1500.0,
            fail: 0.0,
            hang: 0.0,
            limit: 0,
            down: false,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
struct Stats {
    /// HTTP requests
    calls: u64,
    /// JSON-RPC requests, which is more if there are batches
    requests: u64,
    bytes: u64,
    limited: u64,
    failed: u64,
    slow: u64,
    hanging: u64,
}

struct Provider {
    node: Arc<Node>,
    faults: Mutex<Faults>,
    stats: Mutex<Stats>,
    /// The current second and the requests in it
    second: Mutex<(u64, u32)>,
    started: Instant,
}

/// What happens to a request.
enum Fate {
    Answer(Duration),
    Status(StatusCode),
}

impl Provider {
    fn new(node: Arc<Node>) -> Arc<Self> {
        Arc::new(Self {
            node,
            faults: Mutex::default(),
            stats: Mutex::default(),
            second: Mutex::default(),
            started: Instant::now(),
        })
    }

    fn is_over_limit(&self, limit: u32) -> bool {
        let now = self.started.elapsed().as_secs();
        let mut second = self.second.lock().unwrap();
        if second.0 != now {
            *second = (now, 0);
        }
        second.1 += 1;
        limit > 0 && second.1 > limit
    }

    fn fate(&self) -> Fate {
        let faults = *self.faults.lock().unwrap();
        let is_over_limit = self.is_over_limit(faults.limit);
        let mut stats = self.stats.lock().unwrap();
        stats.calls += 1;
        let mut random = rand::rng();
        let mut happens = |share: f64| share > 0.0 && random.random::<f64>() < share;
        if faults.down || happens(faults.fail) {
            stats.failed += 1;
            return Fate::Status(StatusCode::INTERNAL_SERVER_ERROR);
        }
        if is_over_limit {
            stats.limited += 1;
            return Fate::Status(StatusCode::TOO_MANY_REQUESTS);
        }
        if happens(faults.hang) {
            stats.hanging += 1;
            return Fate::Answer(HANG);
        }
        let usual = if happens(faults.slow) {
            stats.slow += 1;
            faults.slow_ms
        } else {
            faults.latency_ms
        };
        let time = usual * random.random_range(0.9..1.1);
        Fate::Answer(Duration::from_secs_f64(time / 1000.0))
    }
}

async fn answer(State(provider): State<Arc<Provider>>, body: Bytes) -> Response {
    let received = Instant::now();
    match provider.fate() {
        Fate::Status(status) => {
            tokio::time::sleep(Duration::from_millis(5)).await;
            status.into_response()
        }
        Fate::Answer(time) => {
            let (text, requests) = provider.node.answer(&body);
            {
                let mut stats = provider.stats.lock().unwrap();
                stats.requests += requests as u64;
                stats.bytes += text.len() as u64;
            }
            tokio::time::sleep_until((received + time).into()).await;
            ([(CONTENT_TYPE, "application/json")], text).into_response()
        }
    }
}

async fn set_faults(State(provider): State<Arc<Provider>>, Json(faults): Json<Faults>) {
    *provider.faults.lock().unwrap() = faults;
}

async fn stats(State(provider): State<Arc<Provider>>) -> Json<Stats> {
    Json(*provider.stats.lock().unwrap())
}

/// Announces new blocks to a client that has subscribed to `newHeads`.
async fn announce(stream: TcpStream, node: Arc<Node>) -> Result<()> {
    let mut socket = tokio_tungstenite::accept_async(stream).await?;
    let mut last = None;
    let mut timer = tokio::time::interval(Duration::from_millis(50));
    loop {
        tokio::select! {
            message = socket.next() => {
                let Some(message) = message else { return Ok(()) };
                let Message::Text(text) = message? else { continue };
                let request: Value = serde_json::from_str(&text)?;
                let reply = if request["method"] == "eth_subscribe" {
                    last = Some(node.head());
                    json!({ "jsonrpc": "2.0", "id": request["id"], "result": "0x1" }).to_string()
                } else {
                    node.answer(text.as_bytes()).0
                };
                socket.send(Message::text(reply)).await?;
            }
            _ = timer.tick() => {
                let Some(number) = last.filter(|last| *last < node.head()) else { continue };
                last = Some(number + 1);
                let Some(block) = node.chain.by_number(number + 1) else { continue };
                let block = block.announcement();
                let text = format!(
                    r#"{{"jsonrpc":"2.0","method":"eth_subscription","params":{{"subscription":"0x1","result":{block}}}}}"#
                );
                socket.send(Message::text(text)).await?;
            }
        }
    }
}

struct Options {
    providers: u16,
    port: u16,
    blocks: u64,
    future_blocks: u64,
    transactions: u64,
    block_time: f64,
    index: Option<String>,
}

impl Options {
    fn read() -> Result<Self> {
        let mut options = Self {
            providers: 3,
            port: 4100,
            blocks: 1000,
            future_blocks: 100,
            transactions: 150,
            block_time: 12.0,
            index: None,
        };
        let mut arguments = std::env::args().skip(1);
        while let Some(name) = arguments.next() {
            let value = arguments.next().with_context(|| format!("{name} needs a value"))?;
            match name.as_str() {
                "--providers" => options.providers = value.parse()?,
                "--port" => options.port = value.parse()?,
                "--blocks" => options.blocks = value.parse()?,
                "--future-blocks" => options.future_blocks = value.parse()?,
                "--transactions" => options.transactions = value.parse()?,
                "--block-time" => options.block_time = value.parse()?,
                "--index" => options.index = Some(value),
                _ => bail!("unknown option {name}"),
            }
        }
        Ok(options)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let options = Options::read()?;
    let chain = Chain::new(options.blocks + options.future_blocks, options.transactions);
    if let Some(path) = &options.index {
        std::fs::write(path, chain.index().to_string())
            .with_context(|| format!("cannot write {path}"))?;
    }
    let node = Node::new(chain, options.future_blocks, options.block_time);
    for number in 0..options.providers {
        let port = options.port + 2 * number;
        let http = TcpListener::bind(("127.0.0.1", port)).await?;
        let sockets = TcpListener::bind(("127.0.0.1", port + 1)).await?;
        let router = Router::new()
            .route("/", post(answer))
            .route("/faults", post(set_faults))
            .route("/stats", get(stats))
            .with_state(Provider::new(node.clone()));
        tokio::spawn(async move { axum::serve(http, router).await });
        let node = node.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = sockets.accept().await {
                tokio::spawn(announce(stream, node.clone()));
            }
        });
        println!("http://127.0.0.1:{port} ws://127.0.0.1:{}", port + 1);
    }
    println!("ready");
    tokio::signal::ctrl_c().await?;
    Ok(())
}
