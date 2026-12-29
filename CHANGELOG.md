# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [Released]

## [Version 0.7.1](https://github.com/prismrpc/prism/releases/tag/v0.7.1)

### Changed
* Prism gives memory that it does not need anymore back to the system, because it uses the allocator jemalloc now. This matters most with `logs = true` in `[verification]`: in a load test, Prism kept 1.7 GB afterwards, and now 0.5 GB. A server with little to do needs about 17 MB more than before. The Windows build with MSVC still uses the allocator of the system
* To build Prism from source, you also need `make`

### Fixed
* The admin UI and API showed far too little memory for the caches of blocks and transactions, because they assumed fixed sizes. They are now calculated from some of the real entries, and the indexes of the log cache are counted completely

## [Version 0.7.0](https://github.com/prismrpc/prism/releases/tag/v0.7.0)

### Changed
These changes can matter for your setup. Settings in your configuration keep their values, for example `enabled = false` in `[hedging]` from an older `example.toml`:
* Hedging is on by default: if a provider takes longer than usual, Prism also asks a second one and uses the first answer. Before, a provider that did not answer could delay a request by 30 seconds. This sends a few percent more requests to your providers. To turn it off, set `enabled = false` in `[hedging]`. With consensus, hedging is still not used
* The default of `max_concurrent_requests`, the number of requests that Prism sends to providers at the same time, is 1000 instead of 100. If your providers limit parallel requests, set it to a lower value
* Hedging and scoring work together: scoring selects the providers, and hedging asks a second one if the first takes too long. Before, scoring turned off hedging

### Fixed
* Hedging also works for a provider that was not used yet, or not in the last five minutes. It gets `max_delay_ms` to answer then, 2 seconds by default
* `prism-server --version` prints the version. It used to start the server

## [Version 0.6.0](https://github.com/prismrpc/prism/releases/tag/v0.6.0)

### Changed
Most of this version fixes bugs. These changes can matter for your setup, with details below:
* Outages of the providers have the HTTP status 502, 503 or 504, and not 400 anymore
* Connections without a request are closed after 120 seconds. If a load balancer in front of Prism keeps them open for longer, set its limit below this
* The answers of a batch together can have at most `max_response_size_mb`, 512 MB by default
* In the admin API, a new `url` of a provider removes its old WebSocket URL, unless the request has a `wsUrl`. Adding or changing a provider also checks it, which takes up to 10 seconds
* `prism-cli auth` uses the `database_url` of the configuration
* In `docker/docker-compose.prod.yml`, Grafana and Prometheus only accept connections from the same machine
* Alerts and charts for errors can go up, because failed requests that were missing in the metrics now count
* The Linux binaries need glibc 2.28 instead of 2.38, so they run on older systems

