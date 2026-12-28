<div align="center">

<img src="./icon.svg" alt="Prism logo" width="160" height="160">

# Prism

### A caching proxy for Ethereum RPC, written in Rust

[![Release](https://img.shields.io/github/v/release/prismrpc/prism?color=3a35c9)](https://github.com/prismrpc/prism/releases/latest)
[![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-1fa3b8)](#license)
[![Rust](https://img.shields.io/badge/rust-nightly-d8352a?logo=rust)](rust-toolchain.toml)

[**Homepage**](https://prismrpc.dev) · [**Docs**](https://docs.prismrpc.dev) · [**Architecture**](docs/architecture.md) · [**Changelog**](CHANGELOG.md) · [**Roadmap**](ROADMAP.md)
</div>

## What is Prism

Prism sits between your services and one or more Ethereum RPC providers. Your apps send standard JSON-RPC to Prism. Prism answers from its cache if it can, and otherwise picks a provider that works and has the requested block.

| Feature | Description |
|---------|-------------|
| **Caching** | Blocks, transactions, receipts and logs are shared between all clients. If a part of an `eth_getLogs` range is cached, only the rest is requested |
| **Routing and failover** | Requests go to the fastest working provider, and to another one if it fails. Optionally, providers are scored by latency, errors, rate limits and how far they are behind |
| **Reorgs** | Prism follows the chain tip and removes replaced blocks from the cache |
| **Consensus** | Optionally asks several providers, compares their answers, and caches only what enough of them agree on. If they contradict each other, the client gets an error |
| **Checked answers** | Blocks, transactions and the receipts of a block are checked against the block hash. If an answer does not match, other providers are asked. [What this covers](docs/components/verification/README.md) |
| **Light client** | Optional, for Ethereum mainnet. Proves which blocks are part of the chain with the signatures of the validators, so that a provider cannot invent one. Built in, needs only the URL of a beacon node, by default a public one. [How it works](docs/components/light-client/README.md) |
| **Hedging** | Asks a second provider if the first one takes longer than usual, and uses the first answer |
| **API keys** | Optional, with allowed methods, rate limits and daily limits |
| **Metrics** | For Prometheus |
| **Admin UI and API** | Optional. Shows how the providers and the cache are doing, and manages providers, alert rules and API keys |

So you have the RPC logic in one place, and your services don't need their own cache and retries.

## Getting Started

### Docker

```bash
docker run -d --name prism -p 3030:3030 -v prism-db:/app/db ghcr.io/prismrpc/prism:latest

# The image only accepts requests with an API key. The key is shown only once
docker exec prism prism-cli auth create --name my-app

curl -X POST http://localhost:3030/ \
  -H "Content-Type: application/json" \
  -H "X-API-Key: YOUR_API_KEY" \
  -d '{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":1}'
```

This uses free public providers, which is enough to try it out. To use your own, start from [config/docker.toml](config/docker.toml) and mount your file as `/app/config/config.toml`. See the [deployment guide](docs/deployment.md) for this, for Docker Compose with Prometheus and Grafana, and for systemd.

### Binaries

There are binaries for Linux and macOS, each for x86_64 and ARM64, on the [releases page](https://github.com/prismrpc/prism/releases/latest). For example, for Linux on x86_64:

```bash
curl -LO https://github.com/prismrpc/prism/releases/latest/download/prism-linux-x86_64.tar.gz
tar xzf prism-linux-x86_64.tar.gz

mkdir -p config && cp config.example.toml config/config.toml
./prism-server
```

The example configuration uses free public providers, needs no API key and only accepts connections from the same machine.

### From source

You need [rustup](https://rustup.rs), which installs the nightly version of Rust that `rust-toolchain.toml` sets, and `cargo install cargo-make`.

```bash
git clone https://github.com/prismrpc/prism.git
cd prism
cargo make build-release    # target/release/server and target/release/cli

cargo make run-server-dev   # Or build and start it with config/development.toml
```

The admin UI is only included if you build it first, see [ui/README.md](ui/README.md).

## Configuration

Prism reads `config/config.toml`, or the file in the environment variable `PRISM_CONFIG`. A minimal one:

```toml
[server]
bind_address = "127.0.0.1"
bind_port = 3030

[[upstreams.providers]]
name = "primary"
chain_id = 1
https_url = "https://eth-mainnet.your-provider.com"
wss_url = "wss://eth-mainnet.your-provider.com"  # Optional. New blocks arrive faster
weight = 2

[[upstreams.providers]]
name = "fallback"
chain_id = 1
https_url = "https://eth-mainnet.backup-provider.com"
weight = 1
```

Environment variables override the file, with two underscores between section and setting, for example `PRISM_SERVER__BIND_PORT=8545`.

Text values in the file can contain environment variables, so that API keys do not have to be in it:

```toml
https_url = "https://eth-mainnet.g.alchemy.com/v2/${ALCHEMY_KEY}"
```

Prism does not start if the variable is missing or empty. Write `$${` for a literal `${`.

[config/example.toml](config/example.toml) contains the settings for consensus, hedging, scoring and the rest, and the [configuration reference](https://docs.prismrpc.dev/configuration-reference) explains them all.

## Endpoints

| Path | Description |
|---------|-------------|
| `POST /` | JSON-RPC request, or several as a batch (JSON array) |
| `GET /health` | Status of the server, the providers and the cache |
| `GET /metrics` | Metrics for Prometheus |

### Supported methods

| | Methods |
|---|---|
| **Cached** | `eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_getTransactionByHash`, `eth_getTransactionReceipt`, `eth_getBlockReceipts`, `eth_getLogs` |
| **Sent to a provider** | `eth_blobBaseFee`, `eth_blockNumber`, `eth_call`, `eth_chainId`, `eth_createAccessList`, `eth_estimateGas`, `eth_feeHistory`, `eth_gasPrice`, `eth_getBalance`, `eth_getCode`, `eth_getProof`, `eth_getStorageAt`, `eth_getTransactionCount`, `eth_maxPriorityFeePerGas`, `eth_sendRawTransaction`, `eth_simulateV1`, `net_version`, `web3_clientVersion` |

Other methods get the JSON-RPC error `-32601`. `eth_getLogs` can cover up to 10,000 blocks per request.

### Cache status header

The header `X-Cache-Status` tells where an answer came from:

| Value | Description |
|--------------|-------------|
| `FULL` | Completely from the cache |
| `PARTIAL` | Partly from the cache, for example a range of logs, or some requests of a batch |
| `EMPTY` | From the cache, which knows that there are no logs |
| `MISS` | From a provider |

## Command Line

`prism-cli` checks the configuration and manages API keys. In a clone of the repository, use `cargo run --bin cli --` instead of `prism-cli`.

```bash
prism-cli config generate         # Write an example to config/config.toml, if there is no such file
prism-cli config validate         # Check the configuration. --strict makes unknown settings an error
prism-cli config show             # Print it, with API keys in URLs hidden
prism-cli config test-upstreams   # Try to connect to all providers
```

### API keys

If `enabled = true` is set under `[auth]`, every request needs an API key in the header `X-API-Key`.

```bash
prism-cli auth create \
  --name "production-api" \
  --rate-limit 100 \
  --refill-rate 10 \
  --daily-limit 100000 \
  --expires-in-days 365 \
  --methods "eth_getLogs,eth_getBlockByNumber"

prism-cli auth list
prism-cli auth stats --name "production-api" --days 30
prism-cli auth update-limits --name "production-api" --daily-limit unlimited
prism-cli auth revoke --name "production-api"
```

| Option | Meaning | Default |
|--------|---------|---------|
| `--rate-limit` | Requests that can be made at once | 100 |
| `--refill-rate` | Requests per second that can be made permanently | 10 |
| `--daily-limit` | Requests per day | unlimited |
| `--methods` | Methods the key may use | all |
| `--scope` | `rpc`, `admin` (admin API) or `full` (both) | `rpc` |

Clients send the key in the `X-API-Key` header. A request over a limit gets HTTP 429 with the JSON-RPC error `-32005`, a method the key may not use gets HTTP 403 with `-32001`. In a batch, every request counts, and only the requests over the limit fail.

A running server notices changes made with the CLI after up to a minute.

The name of a revoked key can be used again. The revoked one is then renamed to `production-api (revoked #12)`, where 12 is its id, and keeps its usage statistics.

The keys are stored in `sqlite://db/auth.db`, or in the `database_url` that is set in `[auth]`. The CLI reads the same configuration as the server, so run it in the working directory of the server and with the same environment variables, or choose the database with `--database` or the environment variable `DATABASE_URL`. It prints which file it uses. Only `auth create` creates a new one.

## Admin UI and API

Both run on a separate port and are off by default. To turn them on:

```toml
[admin]
enabled = true
admin_token = "your-secure-token"  # At least 16 characters
```

Then open `http://localhost:3031/ui/` in a browser and sign in with the `admin_token`, or with an API key with the scope `admin` or `full`. The UI shows how the providers and the cache are doing, and manages providers, alert rules and API keys. The [documentation](https://docs.prismrpc.dev/admin-ui) explains every page.

The released binaries and the Docker image contain it. For your own builds, see [ui/README.md](ui/README.md). To leave the API on without the UI, set `ui_enabled = false`.

By default, only the same machine can connect. If Prism runs on another one, use an SSH tunnel instead of opening the port: `ssh -L 3031:localhost:3031 user@your-server`

In Docker, the admin server has to listen on all addresses of the container. Publish its port only on the same machine:

```bash
docker run -d --name prism -p 3030:3030 -p 127.0.0.1:3031:3031 -v prism-db:/app/db \
  -e PRISM_ADMIN__ENABLED=true \
  -e PRISM_ADMIN__BIND_ADDRESS=0.0.0.0 \
  -e PRISM_ADMIN__ADMIN_TOKEN=your-secure-token \
  ghcr.io/prismrpc/prism:latest
```

> **Warning**: Without an `admin_token` and without API keys, the admin API accepts every request.

### API

Send the token in the header `X-Admin-Token`, or an API key in `X-API-Key`:

```bash
curl -H "X-Admin-Token: your-secure-token" http://localhost:3031/admin/system/status
```

| Group | Endpoints | Description |
|-------|-----------|-------------|
| **System** | `/admin/system/*` | Health checks, version info, uptime, settings |
| **Upstreams** | `/admin/upstreams/*` | List, create, update, delete upstreams; calls sent to each one; health checks; circuit breaker control. Upstreams that were added are still there after a restart |
| **Cache** | `/admin/cache/*` | Statistics, hit rates, memory usage, cache invalidation |
| **Metrics** | `/admin/metrics/*` | KPIs such as received requests and calls sent to upstreams, latency percentiles, request volume, error distribution |
| **Alerts** | `/admin/alerts/*` | Alert management, rule configuration, acknowledgment. Rules are still there after a restart, alerts are not |
| **API Keys** | `/admin/apikeys/*` | Key management (when auth is enabled) |
| **Logs** | `/admin/logs/*` | Log querying and export |
| **Config** | `/admin/config/*` | Configuration export and persistence |

The Swagger UI at `http://localhost:3031/admin/swagger-ui` lists all endpoints, and [docs/admin-api/configuration.md](docs/admin-api/configuration.md) all settings.

### Prometheus Integration

Charts over time need a Prometheus server that scrapes `/metrics` of Prism (port 3030). Without it, you see totals since Prism started.

```toml
[admin]
prometheus_url = "http://localhost:9090"
prometheus_labels = { instance = "prism-1:3030" }  # Only if it scrapes several Prism servers
```

Without `prometheus_labels`, the numbers of all Prism servers in the same Prometheus are added up.

## Development

```bash
cargo make test               # All tests except end-to-end. Needs cargo-nextest
cargo make pre-commit         # Formatting, lints and tests

cargo make run-server-admin   # Admin API on, with config/development.admin.toml
```

The end-to-end tests use a local network of Geth nodes in Docker. They cover failover, reorgs, consensus, the cache and batches:

```bash
cargo make devnet-start
cargo make run-server-devnet  # In a second terminal
cargo make e2e-rust
cargo make devnet-stop
```

[CONTRIBUTING.md](CONTRIBUTING.md) explains the rest, and [docs/](docs/README.md) how Prism works inside.

## License

Prism is dual licensed under the **MIT** license and the **Apache 2.0** license.

You can use either license at your option.

See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE) in this repository for the full texts.

---

<div align="center">

Made with ❤️ for the Ethereum ecosystem

</div>