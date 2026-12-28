# Upstream Router Documentation

**Module**: `crates/prism-core/src/upstream/router/`

## Overview

The upstream router module decides which upstream answers a request. The `SmartRouter` selects a strategy based on the configuration: consensus, scoring, hedging or response time. If an upstream fails, it sends the request to the next one.

## Architecture

### RoutingContext

**Location**: Lines 24-87 in router/mod.rs

```rust
pub struct RoutingContext {
    pub load_balancer: Arc<LoadBalancer>,
    pub scoring_engine: Arc<ScoringEngine>,
    pub consensus_engine: Arc<ConsensusEngine>,
    pub hedger: Arc<HedgeExecutor>,
    pub chain_state: Arc<ChainState>,
}
```

The `RoutingContext` aggregates all dependencies needed for routing decisions, avoiding the need to pass multiple parameters to each router method.

**Helper Methods**:

#### get_capable_upstreams()

**Location**: Lines 61-81

Returns healthy upstreams filtered by block availability if the request targets a specific block number. The height of an upstream comes from health checks, new heads and its answers.

If no upstream is known to have a block that should exist, all of them are asked with `eth_blockNumber`, at most twice per second, and the first one that has it is used. An upstream that lags behind would answer `eth_getLogs` with an empty list instead of an error. If none has the block, all healthy upstreams are returned (prevents spurious errors during reorgs). The exception is `eth_getLogs` for a block that exists, which means that it is not above the chain tip, or that any configured upstream has already had it, even one that is down now: the upstreams are asked once more after 500 ms, and if still none has the block, the result is empty and the client gets the error -32000 "block N is not available from any provider yet, try again". Upstreams that should be avoided at the moment come last, see [Failover](#failover).

```rust
let capable = ctx.get_capable_upstreams(request).await;
```

#### has_healthy_upstreams()

**Location**: Lines 84-86

Quick check for upstream availability without filtering.

```rust
if !ctx.has_healthy_upstreams().await {
    return Err(UpstreamError::NoHealthyUpstreams);
}
```

## Failover

**Location**: `route_with_failover()` in `router/smart.rs`

With scoring and with response-time selection, a request that an upstream cannot answer is sent to the next one. Clients only see an error if all attempts fail.

- At most 3 upstreams are tried for one request, each of them once
- If the request is about a certain block, the upstreams that are known to have it come first. If they fail, the others are asked for their height, and those that have the block by now are tried as well
- Each upstream has its own timeout for the method, see [Upstream Endpoint](./upstream_endpoint_health.md#single-request). After 45 seconds, no further upstream is tried
- If all attempts fail, the client gets the last error. An error about data or ranges that an upstream does not serve is preferred, because the client can react to it, for example with a smaller range

| Error | Next upstream | Counts towards the circuit breaker and the score |
|-------|---------------|--------------------------------------------------|
| Connection error, invalid response, an answer that cannot be unpacked | Yes | Yes |
| HTTP errors, also 401, 403 and 404 | Yes | Yes |
| HTTP 403 or 404 with a JSON-RPC error that says that the method is not offered, such as `-32601` or "method is not available" | Yes | No |
| JSON-RPC `-32603` and messages such as "internal server error" | Yes | Yes |
| Timeout of a cheap method, such as `eth_blockNumber` or `eth_getBlockByNumber` | Yes | Yes |
| Timeout of other methods, such as `eth_call` or `eth_getLogs` | Yes | Score only. The upstream is avoided for 5 seconds, and a health check finds out if it still works |
| HTTP 429, JSON-RPC `-32005` or messages about a rate limit | Yes | No. The upstream is avoided for 5 seconds, and its throttle rate rises |
| Reverts and invalid parameters | No | No |
| Rejected transactions: not enough funds, nonce too low, already known | No | No |
| `eth_simulateV1`: simulated blocks or transactions that are not valid (`-38010` to `-38025`, except for `-38011`) | No | No |
| `eth_simulateV1`: a limit of the provider (`-38026`), or a nonce that is too high (`-38011`), because the provider may lag behind | Yes | No |
| Data, ranges or methods that the upstream does not serve, such as "header not found", "missing trie node", "query returned more than 10000 results" or "method not found". The error code does not matter, because some providers use `-32600` or `-32602` for their limits | Yes | No |
| Other JSON-RPC errors, for example that a provider wants an address in `eth_getLogs` | Yes | No |
| Prism's own limit for concurrent requests | No | No |
| A successful answer larger than `max_response_size_mb` in `[upstreams]` | Only if the result of the method is always small, such as `eth_getBalance` or `eth_sendRawTransaction`. For others, such as `eth_getLogs`, the next answer would be just as large | No |

An upstream that is avoided still gets requests if there is no other one.

Errors that depend on the request do not count towards the circuit breaker, because a single client could take all upstreams out of rotation with them. The exception is `-32603`, which providers use for their own failures.

### Missing Data

**Location**: `with_second_opinion()` in `router/smart.rs`

An upstream that lags behind or lacks old data answers `null` for blocks, transactions and receipts that exist. If the answer to `eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_getTransactionByHash`, `eth_getTransactionReceipt` or `eth_getBlockReceipts` is `null`, one other upstream is asked. It has 5 seconds. If it does not have the data either, fails or takes too long, the client gets `null`.

Blocks above the known chain tip are not looked up twice, and tags only for `eth_getBlockReceipts`. With consensus, the setting for empty answers applies instead.

### Newest Block

**Location**: `with_newest_block()` in `router/smart.rs`

An upstream that lags behind answers `eth_blockNumber`, and `eth_getBlockByNumber` and `eth_getBlockReceipts` with `latest`, with an old block. Clients would see new blocks late, and the chain would go back and forth between upstreams of different height. So the answer is compared to the newest block that a healthy upstream is known to have, from health checks, WebSocket notifications and earlier answers. If the answer is older:

- `eth_blockNumber` returns the number of the newest block. No additional request is sent
- For `latest`, the newest block, or its receipts, are requested by its number from an upstream that has it. The first answer is kept if that fails, takes longer than 5 seconds or finds nothing

The newest block is never above the chain tip, so it goes down with a reorg as soon as Prism has noticed the reorg. A block that only an unhealthy upstream has does not count. With consensus for the method, its result is not changed.

`eth_getLogs` up to the newest block, so with `latest` or `pending` as `toBlock` or without a `toBlock`, goes to an upstream that has the newest block. One that lags behind would return the logs it has without an error. The same applies to a `toBlock` above the newest block. With consensus, it is the newest block that `min_count` upstreams have.

Other methods with `latest`, for example `eth_call` and `eth_getBalance`, still use the newest block of the upstream that answers. Their answers do not show which block that was. The same applies to `eth_getBlockReceipts` if the block has no transactions.

### Transactions

**Location**: `router/transactions.rs`

Two requests have their own rules, whatever is configured for consensus, scoring and hedging. The reason is that a pending transaction is only known to the upstreams that got it.

**`eth_sendRawTransaction`** is sent to one upstream. If this fails, it is sent to the next one, as described above. This is safe, because a chain executes a signed transaction only once. But if the first upstream accepted the transaction and only its answer was lost, the next one refuses it. Prism then finds out if this is an error for the client:

| Result | Answer |
|--------|--------|
| "already known" | The hash of the transaction, as after a successful request |
| "nonce too low" | The hash if any upstream has this transaction. Otherwise the error, because another transaction used the nonce |
| All upstreams failed, for example with a timeout | The hash if any upstream has the transaction. Otherwise the error |
| Other errors, such as "insufficient funds" | The error |

So a client can send the same transaction again if it got no answer. Prism calculates the hash itself for the transaction types 0 to 4. For other types, which some chains have, the client gets the error of the upstream.

Prism does not select upstreams for privacy: if one of them does not publish transactions, but others do, any of them can get the transaction. Blob transactions can exceed the limit of 1 MB for a request.

**`eth_getTransactionCount` with `pending`** is sent to all healthy upstreams, and the client gets the highest number. An upstream that does not know the last transaction of the account yet would answer with a number that is too low, and the next transaction with this nonce would replace the last one or be refused. After the first answer, the others have 1 second. With other blocks, one upstream is asked.

## SmartRouter

**Location**: `crates/prism-core/src/upstream/router/smart.rs`

The `SmartRouter` automatically selects the best routing strategy based on request characteristics and configuration. It implements a priority-based decision tree that maximizes data integrity while maintaining performance.

### Routing Priority Order

**Location**: Lines 256-285 in smart.rs

```
1. Consensus (if required for method)
   ↓ (not required)
2. Scoring-based selection (if enabled)
   ↓ (disabled)
3. Hedged requests (if enabled and scoring disabled)
   ↓ (disabled)
4. Simple response-time selection (fallback)
```

### Priority 1: Consensus Routing

**Location**: Lines 28-72 in smart.rs

Used when the request method requires consensus validation (e.g., `eth_getLogs`, `eth_getBlockByNumber`).

**Algorithm**:
1. Get capable upstreams for the request. If fewer than `max_count` are known to have the block, ask the others for their height, until there are enough. Once there are `min_count`, this takes at most half a second. Healthy upstreams that were not asked are the last reserves
2. Execute consensus across multiple upstreams, and ask further ones if some fail or do not agree
3. Wait for quorum agreement
4. Record success for all agreeing upstreams
5. Extract and record block numbers
6. Return consensus response, with an `agreement` that says if it may be cached

**When Active**:
- `consensus.enabled = true`
- Request method in `consensus.methods` list

**Example Flow**:
```
eth_getLogs request
    ↓
Check: requires_consensus("eth_getLogs") → true
    ↓
Query 3 upstreams in parallel
    ↓
Response A, B, C
    ↓
2 match (A == B) → Consensus achieved
    ↓
Return A, penalize C
```

### Priority 2: Scoring-Based Selection

**Location**: Lines 74-138 in smart.rs

Used when scoring is enabled to select the best-performing upstream based on composite scores.

**Algorithm**:
1. Get capable upstreams for the request
2. Select top-N upstreams by score
3. Pick best from top-N using `LoadBalancer`
4. Send the request and record metrics based on the outcome
5. If the upstream failed, continue with the next one, see [Failover](#failover)
6. Return response

**When Active**:
- `scoring.enabled = true`
- Consensus not required for this method

**Scoring Factors**:
- Latency (P90)
- Error rate
- Throttle rate
- Block lag
- Total requests

**Example Flow**:
```
eth_call request
    ↓
Check: scoring.enabled → true
    ↓
Get ranked upstreams: [Alchemy: 95.2, Infura: 87.1, QuickNode: 76.5]
    ↓
Select from top 3
    ↓
Route to Alchemy
    ↓
Record latency: 120ms
```

### Priority 3: Hedged Requests

**Location**: Lines 140-189 in smart.rs

Used when hedging is enabled to improve tail latency by sending backup requests if the primary is slow.

**Algorithm**:
1. Get capable upstreams for the request
2. Execute hedged request strategy
3. Send primary request
4. If primary exceeds P95 latency, send hedge to backup
5. Return first successful response
6. Record metrics for primary upstream

**When Active**:
- `hedging.enabled = true`
- Scoring is disabled
- Consensus not required for this method

**Example Flow**:
```
eth_getBalance request
    ↓
Check: hedging.enabled → true
    ↓
Send to Infura (primary)
    ↓
Wait P95 latency (180ms)
    ↓
Primary not complete → Send hedge to Alchemy
    ↓
Alchemy responds first (150ms total)
    ↓
Cancel Infura, return Alchemy result
```

### Priority 4: Simple Response-Time Selection

**Location**: Lines 191-246 in smart.rs

Fallback strategy when all other approaches are disabled or not applicable.

**Algorithm**:
1. Get next upstream by response time
2. Send request with timeout
3. Record metrics
4. Return response

**When Active**:
- All other strategies disabled
- Always available as fallback

### Routing Decision Flow

```
┌─────────────────────────────────────────────────────────────────┐
│                         SmartRouter                              │
└────────────┬────────────────────────────────────────────────────┘
             │
             ▼
      ┌─────────────┐
      │  Request    │
      └──────┬──────┘
             │
             ▼
    ┌────────────────┐
    │ Has healthy    │───No───► Return NoHealthyUpstreams
    │ upstreams?     │
    └────────┬───────┘
             │ Yes
             ▼
    ┌────────────────┐
    │ Requires       │───Yes──► route_with_consensus()
    │ consensus?     │
    └────────┬───────┘
             │ No
             ▼
    ┌────────────────┐
    │ Scoring        │───Yes──► route_with_failover()
    │ enabled?       │
    └────────┬───────┘
             │ No
             ▼
    ┌────────────────┐
    │ Hedging        │───Yes──► route_with_hedge()
    │ enabled?       │
    └────────┬───────┘
             │ No
             ▼
    ┌────────────────┐
    │ Response time, │
    │ with failover  │
    └────────────────┘
```

### Configuration-Driven Routing

The SmartRouter's behavior is entirely configuration-driven:

```toml
# Enable consensus for critical methods
[consensus]
enabled = true
methods = ["eth_getLogs", "eth_getBlockByNumber"]

# Enable scoring for intelligent selection
[scoring]
enabled = true
weights.latency = 8.0
weights.error_rate = 4.0

# Enable hedging for tail latency
[hedging]
enabled = true
latency_quantile = 0.95
```

### Example Routing Scenarios

#### Scenario 1: All Features Enabled

```toml
[consensus]
enabled = true
methods = ["eth_getLogs"]

[scoring]
enabled = true

[hedging]
enabled = true
```

**Routing**:
- `eth_getLogs` → Consensus (priority 1)
- `eth_call` → Scoring (priority 2)
- Other methods → Scoring (priority 2)

#### Scenario 2: Scoring Only

```toml
[consensus]
enabled = false

[scoring]
enabled = true

[hedging]
enabled = false
```

**Routing**:
- All methods → Scoring (priority 2)

#### Scenario 3: Hedging Only

```toml
[consensus]
enabled = false

[scoring]
enabled = false

[hedging]
enabled = true
```

**Routing**:
- All methods → Hedging (priority 3)

#### Scenario 4: Simple Fallback

```toml
[consensus]
enabled = false

[scoring]
enabled = false

[hedging]
enabled = false
```

**Routing**:
- All methods → Simple (priority 4)

## Block Availability Filtering

### extract_requested_block()

**Location**: Lines 115-150 in router/mod.rs

Extracts the requested block number from a JSON-RPC request for block availability pre-filtering.

**Supported Methods**:
- `eth_getBlockByNumber` → First param (block number/tag)
- `eth_getBlockReceipts` → First param (block number/tag, or an object with `blockNumber`)
- `eth_getBalance`, `eth_getCode`, `eth_getTransactionCount`, `eth_call`, `eth_estimateGas`, `eth_createAccessList`, `eth_simulateV1` → Second param (the same)
- `eth_getStorageAt`, `eth_getProof` → Third param (the same)
- `eth_feeHistory` → Second param (newest block of the range)
- `eth_getLogs` → `toBlock` from filter object (uses higher bound)
- Other methods, tags and block hashes → Returns `None` (no block-specific filtering)

**Example**:
```rust
// eth_getBlockByNumber request with params ["0xABCDEF", true]
let block = extract_requested_block(&request);  // Some(11259375)

// eth_getLogs with toBlock: "0x1000000"
let block = extract_requested_block(&request);  // Some(16777216)

// eth_blockNumber (no block param)
let block = extract_requested_block(&request);  // None
```

### Block Parameter Parsing

**Location**: Lines 156-161 in router/mod.rs

Parses block parameter values (hex strings or tags) into block numbers:
- Hex strings (e.g., "0x1000") → Parsed as u64
- Tags (e.g., "latest", "pending") → Returns `None` (no specific block requirement)

### extract_block_number()

**Location**: Lines 169-181 in router/mod.rs

Extracts block number from JSON-RPC responses for metric recording.

**Supported Methods**:
- `eth_blockNumber` → Response value
- `eth_getBlockByNumber` → `result.number` field
- `eth_getBlockByHash` → `result.number` field

## Error Categorization

`record_outcome()` updates the score of an upstream after each request:

```rust
match result {
    Ok(response) => { /* record latency and block number */ }
    Err(e) if e.is_rate_limit() => scoring_engine.record_throttle(upstream_name),
    Err(e) if e.should_penalize_upstream() => scoring_engine.record_error(upstream_name),
    Err(_) => {} // Not the upstream's fault
}
```

**Error Categories**:
- **Rate Limit** → Throttle penalty (exponential)
- **Upstream Errors** → Error penalty (linear)
- **Client Errors** → No penalty (user's fault)
- **Execution Errors** → No penalty (transaction reverted, not upstream issue)
- **Request Errors** → No penalty (data or range that the upstream does not serve, or an error that Prism does not recognize)

## Testing

### Failover Tests

**Location**: `crates/tests/src/failover_tests.rs`

These tests run Prism against providers that fail, hang or limit requests.

### Priority Tests

**Location**: Lines 312-617 in smart.rs

Comprehensive tests verify the routing priority order:

#### test_priority_1_consensus_required_takes_precedence (lines 358-377)

Verifies consensus takes priority when enabled and method is in the consensus list.

#### test_priority_2_scoring_enabled_takes_precedence_over_hedging (lines 418-440)

Verifies scoring takes priority over hedging when both are enabled.

#### test_priority_3_hedging_enabled_takes_precedence (lines 458-471)

Verifies hedging takes priority over simple routing when enabled.

#### test_priority_cascade_documentation (lines 526-563)

Documents and tests the complete priority cascade:
1. Consensus (for consensus methods)
2. Scoring (regardless of hedging)
3. Hedging (only if scoring disabled)
4. Simple (fallback)

#### test_per_method_consensus_configuration (lines 567-583)

Verifies per-method consensus configuration works correctly.

#### test_runtime_config_updates (lines 587-599)

Verifies runtime configuration updates affect routing decisions immediately.

### Running Tests

```bash
# Run all router tests
cargo test -p prism-core router::

# Run priority tests specifically
cargo test -p prism-core router::smart::priority_tests

# Run with output
cargo test -p prism-core router:: -- --nocapture
```

## Usage Examples

### SmartRouter with Full Configuration

```rust
use prism_core::upstream::router::{SmartRouter, RoutingContext};

// SmartRouter automatically selects best strategy
let router = SmartRouter::new();

// Route request (strategy selected based on config)
let response = router.route(&request, &ctx).await?;
```

## Performance Considerations

### SmartRouter - Consensus Mode

- **Overhead**: ~50-200µs (parallel requests + consensus logic)
- **Latency**: Slowest of quorum upstreams
- **Throughput**: Reduced by factor of `max_count`
- **Memory**: ~1KB per concurrent consensus operation

### SmartRouter - Scoring Mode

- **Overhead**: ~10-20µs (score lookup + metric recording)
- **Latency**: Single upstream request
- **Throughput**: Optimal (routes to fastest upstreams)
- **Memory**: ~8KB per upstream (latency tracking)

### SmartRouter - Hedging Mode

- **Overhead**: ~5-15µs (latency tracking)
- **Latency**: Best of primary + hedge (typically P95 → P50)
- **Throughput**: Increased load by ~5-10% (hedged requests)
- **Memory**: ~8KB per upstream (latency tracking)

## Related Components

- **LoadBalancer** (`docs/components/upstream/load_balancer.md`) - Upstream selection
- **ConsensusEngine** (`docs/components/consensus/consensus_engine.md`) - Quorum validation
- **ScoringEngine** (`docs/components/scoring/scoring_engine.md`) - Performance tracking
- **HedgeExecutor** (`docs/components/hedging/hedge_executor.md`) - Tail latency reduction
- **Consensus Configuration** (`docs/components/consensus/configuration.md`) - Consensus settings
- **Scoring Configuration** (`docs/components/scoring/configuration.md`) - Scoring settings
- **Hedging Configuration** (`docs/components/hedging/configuration.md`) - Hedging settings

## References

- **RoutingContext**: `crates/prism-core/src/upstream/router/mod.rs` (lines 24-87)
- **SmartRouter**: `crates/prism-core/src/upstream/router/smart.rs` (lines 1-618)
- **Priority Tests**: `crates/prism-core/src/upstream/router/smart.rs` (lines 312-617)
