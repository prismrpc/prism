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

/// Starts a provider with one address for HTTP and one for WebSocket.
fn serve(node: Arc<Node>, http: TcpListener, sockets: TcpListener) {
    let router = Router::new()
        .route("/", post(answer))
        .route("/faults", post(set_faults))
        .route("/stats", get(stats))
        .with_state(Provider::new(node.clone()));
    tokio::spawn(async move { axum::serve(http, router).await });
    tokio::spawn(async move {
        while let Ok((stream, _)) = sockets.accept().await {
            tokio::spawn(announce(stream, node.clone()));
        }
    });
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
    fn read(mut arguments: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Self {
            providers: 3,
            port: 4100,
            blocks: 1000,
            future_blocks: 100,
            transactions: 150,
            block_time: 12.0,
            index: None,
        };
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
    let options = Options::read(std::env::args().skip(1))?;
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
        serve(node.clone(), http, sockets);
        println!("http://127.0.0.1:{port} ws://127.0.0.1:{}", port + 1);
    }
    println!("ready");
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    const SOON: Duration = Duration::from_secs(20);

    /// Starts a provider, and returns its addresses for HTTP and WebSocket.
    async fn start(block_time: f64) -> (String, String) {
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sockets = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let urls = (
            format!("http://{}", http.local_addr().unwrap()),
            format!("ws://{}", sockets.local_addr().unwrap()),
        );
        serve(Node::new(Chain::new(6, 4), 3, block_time), http, sockets);
        urls
    }

    async fn post_json(url: &str, body: &Value) -> reqwest::Response {
        reqwest::Client::new().post(url).json(body).send().await.unwrap()
    }

    async fn status(url: &str) -> u16 {
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "eth_blockNumber" });
        post_json(url, &request).await.status().as_u16()
    }

    async fn set(url: &str, faults: &Value) {
        let response = post_json(&format!("{url}/faults"), faults).await;
        assert!(response.status().is_success(), "{response:?}");
    }

    async fn stats_of(url: &str) -> Value {
        reqwest::get(format!("{url}/stats")).await.unwrap().json().await.unwrap()
    }

    #[tokio::test]
    async fn test_provider_answers_requests_and_batches() {
        let (url, _) = start(1_000.0).await;
        set(&url, &json!({ "latency_ms": 30 })).await;
        let request = json!({ "jsonrpc": "2.0", "id": 5, "method": "eth_chainId" });
        let started = Instant::now();
        let answer: Value = post_json(&url, &request).await.json().await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(27));
        assert_eq!(answer, json!({ "jsonrpc": "2.0", "id": 5, "result": "0x539" }));

        let batch: Value = post_json(&url, &json!([request, request])).await.json().await.unwrap();
        assert_eq!(batch, json!([answer, answer]));
        let stats = stats_of(&url).await;
        assert_eq!((&stats["calls"], &stats["requests"]), (&json!(2), &json!(3)));
    }

    #[tokio::test]
    async fn test_faults_can_be_changed() {
        let (url, _) = start(1_000.0).await;
        for faults in [json!({ "down": true }), json!({ "fail": 1.0 })] {
            set(&url, &faults).await;
            assert_eq!(status(&url).await, 500);
        }
        set(&url, &json!({ "slow": 1.0, "slow_ms": 100 })).await;
        let started = Instant::now();
        assert_eq!(status(&url).await, 200);
        assert!(started.elapsed() >= Duration::from_millis(90));

        set(&url, &json!({ "hang": 1.0 })).await;
        assert!(timeout(Duration::from_millis(200), status(&url)).await.is_err());

        set(&url, &json!({})).await;
        assert_eq!(status(&url).await, 200);
        let stats = stats_of(&url).await;
        assert_eq!(
            (&stats["failed"], &stats["slow"], &stats["hanging"]),
            (&json!(2), &json!(1), &json!(1))
        );
        let unknown = post_json(&format!("{url}/faults"), &json!({ "slwo": 1.0 })).await;
        assert!(unknown.status().is_client_error());
    }

    #[test]
    fn test_requests_over_the_limit_are_refused() {
        let provider = Provider::new(Node::new(Chain::new(1, 1), 0, 1_000.0));
        *provider.faults.lock().unwrap() = Faults { limit: 2, ..Faults::default() };
        // Enough for several seconds, so it does not matter if a new one starts in between
        let refused = (0..50)
            .filter(|_| matches!(provider.fate(), Fate::Status(StatusCode::TOO_MANY_REQUESTS)))
            .count();
        assert!((44..=48).contains(&refused), "{refused}");
        assert_eq!(provider.stats.lock().unwrap().limited, refused as u64);
    }

    #[tokio::test]
    async fn test_new_blocks_are_announced_in_order() {
        let (_, url) = start(0.3).await;
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let subscribe = json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_subscribe", "params": ["newHeads"],
        });
        socket.send(Message::text(subscribe.to_string())).await.unwrap();
        let mut next = async || -> Value {
            let message = timeout(SOON, socket.next()).await.unwrap().unwrap().unwrap();
            serde_json::from_str(message.to_text().unwrap()).unwrap()
        };
        assert_eq!(next().await["result"], "0x1");
        let first = next().await;
        let second = next().await;
        assert_eq!(first["method"], "eth_subscription");
        let (first, second) = (&first["params"]["result"], &second["params"]["result"]);
        assert_eq!(second["parentHash"], first["hash"]);
    }

    #[test]
    fn test_options_are_read() {
        let read = |text: &str| Options::read(text.split_whitespace().map(String::from));
        let options = read("--providers 2 --port 5000 --blocks 7 --index file").unwrap();
        assert_eq!((options.providers, options.port, options.blocks), (2, 5000, 7));
        assert_eq!((options.transactions, options.index.as_deref()), (150, Some("file")));
        for wrong in ["--port", "--port x", "--unknown 1"] {
            assert!(read(wrong).is_err(), "{wrong}");
        }
    }
}
