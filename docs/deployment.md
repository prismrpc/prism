# Prism Deployment Guide

This guide covers deploying Prism RPC Aggregator in various environments.

## Table of Contents

- [Quick Start](#quick-start)
- [Docker Deployment](#docker-deployment)
- [Binary Deployment](#binary-deployment)
- [Configuration](#configuration)
- [Monitoring](#monitoring)
- [Production Recommendations](#production-recommendations)
- [Troubleshooting](#troubleshooting)

---

## Quick Start

The fastest way to get Prism running:

```bash
# Pull the Docker image
docker pull ghcr.io/prismrpc/prism:0.7.0

# Create a config file, then replace the example provider URLs in it with yours
curl -o config.toml https://raw.githubusercontent.com/prismrpc/prism/main/config/docker.toml

# Run Prism
docker run -d \
  --name prism \
  -p 3030:3030 \
  -v $(pwd)/config.toml:/app/config/config.toml:ro \
  -v prism-db:/app/db \
  ghcr.io/prismrpc/prism:0.7.0

# Create an API key. It is shown only once
docker exec prism prism-cli auth create --name my-app

# Test it
curl -X POST http://localhost:3030/ \
  -H "Content-Type: application/json" \
  -H "X-API-Key: YOUR_API_KEY" \
  -d '{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":1}'
```

`docker.toml` accepts only requests with an API key, because the container's port can be reached from other machines. Prism creates the key database on the first start. To run without keys, set `enabled = false` under `[auth]`.

---

## Docker Deployment

### Prerequisites

- Docker Engine 20.10+
- Docker Compose v2 (optional, for full stack)

### Using Docker Run

```bash
# Pull the image
docker pull ghcr.io/prismrpc/prism:0.7.0

# Create a config file, then replace the example provider URLs in it with yours
mkdir -p config
curl -o config/config.toml https://raw.githubusercontent.com/prismrpc/prism/main/config/docker.toml

# Run the container
docker run -d \
  --name prism \
  --restart unless-stopped \
  -p 3030:3030 \
  -v $(pwd)/config/config.toml:/app/config/config.toml:ro \
  -v prism-db:/app/db \
  ghcr.io/prismrpc/prism:0.7.0
```

Docker creates the volume `prism-db` for the API keys and the providers that you add in the admin UI. To use a directory instead, make it writable for the user of the container, which has the ID 1000: `mkdir db && sudo chown 1000:1000 db`. Prism does not start if it cannot write there.

### Using Docker Compose

For a complete deployment with optional monitoring:

```bash
# Clone the repository
git clone https://github.com/prismrpc/prism.git
cd prism

# Edit configuration
cp config/docker.toml config/config.toml
# Add your RPC endpoints to config/config.toml

# Start Prism only
docker compose -f docker/docker-compose.prod.yml up -d

# Or start with monitoring (Prometheus + Grafana)
docker compose -f docker/docker-compose.prod.yml --profile monitoring up -d

# View logs
docker compose -f docker/docker-compose.prod.yml logs -f prism

# Stop
docker compose -f docker/docker-compose.prod.yml down
```

### Building from Source

```bash
# Build the Docker image locally
docker build -t prism-rpc:local .

# Run your local build
docker run -d \
  --name prism \
  -p 3030:3030 \
  -v $(pwd)/config/config.toml:/app/config/config.toml:ro \
  prism-rpc:local
```

---

## Binary Deployment

### Download Pre-built Binaries

Download from [GitHub Releases](https://github.com/prismrpc/prism/releases):

```bash
# Linux x86_64
curl -LO https://github.com/prismrpc/prism/releases/download/v0.7.0/prism-linux-x86_64.tar.gz

# Verify checksum
curl -LO https://github.com/prismrpc/prism/releases/download/v0.7.0/prism-linux-x86_64.tar.gz.sha256
sha256sum -c prism-linux-x86_64.tar.gz.sha256

# Extract
tar xzf prism-linux-x86_64.tar.gz

# Create the configuration, then set the URLs of your providers in it
mkdir -p config && cp config.example.toml config/config.toml

# Run
./prism-server
```

Available platforms:
- `prism-linux-x86_64.tar.gz` - Linux x86_64 with glibc 2.28 or newer, for example Debian 10, Ubuntu 20.04 or RHEL 8
- `prism-linux-x86_64-musl.tar.gz` - Linux x86_64 (static, musl), for example Alpine
- `prism-linux-arm64.tar.gz` - Linux ARM64 with glibc 2.28 or newer
- `prism-darwin-x86_64.tar.gz` - macOS Intel
- `prism-darwin-arm64.tar.gz` - macOS Apple Silicon

### Build from Source

```bash
# Prerequisites. rustup installs the Rust version that Prism needs with the first build
cargo install cargo-make

# Clone and build
git clone https://github.com/prismrpc/prism.git
cd prism
cargo make build-release

# Binaries are in target/release/
./target/release/server
./target/release/cli
```

### Systemd Service (Linux)

Create `/etc/systemd/system/prism.service`:

```ini
[Unit]
Description=Prism RPC Aggregator
After=network.target

[Service]
Type=simple
User=prism
Group=prism
WorkingDirectory=/opt/prism
Environment="PRISM_CONFIG=/opt/prism/config/config.toml"
ExecStart=/opt/prism/prism-server
Restart=on-failure
RestartSec=5s

# Security hardening
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/opt/prism/db

[Install]
WantedBy=multi-user.target
```

Install and start:

```bash
# Create user
sudo useradd -r -s /bin/false prism

# Create directories
sudo mkdir -p /opt/prism/{config,db}
sudo cp prism-server prism-cli /opt/prism/
sudo cp config/config.toml /opt/prism/config/
sudo chown -R prism:prism /opt/prism

# Enable and start
sudo systemctl daemon-reload
sudo systemctl enable prism
sudo systemctl start prism
sudo systemctl status prism
```

---

## Configuration

### Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `PRISM_CONFIG` | Path to configuration file. Prism does not start if this file is missing | `config/config.toml` |
| `RUST_LOG` | Log filter, replaces `logging.level` | not set |
| `RUST_BACKTRACE` | Enable backtraces | `0` |

### Key Configuration Options

```toml
[server]
bind_address = "0.0.0.0"  # Use 0.0.0.0 for Docker
bind_port = 3030
max_concurrent_requests = 1000

[[upstreams.providers]]
name = "primary"
chain_id = 1
https_url = "https://eth-mainnet.your-provider.com/KEY"
wss_url = "wss://eth-mainnet.your-provider.com/KEY"
weight = 2  # Preferred until it takes 2x as long as a provider with weight 1
timeout_seconds = 30
circuit_breaker_threshold = 3  # Failures before circuit opens

[cache]
enabled = true

[cache.manager_config]
retain_blocks = 2000  # Blocks to keep in cache

[auth]
enabled = true
database_url = "sqlite:///app/db/auth.db"

[metrics]
enabled = true

[logging]
level = "info"
format = "json"  # Use "json" for production
```

### Keeping Secrets out of the File

Every text value in the file can contain environment variables as `${NAME}`. The file can then be kept in Git:

```toml
[[upstreams.providers]]
name = "alchemy"
chain_id = 1
https_url = "https://eth-mainnet.g.alchemy.com/v2/${ALCHEMY_KEY}"
wss_url = "wss://eth-mainnet.g.alchemy.com/v2/${ALCHEMY_KEY}"
```

- Docker: `docker run -e ALCHEMY_KEY ...` or `--env-file`. In a compose file, add `- ALCHEMY_KEY` under `environment`
- systemd: `EnvironmentFile=/opt/prism/secrets.env`, with a line `ALCHEMY_KEY=...` in this file
- Kubernetes: `env` with `valueFrom.secretKeyRef`, or `envFrom` with a secret

Prism does not start if a variable is missing or empty. The error names the variable and the setting. `prism-cli config validate`, `show` and `test-upstreams` need the variables too. In a CI job without the secrets, set them to a placeholder.

Write `$${` for a literal `${`. Other uses of `$` have no special meaning. The value of a variable is used as it is, so a `${` in it is not replaced.

Logs, the admin API, the masked configuration export and `prism-cli config show` contain `${ALCHEMY_KEY}` instead of the key. This applies to URLs. The `admin_token` is always hidden, and other settings such as names are shown with the value, so do not put secrets into them. The key itself is only in an export with `includeSecrets=true` and in the output of `config show --show-sensitive`.

Providers that you add with the admin API are stored in `db/dynamic_upstreams.json` with their full URL. Variables do not work there.

### Validating Configuration

```bash
# Using the CLI
cargo run --bin cli -- config validate

# Or with Docker
docker run --rm --entrypoint prism-cli \
  -v $(pwd)/config/config.toml:/app/config/config.toml:ro \
  ghcr.io/prismrpc/prism:0.7.0 \
  config validate
```

It warns about settings that Prism does not know, for example because of a typing error. Add `--strict` to fail in this case, for example in a CI job.

---

## Monitoring

### Endpoints

| Endpoint | Description |
|----------|-------------|
| `GET /health` | Health status with upstream info |
| `GET /metrics` | Prometheus metrics |

### Prometheus Metrics

Key metrics to monitor:

```
# Request metrics
rpc_requests_total{method,upstream}
rpc_requests_error_total{method,upstream}
rpc_request_duration_seconds_bucket{method,upstream,le}

# Cache metrics
rpc_cache_hits_total{method}
rpc_cache_misses_total{method}

# Upstream metrics
rpc_upstream_calls_total{upstream,method,reason}
rpc_upstream_call_duration_seconds_bucket{upstream,le}   # Only calls for clients, also failed ones
rpc_upstream_health{upstream}         # 1 = healthy, 0 = unhealthy
rpc_healthy_upstreams
rpc_circuit_breaker_state{upstream}   # 0 = closed, 0.5 = half-open, 1 = open

# Consensus metrics
rpc_consensus_queries_total{method,outcome}   # agreed, conflict, timing or too_few

# Checks against the block hash
rpc_answer_checks_total{upstream,check,outcome}   # verified, mismatch, wrong, differs, unchecked or suspended

# Light client, if it is enabled
rpc_light_client_block{kind}   # Newest proven block: head or finalized

# Requests that are checked with state_proofs, receipts or logs in [verification]
rpc_checked_requests_total{method,outcome}   # checked, not_checked or wrong
```

Methods that Prism does not support are counted as `method="unsupported"`.

`rpc_requests_error_total` counts requests that got no answer because of Prism or the providers: no provider works, they are out of quota, or the answer took too long, also while the request waited for others to finish. The alert for the error rate uses the same rule. Errors that the request itself caused, such as a reverted call or a block range that is too large, are not failures.

`outcome="conflict"` means that providers contradict each other, so one of them has wrong data. The log then contains a warning with their names. See [consensus](./components/consensus/README.md#key-metrics-to-track) for the other values.

`outcome="wrong"` means that a provider returned a block, transaction or receipts that do not match their hash, while another one had content that does. See [verification](./components/verification/README.md). With `check="chain"`, the block is not the one that the [light client](./components/light-client/README.md) has proven.

For percentiles, add up the buckets first:

```
histogram_quantile(0.95, sum by (le) (rate(rpc_request_duration_seconds_bucket[5m])))
```

#### Calls to Providers

`rpc_requests_total` counts every request of a client once, also if the cache answers it. A request counts when it is finished. If the client closes the connection before, it counts as failed after 3 seconds, and is missing here if it was shorter. The calls that were already sent for it count in any case. Requests that Prism rejects, such as those with an unsupported method or invalid parameters, are not included. `upstream` is the provider whose answer was used, `cache` or `cache_partial`. It is `upstream` if no single provider had an answer, for example after an error. `rpc_upstream_calls_total` counts what Prism really sends to a provider. Compare this one with the numbers of your provider. `reason` says why a call was sent:

| `reason` | Calls |
|----------|-------|
| `client` | To answer requests of clients. Hedging, consensus, retries and the parts of a log query that are not in the cache can turn one request into several calls |
| `internal` | For Prism itself: health checks, checks of the block height and for reorgs, blocks and receipts that are loaded into the cache after a new block was announced, unless they need consensus, and the subscription to new blocks |

- Every attempt counts, also if there is no answer, or if Prism does not wait for it anymore because another provider was faster. An attempt that never reached the provider, for example because it refused the connection, counts as well.
- While the circuit breaker is open, requests of clients and health checks are not sent, so they do not count. The subscription to new blocks and the blocks that are loaded after an announcement do not depend on it, and still count.
- Via WebSocket, only the subscription request counts, as `eth_subscribe`. New connections, pings and the announced blocks do not. Some providers charge for announced blocks, so their number can be higher.
- `method` is a supported method, `eth_getBlockReceipts` or `eth_subscribe`. Programs that use Prism as a library can also send batches, and each one counts once as `batch`.
- Calls of `prism-cli`, for example to test providers, are not included.
- The calls of a provider that was removed stay, like all counters. They belong to its name, so a provider that gets a new name starts at zero.

```
# Calls to each provider in the last day
sum by (upstream) (increase(rpc_upstream_calls_total[1d]))

# Requests received, and calls sent for them
sum(increase(rpc_requests_total[1d]))
sum(increase(rpc_upstream_calls_total{reason="client"}[1d]))
```

The admin API has the totals since Prism started, also without Prometheus: for all providers in `/admin/metrics/kpis` (`upstream-calls`, `upstream-calls-client` and `upstream-calls-internal`, next to `total-requests`), and for each provider as `calls` in `/admin/upstreams`.

### Grafana Dashboard

When using Docker Compose with monitoring profile:

1. Set the password with the environment variable `GRAFANA_PASSWORD` before the first start. Without it, the login is admin/admin, and Grafana asks for a new password
2. Access Grafana at http://localhost:3001. Grafana and Prometheus (port 9091) only accept connections from the same machine. From another one, use an SSH tunnel: `ssh -L 3001:localhost:3001 user@your-server`
3. Navigate to Dashboards > Prism

---

## Production Recommendations

### 1. Multiple Upstream Providers

Configure at least 3 RPC providers for redundancy:

```toml
[[upstreams.providers]]
name = "alchemy"
chain_id = 1
https_url = "https://eth-mainnet.g.alchemy.com/v2/KEY"
weight = 3

[[upstreams.providers]]
name = "infura"
chain_id = 1
https_url = "https://mainnet.infura.io/v3/KEY"
weight = 2

[[upstreams.providers]]
name = "quicknode"
chain_id = 1
https_url = "https://your-endpoint.quiknode.pro/KEY"
weight = 1
```

### 2. Enable Authentication

Protect your endpoint with API keys:

```toml
[auth]
enabled = true
database_url = "sqlite:///app/db/auth.db"
```

Create API keys:
```bash
prism-cli auth create \
  --name "my-service" \
  --rate-limit 100 \
  --daily-limit 100000
```

Run it in the working directory of the server and with the same environment variables, so that it finds the same database, for example `cd /opt/prism` for the systemd service. Or use `--database sqlite:///opt/prism/db/auth.db`. The command prints which file it uses.

Prism enforces these limits for every key. Requests over a limit get HTTP 429. If you run several Prism instances, each of them counts on its own.

### 3. Use a Reverse Proxy

Deploy behind nginx or Caddy for:
- TLS termination
- Additional rate limiting
- Request logging

Example nginx configuration:

```nginx
upstream prism {
    server 127.0.0.1:3030;
}

server {
    listen 443 ssl http2;
    server_name rpc.example.com;

    ssl_certificate /etc/ssl/certs/rpc.crt;
    ssl_certificate_key /etc/ssl/private/rpc.key;

    location / {
        proxy_pass http://prism;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_read_timeout 100s;  # longer than request_timeout_seconds
    }
}
```

### 4. Resource Limits

Set appropriate limits in Docker Compose:

```yaml
deploy:
  resources:
    limits:
      cpus: '2.0'
      memory: 2G
    reservations:
      cpus: '0.5'
      memory: 512M
```

Set `max_response_size_mb` in `[upstreams]` to fit the memory limit. Prism reads answers of up to 512 MB from providers by default, and reading and parsing that many logs takes about 2 GB. `config/docker.toml` sets 128 MB for the 2 GB above. Several large answers at the same time need more. See [UpstreamsConfig](./components/config/config.md#upstreamsconfig).

### 5. Log Aggregation

Use JSON logging for production:

```toml
[logging]
level = "info"
format = "json"
```

Integrate with your log aggregation system (Loki, ELK, etc.).

### 6. Backup SQLite Database

If using authentication, backup the SQLite database regularly:

```bash
# Simple backup
sqlite3 /path/to/auth.db ".backup /path/to/backup/auth.db"

# Scheduled backup (cron)
0 */6 * * * sqlite3 /opt/prism/db/auth.db ".backup /backups/auth-$(date +\%Y\%m\%d-\%H\%M).db"
```

---

## Troubleshooting

### Check Health Status

```bash
curl http://localhost:3030/health | jq
```

### View Logs

```bash
# Docker
docker logs prism

# Systemd
journalctl -u prism -f

# Enable debug logging (or set logging.level = "debug" in the configuration)
RUST_LOG=debug ./prism-server
```

### Test Upstreams

```bash
prism-cli config test-upstreams
```

### Common Issues

**Container won't start:**
- Check configuration syntax: `prism-cli config validate`
- Ensure `bind_address = "0.0.0.0"` for Docker

**No upstream connections:**
- Verify RPC endpoint URLs
- Check firewall rules
- Test endpoints manually with curl

**High memory usage:**
- Reduce cache sizes in configuration
- Lower `retain_blocks` value
- Lower `max_response_size_mb` in `[upstreams]`, if the memory rises with large answers, for example to `eth_getLogs`, or with large batches

**Authentication database errors:**
- Ensure `/app/db` volume is mounted
- Check directory permissions

---

## Next Steps

- Read the [Architecture Documentation](./architecture.md)
- Learn about [Upstream Routing](./components/upstream/upstream_manager.md)
- Explore [Consensus Validation](./components/consensus/README.md)
