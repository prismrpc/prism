# Load Tests

There are two kinds, both with [k6](https://k6.io/):

| | [Benchmark](#benchmark) | [Devnet tests](#devnet-tests) |
|---|---|---|
| Question | Is this version slower than the last one? What does a setting cost? How much can Prism handle? | Does Prism work under load with real nodes? |
| Providers | Simulated, with a generated chain | Four Geth nodes in Docker |
| Blocks | 1,000, with 75 to 225 transactions each | As many as the devnet has, with a few transactions |
| Command | `cargo make load-test` | `cargo make k6-smoke` and others |

Neither runs on GitHub, because the times on shared machines vary too much. Run the benchmark before a release.

## Prerequisites

- [k6](https://grafana.com/docs/k6/latest/set-up/install-k6/)
- For the benchmark: Node.js 22 or newer, and about 1.5 GB of free memory. On Linux with `taskset`, Prism gets its own processor cores. Without it, the load generator can slow down Prism
- For the devnet tests: Docker

## Benchmark

```bash
# Measure this version
cargo make load-test

# Compare it with another one
cargo make load-test --baseline /path/to/the/other/server

# Try something quickly
cargo make load-test --quick --only app,consensus
```

The baseline is the `server` binary of another version, for example from the [releases](https://github.com/prismrpc/prism/releases), or built from another commit. It has to know the same methods and settings. With `node k6/bench.mjs --help`, there is a list of all options.

Everything with one version takes about 30 minutes, and twice as long with a baseline. Close other programs, because they change the results.

### What Happens

For each scenario, the script starts three simulated providers and Prism, sends requests for 10 seconds to fill the cache, and then measures for 20 seconds. It does this three times for each version, and the table has the median. The versions take turns, and another one is first in every round. So a computer that gets slower over time does not favor one of them.

Both versions get exactly the same requests and the same data. Prism has its default settings, except for what the scenario is about.

The providers are in [`crates/bench-provider`](../crates/bench-provider). They answer after 20, 25 and 30 ms, and get a new block every 12 seconds, which they announce over WebSocket. All hashes, signatures and roots are valid, so Prism checks the answers like those of a real chain.

### Scenarios

| Name | Requests per second | What is special |
|---|---|---|
| `app` | 500 | Wallets, dashboards and bots: `eth_call`, balances, the newest blocks and receipts, a few logs, batches of 10 |
| `indexer` | 200 | Full blocks, all receipts of a block, single receipts, and logs of up to 100 blocks, from the whole chain |
| `slow` | 500 | `app`, and the fastest provider needs 1.5 seconds for 5 % of its answers |
| `hanging` | 500 | `app`, and the fastest provider does not answer 1 % of the requests |
| `failing` | 500 | `app`, and the fastest provider fails for 20 % of the requests |
| `outage` | 500 | `app`, and the fastest provider is down for a third of the time |
| `limited` | 500 | `app`, and every provider allows 200 requests per second |
| `limited-scoring` | 500 | The same with `[scoring]` |
| `no-checks` | 200 | `indexer` without `[verification]` |
| `checked-receipts` | 200 | `indexer` with `verification.receipts` and `verification.logs` |
| `consensus` | 200 | `indexer` with `[consensus]` |
| `consensus-hashes` | 200 | The same with `compare_hashes` |
| `limit` | As many as possible | `app`, with more and more requests until Prism does not keep up |

To see what a setting costs, compare `no-checks`, `checked-receipts`, `consensus` and `consensus-hashes` with `indexer`, and `limited-scoring` with `limited`.

The [light client](../docs/components/light-client/README.md) is not covered, because it needs the real mainnet.

### Results

| Column | Meaning |
|---|---|
| from cache | Median time of the answers from the cache. This is the time that Prism itself needs |
| from provider | Median time of the others. The fastest provider needs 20 ms of it |
| 95 %, 99 % | This share of all answers was faster |
| wrong | Requests with an error or without a result, and those that could not be sent in time |
| cached | Share of the answers that came completely from the cache, without batches |
| calls | Calls to providers for each request. A batch is one request |
| CPU | Processor time for each request |
| memory | Highest memory use |

With a baseline, the script lists what is clearly worse, and ends with an error code then. This needs a difference of more than 10 % (`--max-slowdown`), and the best run of the new version has to be worse than the worst run of the old one. It also needs at least three rounds, so `--quick` only shows the numbers.

All numbers, also for each method, are in a file in `k6/results/`. Only compare numbers from the same computer.

For the `limit`, Prism keeps up if less than 1 % of the requests are dropped, less than 0.1 % are wrong, and 99 % are answered within 250 ms. The result is for two processor cores, so that the load generator is not the limit. If you change `--cores`, check that Prism really uses all of them.

## Devnet Tests

```bash
# Start the nodes, and wait until they have some blocks
cargo make devnet-start
cargo make devnet-health

# Start Prism. A debug build, or the log level of this configuration, would make it much slower
RUST_LOG=warn PRISM_CONFIG=docker/devnet/config.test.toml cargo run --release --bin server

# In another terminal
cargo make k6-smoke
```

| Command | Load | Duration | Limit for 95 % / 99 % |
|---|---|---|---|
| `cargo make k6-smoke` | 50 RPS | 1 minute | 100 ms / - |
| `cargo make k6-historical` | 500 RPS of old blocks, logs, receipts and transactions | 10 minutes | 25 ms / 100 ms |
| `cargo make k6-tip` | 750 RPS of new blocks, logs, receipts and balances | 10 minutes | 25 ms / 100 ms |
| `cargo make k6-stress` | 500 to 2,000 RPS of both | 9 minutes | 50 ms / 200 ms |
| `cargo make k6-stress-extreme` | Up to 12,500 RPS | 9 minutes | 50 ms / 200 ms |
| `cargo make k6-stress-ultra` | 25,000 RPS | 5 minutes | 5 s / 10 s |

A test also fails with too many errors, 1 % in most of them.

The devnet has a new block every 12 seconds, so there are only about 50 after ten minutes. Almost everything comes from the cache then, and the answers are small. **So these tests show that Prism works under load, and not how fast it is.**

| Variable | Default | Description |
|---|---|---|
| `PRISM_URL` | `http://localhost:3030` | Where Prism runs |
| `EXECUTOR` | `load` | `smoke`, `load`, `stress` or `spike` for `historical-load.js` and `tip-of-chain.js`, see `lib/config.js` |
| `RANDOM_SEED` | - | The same random numbers in every run |

If there are many errors, check the nodes with `cargo make devnet-health`, and the log of Prism.

## Files

```
k6/
├── bench.mjs              # Runs the benchmark
├── scenarios/
│   ├── benchmark.js       # Requests of the benchmark
│   ├── smoke.js           # Devnet tests
│   ├── historical-load.js
│   ├── tip-of-chain.js
│   └── stress.js
├── lib/                   # Shared by the devnet tests
└── results/               # Not in Git
```