### Fixed
* With `logs = true` in `[verification]`, the answer to `eth_getLogs` could contain logs from two chains for a short time after a reorg: for some blocks those of the old chain, and for others those of the new one. This happened if some of the blocks were still in the cache, or if the providers did not agree yet. Now Prism makes sure that each block follows the one before it, and requests the ones that do not fit again. Without a reorg, this needs no additional requests. Without `logs = true`, one provider answers for all new blocks, so this did not happen
* "Blocks behind" in the admin UI showed up to 5 blocks for providers that were not behind, because it compared the newest block with the last health check of the provider, which can be a minute ago. It now shows how far the provider was behind when it reported its block. The same applies to `blockLag` in the admin API
* `eth_getLogs` up to `latest`, without `toBlock`, or with a `toBlock` above the newest block could go to a provider that lags behind. It returned the logs it had without an error, so the logs of a block that `eth_blockNumber` had already returned could be missing. Now a provider that has the newest block is asked. With consensus, this is the newest block that `min_count` providers have
* If a provider returned no logs for old blocks, for example because it does not keep their receipts, Prism took this for a reorg and removed the correct logs from the cache. For finalized blocks, it now asks another provider, and uses the answer that contains the cached logs
* If a provider got new blocks while it answered `eth_getLogs`, these blocks could be cached as blocks without logs. This needed a provider that was far behind
* A client could take providers out of use for everyone with a request id that they do not support, for example `1.5`, because their answer looked like a failure. Prism now uses its own ids. An id that is not a string, a number or `null` is an error
* The answers of a batch had no limit together, so a small request could use up the memory of the server. `max_response_size_mb` in `[upstreams]` now also applies to a whole batch. The requests after that get an error with code -32602, and are not sent to a provider
* Connections without a request are closed after 120 seconds. They stayed open forever before, also if the client was gone. If a load balancer in front of Prism keeps connections open for longer, set its limit below this
* With many API keys, each one was verified again every minute, which needs 64 MB of memory and a lot of time. This is now only done once for each key, and for at most four keys at the same time
* An API key worked for up to a minute after its expiry date
* A transaction without a request id was not sent, but Prism answered with a success status. It is sent now, still without an answer
* A provider of another chain was used although Prism had noticed it, so clients could get data of the wrong chain. It gets no requests now, as long as another provider has the configured chain. A disabled provider of another chain can no longer be enabled in the admin API
* A provider that reported a much too high block number set the newest block for everyone. Prism now compares the providers. If two others are at about the same height, one that is more than 10,000 blocks above them gets no requests until this changes. With only one other provider, its blocks are used if the other one has had no new block for two minutes
* After a reorg, a provider that had not noticed it yet could put a replaced block into the cache again, where it stayed. This needed a reorg that also replaced the block before the new one
* A replaced block that was requested by its hash with full transactions could overwrite the transactions of the current block in the cache
* The admin API shows the URL of a provider without its API key. If a client sent this URL back, for example to change the weight, it replaced the real one, and the key was lost. Now the real URL stays. Other URLs with hidden parts are an error, also in the configuration file
* An API key with the scope `admin` or `full` could read the `admin_token` in a configuration export with `includeSecrets=true`, and so keep its access after it expired or was revoked. The token is now hidden from API keys. If you gave such a key to someone else, change the token
* Configuration exports with secrets are in the audit log, with the address of the client and the name of the API key
* If the configuration could not be loaded, the error could contain an API key or the `admin_token`, because it showed the line of the file or the value. It now has the position or the name of the setting instead
* `prism-cli auth` did not use the `database_url` of the configuration. In the wrong directory, it created a new, empty database without a message, so new keys did not work and existing ones could not be revoked. It now reads the same configuration as the server and prints which file it uses. Only `auth create` creates a new database, with a warning
* The Linux binaries did not start on Debian 12, Ubuntu 22.04, RHEL 9 or Amazon Linux 2023, because they needed glibc 2.38. They now need glibc 2.28 from 2018. The Docker image and the musl binary were not affected
* `docker/docker-compose.prod.yml` with `--profile monitoring` made Grafana with the password `admin` and Prometheus without a login available to other machines. Both now only accept connections from the same machine. If you used it on a server, change the password in Grafana
* The `docker run` command in the deployment guide did not work for users with another ID than 1000, for example root, because Prism could not create the key database
* `cargo make cli-config-generate` replaced `config/config.toml` without asking. It now writes to `config/sample.toml`
* A new release was visible before its files, so for some minutes the download link in the README did not work. It is now published when everything is built
* The error rate stayed at 0% if all providers answered with an error, for example because their quota was used up, so the alert for it did not fire. These requests now count as failed. Errors that the request itself caused, such as reverted calls, do not
* Requests with invalid parameters counted as failed, so one client with a mistake could cause an alert. They are not counted anymore, like other invalid requests
* Requests that ended while they waited for others to finish were missing in the metrics. They now count as failed. The same applies to requests whose client closed the connection after more than 3 seconds, also in the statistics of API keys
* The average time to answer in the admin UI was much too high if there were many fast and few slow requests. It now includes every request. The number of requests and the hit rate in the same place are complete under load as well
* The page of a provider in the admin UI only showed calls whose answer was used. It now includes calls that failed or were reverted, with the new metric `rpc_upstream_call_duration_seconds`. The chart for the time to answer is empty for the time before the update
* The WebSocket URL of a provider that was added in the admin UI could not be changed. After a change of its URL, Prism still used the old one, which can have another server or an old API key. There is a field for it now, and `wsUrl` in `PUT /admin/upstreams/{id}`. If only the URL changes, the old WebSocket URL is removed. `null` removes it as well
* Admin UI: a second new API key replaced the first one on the page, although each can only be seen once. The button for the new one said "Copied" already
* Admin UI: if the browser was offline, the page stopped to update without a message, although Prism can be on the same machine. Actions that were cancelled in this time were sent later
* Admin UI: errors were hidden once a page had shown something, so a provider that was deleted in the meantime still looked healthy
* Admin UI: the share of the cache on the overview looked as if it was for all requests. It is for blocks, transactions, receipts and logs, and says so now. The time range can be chosen as well if there were none of these requests in this time
* Admin UI: times such as "just now" did not change while the page was open
* Admin UI: "End the pause" said that a provider gets requests again, also if it was still down. `PUT /admin/upstreams/{id}/circuit-breaker/reset` now returns `healthy`
* Admin UI: "Pause updates" did not stop all updates of the logs, and further entries could appear twice. Small request rates were shown as 0/s. The choice of methods for an API key was lost after a switch to all methods. Screen readers did not say the values of the charts
* The configuration export has the current weights of all providers
* If no provider could answer a request, Prism returned the HTTP status 400, which means that the request was wrong. Clients and load balancers then did not try it again. The status is now 503 if no provider is available, 504 if they took too long, 502 if they failed or do not agree, and 500 for an error in Prism. The JSON-RPC error stays the same
* A provider that got no requests because of its errors could stay unused for up to two health checks after it worked again, instead of `circuit_breaker_timeout_seconds`
* A Besu node could be taken out of use by requests for old blocks, because "World state unavailable" counted as a failure of the node. The same applies to providers that refuse old blocks with HTTP 403. Another provider is asked, as for other nodes without old data
* A provider that was added, renamed, turned on or got a new URL was shown as healthy for up to two health checks, also if it did not work. If all providers were down, this also ended the alert, and `/health` returned 200. It is now checked at once
* If Prism could not write its files, for example because the disk was full, changes of providers and alert rules looked as if they were saved, but were undone by a restart. The admin UI now shows a warning, and the answers of the admin API have `unsavedChanges`
* With `[scoring]`, one provider got nearly all requests for the first minutes, and new providers got none, until the health checks had collected `min_samples` answers. The fastest one is now used until there are scores, and providers without a score get a share of the requests
* With `[hedging]`, errors and long waiting times of a provider were missing in its statistics, or counted for the backup that answered instead
* `rpc_health_check_duration_seconds` had the duration of the last request instead of the health check. It now has the real one, and nothing if the provider was not asked
* The memory shown for the log cache only had its indexes, and not the logs, which need much more. The admin UI and API now show both. The maximum is gone, because all logs of the newest `retain_blocks` blocks are kept, however many there are
* Charts for 7 days and longer only had 5 minutes of every hour, so they did not show what happened in the other 55. Each point is now the average since the one before
* The hit rate of the block cache also counted Prism's own lookups for new blocks as misses, so it was far too low with few requests. Requests for full transactions counted as hits if only the block was cached. Now it only has what clients requested, and whether the cache could answer it

## [Version 0.5.0](https://github.com/prismrpc/prism/releases/tag/v0.5.0)

