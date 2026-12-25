# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Released]

## [Version 0.1.0-alpha.4](https://github.com/prismrpc/prism/releases/tag/v0.1.0-alpha.4)

### Behavior changes
* The RPC server listens on `server.bind_address`. It used to listen on all interfaces no matter what was configured. If other machines or a container's published port need to reach Prism, set `bind_address = "0.0.0.0"`

### Fixed
* The `config.example.toml` in the release archives works as it is. It used to require an API key database that did not exist
* A config section with a missing field uses the default for that field. Prism used to refuse to start, also with the minimal configuration from the README
* The release archives include the license files
* API keys could not be created, listed or checked, because the key database had no `blind_index` and `scope` columns ([#20](https://github.com/prismrpc/prism/pull/20))
* Prism creates the API key database when it does not exist. The Docker image used to stop at the start because of the missing database. A database made with an old `db/init.sql` never worked, move it away to get a new one
* `docker/docker-compose.prod.yml` and its monitoring work from the repository root
* An `eth_getLogs` request ending at the highest possible block number kept a CPU core busy forever. A few of them could stop the server
* Malformed hashes in `eth_getBlockByHash`, `eth_getTransactionByHash` and `eth_getTransactionReceipt` closed the connection, which also lost all other answers of a batch. They now return an error
* A long error page from a provider with special characters could stop the health checks until a restart

## [Version 0.1.0-alpha.3](https://github.com/prismrpc/prism/releases/tag/v0.1.0-alpha.3)

### Behavior changes
* `eth_getLogs` returns an error when the provider fails while Prism fetches the missing part of a range. It used to return an incomplete list
* `eth_getLogs` filters with address lists, topic alternatives, trailing `null` topics or `topicsAnywhere` always go to the provider and are no longer cached
* JSON-RPC batches with more than 1000 requests are rejected with HTTP 400

### Added
* Admin API on a separate port for monitoring and managing Prism. It is off by default and listens on `127.0.0.1:3031` when enabled. Set `admin_token` before using it in production

### Fixed
* `eth_getLogs` could return only the cached part of a range, marked `PARTIAL`. It now returns the complete result ([#15](https://github.com/prismrpc/prism/pull/15))
* Blocks past the chain tip were remembered as empty, so their logs were missing later
* A log cache `chunk_size` other than 1000 could return `FULL` with an empty list
* Logs from replaced blocks could stay in the cache after a reorg

## [Version 0.1.0-alpha.2](https://github.com/prismrpc/prism/releases/tag/v0.1.0-alpha.2)

### patch
* fix release workflow

## [Version 0.1.0-alpha.1](https://github.com/prismrpc/prism/releases/tag/v0.1.0-alpha.1) (2025-12-05)

### major
* initial commit: [`2bdb95d`](https://github.com/prismrpc/prism/commit/2bdb95d)
* Initial public release of Prism RPC Aggregator
* Intelligent request routing with consensus, hedging, and scoring
* Multi-layer caching system with partial range fulfillment
* Load balancing with automatic failover
* API key authentication with rate limiting
* Prometheus metrics and structured logging
* Docker and binary deployment support