### Added
* Optional light client for Ethereum mainnet. It proves which blocks are part of the chain, with the signatures of Ethereum's validators, and Prism compares the blocks, transactions and block receipts of all providers with them. A provider can then no longer invent a block, or return one that was replaced, once the block is proven. This takes about 12 seconds for a new block. When it starts, it also proves the blocks of the last 27 hours. If the block of a provider is not the proven one, other providers are asked. For finalized blocks, the client gets an error if none has the right one. It is a part of Prism, so there is no other program to run. It needs a beacon node, by default a public one, and a new version of Prism for each hard fork. `eth_call` is not proven, and balances, single receipts and logs only with the settings below. Turn it on with `enabled = true` in the new section `[light_client]`. See [light client](docs/components/light-client/README.md)
* Balances, nonces, contract code and storage can be proven as well, with `state_proofs = true` in `[verification]` and the light client. Prism then requests them with `eth_getProof`, and checks the proof against a proven block. A wrong value is never used. If no provider has a proof, the request is answered as before. `latest` is the newest proven block then, about 12 to 24 seconds behind. See [state proofs](docs/components/light-client/README.md#state-proofs)
* Single receipts and logs can be compared with their blocks, with `receipts = true` and `logs = true` in `[verification]`. For logs, Prism then takes them from the receipts of the blocks, so a provider cannot change or leave out one. This needs more requests to providers, so both are off by default. Requests for the logs of more than `max_log_blocks` blocks (100 by default) are answered as before. See [single receipts and logs](docs/components/verification/README.md#single-receipts-and-logs)
* `compare_hashes = true` in `[consensus]` saves traffic. For blocks with full transactions and the receipts of a block, one provider sends the content, which Prism compares with the hash of the block, and the others only confirm this hash. If anything does not match, whole answers are compared as before. It is off by default. See [`compare_hashes`](docs/components/consensus/configuration.md#compare_hashes-bool)
* `rpc_checked_requests_total` counts requests with these checks, with the labels `method` and `outcome` (`checked`, `not_checked` or `wrong`)
* `rpc_light_client_block` shows the newest block that is proven, with the label `kind` (`head` or `finalized`). `rpc_answer_checks_total` has the new value `chain` for `check`

### Changed
* In the library, `AppConfig` has the new field `light_client`, `ConsensusConfig` the new field `compare_hashes`, `VerificationConfig` the new fields `state_proofs`, `receipts`, `logs` and `max_log_blocks`, `Check` the new variants `Chain` and `State`, and `UpstreamError` the new variant `NoMatchingAnswer`

### Fixed
* New blocks were sometimes not loaded in advance, because a provider announces a block over WebSocket a moment before all of its servers have it. The log then said that the provider returned another block. Prism now asks again for up to four seconds

## [Version 0.4.0](https://github.com/prismrpc/prism/releases/tag/v0.4.0)

### Added
* `max_response_size_mb` in `[upstreams]` limits the size of the answers that Prism reads from providers, 512 MB by default. Compressed answers count with their unpacked size. Before, Prism read answers of any size. The client gets an error with code -32602 instead of a larger answer, and the provider stays in use. Processing an answer takes several times its size, so set a lower limit on servers with little memory. `config/docker.toml` sets 128 MB, which fits the memory limit of 2 GB in `docker/docker-compose.prod.yml`
* Prism warns at the start about settings in the configuration file that it does not know, with their full path, for example `upstreams.providers[0].wieght`. A misspelled setting or section was ignored before. `prism-cli config validate` shows the same warnings, and fails with the new option `--strict`. Environment variables are not checked, because Kubernetes sets some that start with `PRISM_`
* Text values in the configuration file can contain environment variables, for example `https_url = "https://eth-mainnet.g.alchemy.com/v2/${ALCHEMY_KEY}"`. API keys do not have to be in the file anymore. A missing or empty variable is an error. Logs, the admin API and `prism-cli config show` contain URLs with the name of the variable instead of the value. Other settings such as names are shown with the value, so do not put secrets into them. If a value in your file already contains `${`, write `$${` instead
* `eth_getBlockReceipts`, which returns all receipts of a block with one request. The block can be a number, a tag or a hash. If a provider answers `null`, another one is asked, as for single receipts
* `eth_getBlockReceipts` is answered from the cache if Prism has the block and the receipts of all its transactions. With a WebSocket connection to a provider, this is the case for new blocks. Otherwise the receipts are cached when a client requests them by number or hash, provided that the block itself is in the cache because it was requested by its number. They then also serve `eth_getTransactionReceipt`, and `eth_getLogs` if they were requested by number and the block is deep enough below the newest one (`safety_depth` of the log cache, 12 by default). Requests with a tag such as `latest` always go to a provider
* For `latest`, `eth_getBlockReceipts` returns the receipts of the newest block that a healthy provider has, as `eth_getBlockByNumber` does with the block. The exception is a provider that lags behind and whose newest block is empty: its empty list is returned
* `eth_getProof`, `eth_createAccessList`, `eth_simulateV1` and `eth_blobBaseFee`. Except for `eth_blobBaseFee`, they are sent to a provider that has the requested block. Failed calls in a simulation reach the client as the provider reports them
* API keys without a list of allowed methods can use the new methods as well. Each request counts as one, although `eth_simulateV1`, `eth_getProof` and `eth_getBlockReceipts` can be expensive for a provider. Keys with a list do not get the new methods by themselves
* Prism counts the calls that it really sends to each provider, with every retry, hedged request, consensus request and health check, and the new blocks it loads for the cache. `rpc_upstream_calls_total` has the labels `upstream`, `method` and `reason` (`client`, or `internal` for calls of Prism itself). The overview of the admin UI shows them next to the received requests, and the list of providers shows them for each provider. In the admin API, they are in `/admin/metrics/kpis` and as `calls` in `/admin/upstreams`
* Consensus asks further providers if one of the first `max_count` fails, refuses the request or does not answer for a while, or if they do not agree. Before, a request could stay without a consensus although other providers could have confirmed the answer. All of them share the limit of `timeout_seconds`, and one request goes to at most twice as many providers as `max_count`
* `rpc_consensus_queries_total` counts the requests with consensus, with the labels `method` and `outcome` (`agreed`, `conflict`, `timing` or `too_few`). If providers contradict each other, there is also a warning in the log with their names
* Prism checks blocks, transactions and the receipts of a block against the block hash. If the content of an answer does not match, up to two other providers are asked, and an answer that matches is used and cached. If there is none, the client gets an answer as before, but it is not cached. Only if another provider had content that matches the same hash before, the client gets an error instead of the wrong content. `strict = true` in the new section `[verification]` returns an error instead of any answer that does not match, and `enabled = false` turns the check off. It is on by default and needs no additional requests as long as the answers match. New blocks that are announced over WebSocket are only stored if they match. The check does not show that a block is part of the chain, and it does not cover `eth_getLogs`, single receipts, `eth_call` or balances. Answers with fields or transaction types that Prism does not know are passed on without a check. See [verification](docs/components/verification/README.md)
* A provider that returned wrong content for a block hash gets a worse score, and is only asked for a minute if there is no other provider. The check never takes a provider out of service. If a chain calculates hashes in another way, the check suspends itself after 3 blocks if two providers agree, or after 10 blocks without any match, but not with `strict = true`
* `rpc_answer_checks_total` counts what was checked, with the labels `upstream`, `check` (a part of the answer, such as `header` or `receipts`) and `outcome` (`verified`, `mismatch`, `wrong`, `differs`, `unchecked` or `suspended`)

### Changed
* **Consensus returns an error if the providers contradict each other.** This is the new default `RejectConflicts` of `dispute_behavior`. Before, the client got the answer of the provider with the highest block. This is still the case if the answers can differ although no provider is wrong: for the latest block, for new blocks, transactions and receipts that a provider may not have yet, and for estimates. A single answer is still accepted if the other providers failed. For the old behavior, set `dispute_behavior = "PreferBlockHeadLeader"`. If your file already contains this line, for example because it is a copy of `config/example.toml`, nothing changes until you replace it with `RejectConflicts`
* With consensus, the cache only keeps what `min_count` providers agreed on. Before, it also kept answers without a consensus, and new blocks with their receipts and logs from the one provider that announced them. With consensus for blocks, which is the default, new blocks are not loaded in advance anymore, so the first request for one takes longer. With fewer than `min_count` working providers, the methods with consensus are not cached
* `eth_getBlockReceipts` is one of the default methods of consensus. If your file has a list of `methods`, add it there. Otherwise its answers are not cached, because they contain receipts and logs that need consensus
* If scoring is enabled, consensus asks the providers with the best scores first. Before, it always used the order of the configuration
* In the library, `DisputeBehavior` has the new variant `RejectConflicts`, and `JsonRpcResponse` the new field `agreement`. `subscribe_to_new_heads` of `UpstreamEndpoint` and `WebSocketHandler` needs the `ConsensusEngine`, which decides if new blocks may be cached. `consensus::validation::select_block_head_leader` is async. The groups in a `ConsensusResult` can contain errors
* In the library, `UpstreamError` has the new variant `HashMismatch`, and `AppConfig` the new field `verification`. `UpstreamManager::update_verification_config` changes the check at runtime
* Prism asks its providers for answers compressed with gzip, and unpacks them. Blocks, receipts and logs arrive much smaller, and nothing has to be configured. Providers that do not compress work as before
* The total number of requests no longer leaves some out under load. This is the number on the overview of the admin UI and in `/admin/metrics/kpis`, and without Prometheus also the one on the traffic page and in `/admin/metrics/request-volume`. Without Prometheus, the numbers for each method can still miss some
* In the library, `HttpClient::send_request` needs a `Call` as its first parameter, which says how the attempts are counted. `HttpClient::calls` returns the totals

### Fixed
* `prism-cli config generate` writes `config/example.toml`, which works without changes. The old file had two settings that do not exist anymore, and two providers that do not work without an API key. The command also creates the directory of the file
* If a provider returns fewer receipts for a new block than the block has transactions, the logs in them do not count as all logs of the block. `eth_getLogs` could miss logs after that
* A block hash with many leading zeros is not taken for a block number when Prism looks for a provider that has the block
* Consensus does not penalize providers for different answers if the request contains `latest` or another tag in an object with `blockNumber`
* A call or a transaction that every provider refuses for the same reason, for example because its fee for blobs is too low, is not sent to further providers and does not count as a failure of the provider
* If a provider does not offer a method, for example because it is not part of the plan, the next one is asked, also if the error has the code of an invalid request (`-32600`). With HTTP 403 or 404, such a refusal does not count as a failure of the provider if the answer is a JSON-RPC error that says so. A wrong API key still counts
* If enough providers agree in consensus that a call reverts, the client gets this error. Before, a single result from another provider won against it. Reverts are compared by their data, because the code and the message depend on the client software
* Consensus does not take harmless differences for a disagreement anymore, so correct providers are not penalized for them: `blockTimestamp` in logs and transactions, `totalDifficulty` in blocks, `yParity` in transactions and `authority` in their authorizations, which only some client software returns, a `blobGasUsed` of zero in receipts of transactions without blobs, fields that are `null` or missing, and upper and lower case in addresses. `ignore_fields` in `[consensus]` adds others. Answers to a method with such fields are only cached if no other method with consensus uses the same data
* Consensus does not penalize a provider that has another block at the same height during a reorg, if the block is at most 12 below the newest one
* If consensus chooses the answer of the provider with the highest block, it uses the newest height that is known, also from WebSocket connections. A provider that lags behind could win before
* With consensus, `latest` for blocks and their receipts returns the newest block that `min_count` providers have, and the same applies to `eth_blockNumber` if it is one of the methods with consensus. Before, providers that lagged behind could agree on an older block, and without an agreement the answer could be a block that only one provider had. If the first answers do not agree on this block, Prism requests it once more by its number. See [the newest block](docs/components/consensus/configuration.md#the-newest-block)
* With consensus, a request for a new block does not wait for the height of other providers if enough of them have the block
* With `prefer_non_empty`, consensus does not wait until the timeout for a provider that cannot change an empty result anymore
* A provider that was excluded from consensus because of `dispute_threshold` can take part again as soon as its URL is changed, or after it was removed and added again

## [Version 0.3.0](https://github.com/prismrpc/prism/releases/tag/v0.3.0)

### Added
* Admin UI at `http://localhost:3031/ui/`, if the admin API is on. It shows how the providers and the cache are doing, and manages providers, alert rules and API keys. The binaries and the Docker image contain it. `ui_enabled = false` in `[admin]` turns it off
* `prometheus_labels` in `[admin]`, for example `{ instance = "prism-1:3030" }`. Charts then only contain the numbers of this server. Without it, the admin API adds up all Prism servers in the same Prometheus

### Changed
* The admin server tells browsers not to show it inside other websites

### Fixed
* The binaries and the Docker image contain the commit and the date of their build. `/admin/system/info` always answered `unknown` before
* `eth_blockNumber` and `eth_getBlockByNumber` with `latest` return the newest block that any working provider is known to have. Before, the answer of one provider was passed on even if it lagged behind, so clients noticed new blocks late, and the chain could seem to go back when another provider answered. With consensus for the method, its result is not changed

## [Version 0.2.1](https://github.com/prismrpc/prism/releases/tag/v0.2.1)

### Added
* `eth_feeHistory` and `eth_maxPriorityFeePerGas`, which wallets use to suggest fees
* `eth_getStorageAt`, which reads the storage of a contract. Like `eth_feeHistory`, it is sent to a provider that has the requested block

### Fixed
* Consensus does not penalize providers for another `eth_gasPrice`. Each provider estimates it in its own way

## [Version 0.2.0](https://github.com/prismrpc/prism/releases/tag/v0.2.0)

### Added
* `eth_call`, `eth_estimateGas` and `eth_getTransactionCount`. They are sent to a provider that has the requested block, and are not cached. Reverts reach the client with their data
* `eth_sendRawTransaction`. A transaction is sent to one provider, and to the next one if that fails. If a provider already has the transaction, the client gets its hash and not an error, so it can safely send it again. API keys without a list of allowed methods can send transactions as well
* `eth_getTransactionCount` with `pending` asks all providers and returns the highest number, because a provider may not know the last transaction of the account yet

### Changed
* Prism does not start with `eth_sendRawTransaction` in `consensus.methods`

### Fixed
* `eth_getBalance` and `eth_getCode` are sent to a provider that has the requested block also if the block is given as an object with `blockNumber` (EIP-1898)

## [Version 0.1.2](https://github.com/prismrpc/prism/releases/tag/v0.1.2)

### Added
* A [roadmap](ROADMAP.md) with the plans for the next version

### Changed
* The name of a revoked API key can be used again. The revoked key is then renamed, for example to `production-api (revoked #12)`, and keeps its usage statistics

### Fixed
* `eth_getLogs` returns an error instead of an empty list if the requested block exists, but no working provider has it. This happened if the only provider with a new block failed, and clients missed events. Prism now gives the others half a second to get the block, and then answers with code -32000, so that the client can try again
* Consensus does not penalize providers anymore if they get a new block, transaction or receipt a bit earlier or later than the others. The same applies to balances, code and logs up to the latest block. Repeated differences could exclude a working provider for a while
* Requests without an id are not answered anymore, as JSON-RPC demands. A single one gets HTTP 204 without a body, and a batch contains no answer for them. They used to get an error
* `/metrics` does not show the state of a provider anymore after it was removed. It looked healthy until a restart. Its counters stay, because queries for rates and totals need them
* All Prometheus queries of the admin API are cached for a minute. Those for errors, methods and hedging were sent with every refresh of the dashboard

## [Version 0.1.1](https://github.com/prismrpc/prism/releases/tag/v0.1.1)

### Added
* `web3_clientVersion`, which some libraries and tools call when they connect. The provider that gets the request answers it
* `prism-cli --version`

### Changed
* Building Prism needs Rust 1.102 (nightly). `rust-toolchain.toml` sets the version, and rustup installs it by itself
* Prism does not start if the file in `PRISM_CONFIG` does not exist. It used to start with example providers that do not work, and without the settings of the file, also those for authentication. `prism-cli config show` and `test-upstreams` report a missing file as well
* All providers must have the same `chain_id`, in the configuration and in the admin API. Otherwise clients could get answers of different chains. Prism also asks each provider for its chain, and logs an error if it is not the configured one
* Prism does not start with `timeout_seconds = 0` for a provider or with `chunk_size = 0` for the log cache, which broke requests
* The two development configurations do not need an API key anymore, so that the commands in the README work
* `GET /admin/logs` rejects timestamps that it cannot read with HTTP 400, instead of returning the logs of all times
* `features` in `GET /admin/system/info` lists only what is enabled

### Fixed
* `request_timeout_seconds` is 90 if the configuration does not set it, as documented. It was still 30 in version 0.1.0, which is as long as a provider may take for `eth_getLogs`. If a provider did not answer such a request, the client got a timeout instead of the answer of another provider
* `eth_getLogs` requests for an address or topic with more than `max_bitmap_entries` logs in 1000 blocks are answered from the cache. They were always sent to a provider. On mainnet this affected `Transfer` events after about 500 cached blocks
* Batches with more requests than `max_concurrent_requests` (100 by default) are answered completely. Many of their requests failed with "too many concurrent requests to upstreams", and so did requests of other clients at the same time. One batch now uses at most half of the limit, and the rest of it waits
* Data of a block that a reorg replaced is not cached anymore if a provider lags behind, or if the reorg happens while a request is running. `eth_getLogs` could answer with logs of the replaced block, also for a wrong address, and receipts, transactions and blocks could be outdated
* `eth_getLogs` requests for the newest blocks are sent to a provider that has them. One that was a bit behind could answer with an empty list, so that a client missed events. If the provider with the requested block fails, others that got the block after their last health check are tried as well
* If a provider does not answer a request because of its own limits or does not offer the method, up to two others are asked. For example, some accept `eth_getLogs` only with an address, or only for small ranges. The client used to get the error although another provider would have answered
* A provider that does not answer is avoided after a client has given up on it, if it had at least 3 seconds. Clients with a short timeout got the same provider with every attempt
* Prism recovers if a test network is reset, or if a provider with another chain is removed. If all providers are below the finalized block in three health checks, Prism empties the cache and starts over. The old chain tip used to stay until a restart
* Requests for logs of old blocks cannot use up the memory anymore. At most about 100,000 logs of blocks older than `retain_blocks` are kept until the next cleanup
* `cleanup_every_n_blocks` works without a WebSocket connection, and `cleanup_interval_seconds = 0` turns the cleanup by time off without an error
* Alert rules for an upstream still work after it was renamed. They never fired again, and open alerts were closed
* The library can connect to `wss://` providers without a default provider for `rustls`. The subscription ended with a panic. The server was not affected
* With hedging, a request does not fail anymore because there is no free connection for the second provider while the first one is still working
* Consensus does not penalize providers for `safe` and `finalized` blocks that are a moment old
* New blocks of providers that send `"error": null` are cached in advance
* Requests that end after `request_timeout_seconds` are counted in `/metrics`
* A key that is revoked at the moment it is checked does not work for another minute
* Changing the allowed methods of a key keeps the daily limits of the other methods
* The usage of an API key covers 7 days if the request does not set `timeRange`, as documented
* The admin API shows charts of providers with spaces and other special characters in their name
* `prism-cli config validate` shows warnings, and `fetch-endpoints --concurrency 0` does not hang

### Security
* Updated dependencies with known vulnerabilities, among them the libraries for TLS, HTTP/2 and JSON
* The API key database uses SQLite with the fix for [RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html). Existing databases work as before
* TLS connections of the server to providers use `aws-lc-rs` instead of `ring`, which `rustls` no longer recommends. They support post-quantum key exchange now
* Every pull request is checked for dependencies with known vulnerabilities, and the released code once a day

### Documentation
* Several examples for consensus had methods that Prism does not support, and the environment variables for hedging were wrong
* `safety_depth` of the block cache and the transaction cache has no effect. It is not in the example configurations anymore
* Not mentioned for version 0.1.0: Grafana needs the environment variable `PROMETHEUS_URL` if it uses the files in `deploy/grafana/provisioning`. In the library, the trait `ApiKeyRepository` has other functions to store usage and limits, and unused functions of the block cache, the transaction cache, `converter` and `ApiKey` were removed

## [Version 0.1.0](https://github.com/prismrpc/prism/releases/tag/v0.1.0)

First release that is not a pre-release. Read the behavior changes before you update from an alpha version, because several settings that had no effect now apply.

### Behavior changes
* `admin_token` is enforced. The admin API used to accept every request, also with a wrong token or none
* The limits of API keys are enforced: allowed methods, rate limit and daily limit. They were stored but never checked. Requests over a limit get HTTP 429 with the JSON-RPC error `-32005`, other methods get HTTP 403 with `-32001`
* Keys created with `prism-cli auth create` without `--methods` were stored with six allowed methods: `eth_blockNumber`, `eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_getTransactionByHash`, `eth_getTransactionReceipt` and `eth_getLogs`. They are now limited to these. To allow more, change the key with the admin API (`PUT /admin/apikeys/{id}`) or create a new one. New keys without `--methods` may use all methods
* Keys created with the admin API were stored with a limit of 10,000 requests per day, which now applies. To remove it, use `prism-cli auth update-limits --name <name> --daily-limit unlimited`. New keys have no daily limit unless the request sets `dailyRequestLimit`
* API keys with the scope `admin` are rejected for RPC requests with HTTP 403
* Prism checks the configuration at the start and stops if it is invalid, for example without providers or with an empty `admin_token`
* JSON-RPC error responses contain the `id` of the request. It used to be `null`
* A block that was requested by hash can belong to an abandoned fork. It is used to answer requests for its number only once a cached block above it names it as its parent
* `prism-cli config show` hides API keys in provider URLs. Use `--show-sensitive` to print them
* The limit of 10,000 blocks for `eth_getLogs` also applies to ranges such as `0x0` to `latest`, as soon as the chain tip is known
* `eth_getLogs` requests for a range with many small gaps in the cache fetch neighboring gaps together. Such answers can have the cache status `MISS` instead of `PARTIAL`
* A failed request is sent to up to two more providers, so it can take longer until a client gets an error
* If a provider answers `null` for a block, a transaction or a receipt, one other provider is asked. Clients that wait for the receipt of a pending transaction therefore cause two requests to providers each time
* `timeout_seconds` of a provider applies as configured, and requests for logs can take 30 seconds. Both used to end after 15 seconds. The timeout includes all retries for the same provider
* The library no longer has `UpstreamManagerConfig::max_retries` and `retry_delay_ms`, which had no effect
* The health check sends one more request to the provider with the highest block, or two if there were several new blocks since the last one
* The chain tip only goes back if a known block was replaced, or if all providers are below it in two health checks. Lower block numbers of slower providers are ignored
* The library no longer has `ReorgManagerConfig::coalesce_window_ms`, `ChainState::update_head_hash` and `ReorgInfo`
* On shutdown, running requests are finished also if the admin API is enabled. After 30 seconds they are cut off. There used to be no limit without the admin API
* If the RPC or the admin server fails, Prism stops with an error code
* `wsConnected` in the admin API shows whether new blocks are received. It used to show whether a `wss_url` is configured
* The library function `PrismRuntime::wait_for_shutdown` handles Ctrl+C and SIGTERM
* `request_timeout_seconds` is enforced. It used to have no effect. A request that takes longer is answered with HTTP 504 and the JSON-RPC error `-32002`. The new default is 90 seconds. **If your configuration sets it to 30, raise it to more than `timeout_seconds` of your providers**, because otherwise a request that times out at one provider cannot be sent to another one
* Prism does not start with `request_timeout_seconds = 0`
* A client has 10 seconds to send the body of a request. After that it gets HTTP 408
* JSON-RPC error codes tell what is wrong: `-32601` for methods that Prism does not support, `-32602` for invalid parameters, `-32600` for invalid requests and `-32700` for invalid JSON. Most of these errors used to have the code `-32603`
* An empty batch is answered with the error `-32600` instead of an empty list
* Responses have either `result` or `error`. They used to have both, one of them `null`
* In the library, `ProxyError::InvalidRequest` is now `InvalidParams`, `UpstreamError::RpcError` has the `data` of the error as a third field, and `handle_rpc` of the server crate needs an `RpcState`
* Durations and batch sizes in `/metrics` are histograms with buckets instead of summaries. Time series with the label `quantile` no longer exist. Use `histogram_quantile` with `rpc_request_duration_seconds_bucket` instead
* Methods that Prism does not support are counted in `/metrics` as `method="unsupported"`
* `timeRange` in the admin API is limited to one year
* Prism does not start with `admin_token = "***"`, which is what a configuration export without secrets contains
* Alert rules for error rate, latency and cache hit rate judge the requests since the last evaluation, normally the last 30 seconds, instead of all requests since the start. Existing thresholds can therefore fire more often. With fewer than 10 requests nothing changes
* An alert rule has at most one open alert. A lasting problem used to create a new one after every cooldown
* Alert rules for an upstream that does not exist, and rates that are not between 0 and 1, are rejected with HTTP 400
* `rpc_upstream_errors_by_type_total` has the name of the provider in the label `upstream` and counts every failed attempt. The label used to be always `upstream`. It is `none` if no provider could be asked
* In the library, `MetricsSummary` and `RpcMetrics` no longer count upstream errors. Use `UpstreamEndpoint::failed_requests`. `MetricsSummary::failed_requests` and `MetricsCollector::request_totals` are new
* The weight of a provider counts. The one with the lowest response time divided by its weight gets the requests. `weight` used to have no effect, so **requests can go to other providers if your weights differ**
* The admin API uses stable IDs for upstreams, a UUID for added ones and the name for configured ones. They used to be positions in the list, and changing or deleting needed another ID
* Upstreams that are added via the admin API are stored in `db/dynamic_upstreams.json` and still exist after a restart. `admin.dynamic_upstreams_file` changes the file, and an empty value turns this off
* `POST /admin/config/persist` always writes to this file. Requests with `path` are rejected, and the response no longer contains `backupCreated`
* `fetch-endpoints` of the CLI writes `[[upstreams.providers]]` sections to `config/upstreams.toml`. It only sets a `wss_url` that Chainlist contains, and `--wss-only` selects endpoints that have one
* `config test-upstreams` of the CLI exits with an error code if a provider does not work
* In the library, `LoadBalancer::get_next_healthy_weighted`, `UpstreamSource` and `DynamicUpstreamRegistry::initialize_config_upstreams`, `is_config_upstream` and `get_source` no longer exist
* `[consensus]`, `[scoring]` and `[hedging]` in the configuration apply. They used to have no effect. **If your configuration enables one of them, Prism now uses it**: consensus and hedging send more requests to your providers. All three are off by default
* Prism does not start with invalid values in an enabled `[consensus]`, `[scoring]` or `[hedging]` section, for example a `min_count` above `max_count` or a method that Prism does not support
* `cache.enabled = false` sends every request to a provider. It used to have no effect
* `metrics.enabled = false` removes `/metrics`. It used to have no effect
* `logging.level` applies if `RUST_LOG` is not set. It used to have no effect. The Docker image no longer sets `RUST_LOG`, so the level from your configuration applies there. Prism does not start with a level other than `trace`, `debug`, `info`, `warn`, `error` or `off`
* `cache.cache_ttl_seconds` and `metrics.prometheus_port` are no longer in the example configurations. They never had an effect, and Prism logs a warning if they are set. `/metrics` is on the port of the RPC server, and the Docker files no longer publish port 9090
* In the library, `cache_ttl_seconds` is an `Option`, and `AppConfig::cache_ttl_seconds()` no longer exists
* `admin.rate_limit_max_tokens = 0` turns the rate limit of the admin API off, as documented. It used to be raised to 1
* In the library, `quorum::find_consensus` needs a function that ranks the upstreams, and scores use the block lag from the time when an upstream reported its newest block

### Added
* Alert rules are stored in `db/alert_rules.json` and still exist after a restart. `admin.alert_rules_file` changes the file, and an empty value turns this off
* `enabled` in the list of upstreams in the admin API, which also contains disabled ones
* `PrismRuntime::shutdown_handle` stops the runtime from another task, and `start_head_subscriptions` keeps the WebSocket subscriptions of all providers running
* `prism-cli auth create --scope` creates keys for the admin API. `auth list` shows scope and methods
* `prism-cli auth stats` shows the usage of each key. It used to print only a heading
* `prism-cli auth update-limits` can change the daily limit, and keeps the limits that are not given
* The admin API can set the limits of a new API key and returns the limits of existing ones

### Fixed
* The example configurations no longer have a WebSocket address for mevblocker, which does not offer one. Prism logged a warning about it every few minutes
* Clients got `null` for existing transactions, receipts and blocks if the provider that was asked did not have them, for example because it only has recent data
* Changes of several upstreams via the admin API at the same time no longer damage the file in which they are stored
* The Grafana panel for circuit breaker transitions shows data
* Documentation: batches go to `POST /`, there is no `/batch`. The names of environment variables are correct, for example `PRISM__SERVER__BIND_PORT`. Lists such as the providers can only be set in the configuration file
* Devnet: the transaction spammer deploys its contract and creates logs, and `devnet.sh` rejects unknown options. `devnet.sh start fork` never had an effect and no longer exists
* Devnet: all nodes follow the chain after `devnet.sh reorg`, and `geth-rpc-1` answers the requests instead of the sealer
* End-to-end tests: the failover and metrics tests check their results, and tests that change the devnet run alone
* `scripts/run-e2e-suite.sh` and `cargo make k6-with-devnet` report failed tests with their exit code
* k6: the scenarios use blocks that exist on the chain, and the spike profile of `tip-of-chain.js` starts
* Consensus: a provider that does not answer no longer turns the agreement of the others into a timeout, and delays it by at most half a second
* Consensus: `PreferBlockHeadLeader` and `PreferHighestScore` select the answer of that provider. The answer used to be random if providers disagreed, also for two against two, which counted as consensus
* Consensus: providers are only penalized if they disagree with a quorum, not after a dispute that nobody won and not for the latest block. `disagreement_penalty = 0` turns the penalty off
* Consensus: `prefer_non_empty` no longer overrules a quorum of empty answers, and `failure_behavior` works as documented
* Consensus: if all providers reject a request, the client gets their error instead of "No healthy upstreams available"
* Scoring: providers no longer get the score 0 on fast chains only because their last health check was a few blocks ago
* Latencies below one millisecond count for scores and percentiles
* `misbehavior_max_log_file_size_bytes` had no effect
* `PRISM_ADMIN__ADMIN_TOKEN` and other documented variables with a single underscore after `PRISM` had no effect. Only `PRISM__ADMIN__ADMIN_TOKEN` did
* Used requests, the time of last use and usage statistics of API keys are recorded
* Revoking or changing an API key with the admin API applies immediately
* `prism-cli auth revoke` and `auth update-limits` report an error if the key does not exist
* A misspelled method name is rejected when a key is created or changed
* If the key database cannot be read, requests get HTTP 503 instead of 401
* Blocks, transactions, receipts and logs from the cache have every field that the provider sent. Fields such as `baseFeePerGas`, `withdrawals`, `size`, `chainId`, `accessList`, `yParity`, `blockTimestamp` and the fields of rollups used to be missing, and `uncles` was always empty
* `value`, `gasPrice`, the fee fields, `r` and `s` of cached transactions have no leading zeros, as the JSON-RPC specification requires
* `eth_getBlockByNumber` and `eth_getBlockByHash` return full transactions from the cache if requested. The cache used to return only hashes
* A transaction that was requested while pending is no longer reported as pending forever
* Cached receipts always include all of their logs. They could lose logs that the log cache had dropped
* A block could be returned without its transactions for a moment while it was being cached, or with the transactions of another block at the same height
* Receipts of blocks removed by a reorganization are dropped from the cache, also if their transactions were not cached
* `max_headers` and `max_bodies` limit the memory of the block cache. It used to grow without limit
* The log, and with it `/admin/logs`, contained the full provider URLs with their API keys, and the password of `prometheus_url`
* `/admin/config/export` without `includeSecrets` contained the admin token and the password of `prometheus_url`
* Keys in provider URLs were shown in the admin API if they were followed by a slash or another path segment, used as username or shorter than 21 characters
* `prism-cli config test-upstreams` printed the API key when a request failed
* `eth_getLogs` accepts `latest`, `pending`, `safe`, `finalized` and `earliest`, a missing `fromBlock` or `toBlock`, and `blockHash`. These requests used to fail
* `eth_getLogs` could leave out logs permanently after a provider that lags behind had answered. Blocks that the provider has not reached are no longer cached as complete
* `eth_getLogs` could return an empty or incomplete list if old blocks were removed from the cache at the same moment
* `eth_getLogs` sent one provider request for each gap in the cache, up to thousands. It now sends at most 6
* Requests for a certain block go to a provider that has reached it, if there is one
* Hedged answers name the provider that sent them. They used to be credited to the first one
* A request that failed at one provider was never sent to another one
* A provider that stopped answering kept getting requests for minutes, because timeouts were not counted as failures
* Ordinary errors such as "header not found", "missing trie node", reverts with data or HTTP 400 counted as failures of the provider. A single client could take all providers out of rotation with them
* Clients get the JSON-RPC error of the provider if it was sent with HTTP 400 or 500, instead of "HTTP error: 400"
* A provider that reported a rate limit remained the first choice. It is now avoided for 5 seconds if there are others
* Reaching Prism's own limit for concurrent requests counted as a failure of the provider
* A cancelled health check stopped all further health checks of that provider
* Blocks that were replaced while the WebSocket connection was down, or without a `wss_url`, were served from the cache until they were evicted. The health check now also finds reorganizations
* A new block with another parent than the known one was not recognized as a reorganization
* A late notification from a slower provider lowered the chain tip and dropped valid blocks from the cache
* Several reorganizations within 100 ms could leave replaced blocks in the cache
* A new block could be cached although it had been replaced while it was fetched, or with the receipts of another block at the same height
* An impossible block number from a provider could stop the handling of reorganizations until a restart
* A WebSocket connection that stopped delivering blocks without being closed was never noticed. Prism now checks quiet connections and connects again
* A rejected `eth_subscribe` was ignored, so no new blocks arrived until a restart
* A provider that closes WebSocket connections right after opening them got about ten new ones per second
* The cache was never cleaned up after `cleanup_every_n_blocks`, only by time
* The `ws_url` of providers added with the admin API was rejected or not used
* Enabling the admin API made a shutdown cut off running RPC requests
* `PrismRuntime::wait_for_shutdown` never returned
* The list of blocks that are being fetched was never cleaned up, and a request that gave up waiting for a block could cause it to be fetched twice
* Current versions of ethers and web3.py rejected every answer, because successful answers contained `"error": null`
* Clients that did not send the body of their request could block the RPC endpoint for all others, up to forever
* The `data` of a provider's JSON-RPC error was removed. It can contain, for example, the block range that the provider suggests for `eth_getLogs`
* Requests without parameters were sent to providers with `"params": null`, which JSON-RPC does not allow
* A body that is not valid JSON is answered with a JSON-RPC error instead of plain text
* With hedging, a slow request was cancelled and sent again to the same provider instead of only asking a second one, so it took longer than without hedging
* With hedging, clients got "No healthy upstreams available" instead of the error of the provider, and a failed request was not sent to another provider if `max_parallel` was 1 or nothing was known about the latency
* With hedging, the first provider in the configuration was always asked first, even if it was the slowest. Its failures were not counted if another provider answered
* Every invented method name was kept in memory and in `/metrics` forever, so that clients could use up the memory
* If nobody read `/metrics`, every request took up some more memory until a restart
* Repeated `eth_getLogs` requests for the newest blocks took up more memory each time and became slower
* The latency charts of the admin API and two Grafana panels were always empty with Prometheus
* The charts for request volume and cache hit rate in the admin API mixed the values of all methods instead of adding them up
* `rpc_circuit_breaker_transitions_total` went up with every health check instead of only when the state changed
* Every query of the admin API was sent to Prometheus, because the cached result was never found
* A very long `timeRange` made requests to the admin API fail
* The rate limiter of the admin API never forgot clients
* Alerts for error rate, latency and cache hit rate came much too late or did not end after a problem was over, and the one for the cache hit rate fired without any requests
* Alerts are resolved when the problem is over, or when their rule is disabled or deleted
* Alerts for upstreams that are down were missed most of the time with the default `circuit_breaker_timeout_seconds`
* An alert rule with the upstream ID that the admin API returns was accepted but never fired
* An alert rule from the admin API can be sent back to change it. This used to fail because of the field `cooldown_seconds`
* The audit log contains alerts that were resolved or dismissed in bulk
* Without Prometheus, the error distribution in the admin API did not show which provider failed
* The Grafana panels for upstream errors and reorganizations, the statistics for hedging and the share of partial cache hits were always empty, because nothing was recorded
* If Prometheus cannot be reached, the admin API says so for the hedging statistics instead of showing zeros
* Changing or deleting an upstream via the admin API could remove a configured one with the same name until the next restart. Names have to be unique now
* An upstream that was disabled via the admin API still got requests
* Changing the weight of an upstream reset its health and circuit breaker
* After resetting its circuit breaker, a recovered upstream got no requests until the next health check
* `POST /admin/config/persist` could overwrite any file that Prism can write, and it failed without a body
* The configuration export ignored the parameters `include_secrets` and `dynamic_only` from its documentation, and contained wrong circuit breaker settings for added upstreams
* `fetch-endpoints` of the CLI replaced `config/config.toml` without asking, and the new file contained no endpoints. An existing file is only replaced with `--force`
* `fetch-endpoints --wss-only` never found an endpoint
* `config test-upstreams` of the CLI accepted error messages and web pages as working providers, and did not notice the wrong chain
* `/admin/system/info` showed a wrong maximum batch size and WebSocket support that does not exist, and `/admin/system/settings` a `keepAliveTimeout` that does not exist
* Empty `eth_getLogs` answers from the cache count as cache hits, and the admin API shows the hit rate of `eth_getLogs`. It was always 0
* When an address or a topic had more than `max_bitmap_entries` logs in 1,000 blocks, each further log wrote an error to the log, thousands within minutes for busy tokens. There is now one warning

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