# Consensus Configuration Guide

**Module**: `crates/prism-core/src/upstream/consensus/`

## Overview

This guide provides comprehensive configuration documentation for Prism's consensus validation system. Consensus configuration controls which RPC methods require multi-upstream validation, how many upstreams to query, and how to handle edge cases like disputes and failures.

## Configuration Structure

### ConsensusConfig


```rust
pub struct ConsensusConfig {
    pub enabled: bool,
    pub max_count: usize,
    pub min_count: usize,
    pub dispute_behavior: DisputeBehavior,
    pub failure_behavior: FailureBehavior,
    pub low_participants_behavior: LowParticipantsBehavior,
    pub methods: Vec<String>,
    pub disagreement_penalty: f64,
    pub timeout_seconds: u64,
    pub ignore_fields: HashMap<String, Vec<String>>,
    pub compare_hashes: bool,
    // and others
}
```

## Field Reference

### `enabled: bool`

**Default**: `false`

Controls whether consensus validation is active globally.

**Values**:
- `true`: Consensus validation enabled for methods in `methods` list
- `false`: All requests use single-upstream routing (consensus bypassed)

**Use Cases**:
- Set to `false` for development/testing environments
- Set to `true` for production deployments requiring data integrity
- Can be toggled at runtime via `update_config()` without service restart

**Example**:
```toml
[consensus]
enabled = true
```

**Performance Impact**:
- When `false`: Zero overhead, behaves as if consensus module doesn't exist
- When `true`: Only affects methods in `methods` list (see below)

---

### `max_count: usize`

**Default**: `3`

How many upstreams are asked at first, in parallel.

The next healthy upstreams are reserves, as many as `max_count` again. They are only asked if they can help:

- One for each upstream that fails, limits its requests or refuses this one, for example because it does not have the old state
- One for each upstream that has not answered after a quarter of `timeout_seconds`, and again after each further quarter
- If all have answered without a consensus, as many as are missing for `min_count`, at least one. This is repeated until there is a consensus or no reserve is left. It does not happen for estimates, because they always differ, and not if the request itself is invalid

If Prism does not know yet that a reserve has the requested block, it first asks for its height. One without the block does not get the request and does not count, and the next one is asked.

All of them share the one limit of `timeout_seconds`. With `failure_behavior = "ReturnError"`, no reserves are asked.

The upstreams are asked in the order of the configuration, or of their score if `[scoring]` is enabled. New ones without a score come first then, so that they get one. Upstreams that reported a rate limit or a timeout shortly before come last.

**Values**:
- Minimum: `1` (but renders consensus pointless)
- Practical minimum: `2` (allows basic validation)
- Recommended: `3-5` (balances validation and overhead)
- With as many upstreams as `max_count`, there are no reserves
- One request never goes to more than twice this number of upstreams

**Trade-offs**:

| max_count | Validation Strength | Latency | Upstream Load | Cost |
|-----------|---------------------|---------|---------------|------|
| 2 | Weak (binary comparison) | Low | 2x | Low |
| 3 | Good (majority possible) | Medium | 3x | Medium |
| 5 | Excellent (strong majority) | High | 5x | High |
| 7+ | Overkill for most use cases | Very High | 7x+ | Very High |

**Example**:
```toml
[consensus]
max_count = 3  # Ask 3 upstreams, and others only if necessary
```

**Recommendations**:
- **DeFi/Financial**: 3-5 (strong validation needed)
- **General Web3**: 3 (balanced)
- **Read-heavy workloads**: 2-3 (minimize overhead)
- **Cost-sensitive**: 2 (minimum viable)

---

### `min_count: usize`

**Default**: `2`

Minimum number of upstreams that must agree for consensus to be achieved.

**Relationship to max_count**:
- Must satisfy: `min_count <= max_count`
- Typical: `min_count = ceil(max_count / 2) + 1` (simple majority)
- Conservative: `min_count = max_count` (unanimous)
- Permissive: `min_count = 2` (any two agree)

**Common Configurations**:

| max_count | min_count | Consensus Type | Description |
|-----------|-----------|----------------|-------------|
| 3 | 2 | Majority | 2 of 3 must agree (50%+) |
| 3 | 3 | Unanimous | All 3 must agree (100%) |
| 5 | 3 | Simple Majority | 3 of 5 must agree (60%) |
| 5 | 4 | Supermajority | 4 of 5 must agree (80%) |
| 5 | 5 | Unanimous | All 5 must agree (100%) |

**Example**:
```toml
[consensus]
max_count = 3
min_count = 2  # Require 2 out of 3 to agree
```

**Recommendations**:
- **High Safety**: Set `min_count = max_count` (unanimous)
- **Balanced**: Set `min_count = ceil(max_count / 2) + 1` (majority)
- **Fault Tolerant**: Set `min_count = max_count - 1` (tolerates 1 failure)

**Validation**:
```rust
assert!(min_count <= max_count, "min_count cannot exceed max_count");
assert!(min_count >= 1, "min_count must be at least 1");
```

---

### `dispute_behavior: DisputeBehavior`

**Default**: `RejectConflicts`

Defines what happens if there is no consensus. That is the case if no answer was given by `min_count` upstreams, and also if two different answers got the same number of votes, for example 2 against 2. Before that, Prism asks [further upstreams](#max_count-usize), if there are any.

If an answer is chosen and the upstreams are equal by the rule below, the most common answer wins, then data over an empty result, then the order of the upstreams. With `prefer_non_empty`, only answers with data are considered if there are any. An error such as a revert is not chosen if there is a result.

Nobody is penalized in a dispute, because nothing shows which upstream is wrong. An answer that was chosen without a consensus is not [cached](#consensus-and-the-cache).

#### DisputeBehavior::RejectConflicts (DEFAULT)

**Description**: Return an error if the answers contradict each other.

**Use Case**: Wrong data costs more than an error, but clients should not get errors only because a block is new

**Example**:
```toml
[consensus]
dispute_behavior = "RejectConflicts"
```

**Behavior**:

| Answers | Result |
|---------|--------|
| Different data for the same block, transaction, receipt or range of logs, however new it is | Error |
| Different blocks at the same height near the tip, because of a reorg | Error. The client can repeat the request, and nobody is penalized |
| Data from one upstream, and `null` from another, for something that is more than 64 blocks old | Error |
| Data from one upstream, and `null` or a pending transaction from another, for something that is at most 64 blocks old | As with `PreferBlockHeadLeader` |
| The request is for `latest`, `pending`, `safe` or `finalized`, or for a block above the known chain tip | As with `PreferBlockHeadLeader`. For the newest block, see [below](#the-newest-block) |
| Estimates and simulations, for example `eth_estimateGas` and `eth_gasPrice` | As with `PreferBlockHeadLeader` |
| Only one answer, because the others failed or do not exist | This answer. See `failure_behavior` and `low_participants_behavior` |

So a client that waits for a new receipt gets `null` or the receipt, and not an error, while the upstreams get the block one after the other.

With `failure_behavior = "UseHighestScore"`, answers that contradict each other are an error as well.

---

#### The Newest Block

Every upstream answers a request for `latest` with its own newest block, and they get new blocks at different times. So for `eth_getBlockByNumber` and `eth_getBlockReceipts` with `latest`, and for `eth_blockNumber`, the answer is the newest block that `min_count` upstreams have. For example, with `min_count = 2` and upstreams at the blocks 101, 100 and 99, it is block 100.

If the first answers do not agree on this block, Prism requests it once more by its number, from the upstreams that have it. This takes at most 5 seconds, and counts as a second query in `rpc_consensus_queries_total`. If they do not agree on it either, the first result stays. This applies to every `dispute_behavior`, except that with `ReturnError` different first answers are an error.

- A block that only one upstream has is not the newest one yet, because nobody confirms it. So `latest` can be behind the first upstream for a moment. `eth_blockNumber` is not one of the default methods with consensus. Without it, it returns the newest block of any upstream, which can be one that `latest` does not return yet. Add it to `methods` if both have to fit together.
- With fewer than `min_count` working upstreams, the answer is the one of the first result.
- An empty list of receipts does not say which block it belongs to, so it stays if the upstreams agree on it.

---

#### DisputeBehavior::PreferBlockHeadLeader

**Description**: Prefer the response from the upstream with the highest block number (most synced to chain tip).

**Use Case**: An answer is more important than being sure about it - assume the most up-to-date node has the correct data

The height of an upstream is the newest block that Prism knows about, from health checks, WebSocket notifications and answers. For a request for the newest block, it is the block in the answer.

**Example**:
```toml
[consensus]
dispute_behavior = "PreferBlockHeadLeader"
```

**Behavior**:
```
Query 3 upstreams, all respond differently:
├─ Upstream A: block 18000000, response X
├─ Upstream B: block 17999990, response Y (10 blocks behind)
└─ Upstream C: block 17999995, response Z (5 blocks behind)

No consensus (each response unique)
→ Select Upstream A (highest block 18000000)
→ Return response X
```

**Advantages**:
-  The most synced node likely has the newest data
-  Handles stale nodes gracefully
-  Works well during network propagation delays

**Disadvantages**:
-  Assumes block number correlation with correctness
-  May select malicious node if it reports high block number

---

#### DisputeBehavior::ReturnError

**Description**: Return an error to the client whenever consensus cannot be reached, whatever the reason. This includes new data that not every upstream has yet, and a single answer because the other upstreams failed.

**Use Case**: Conservative applications that require strong consensus guarantees

**Example**:
```toml
[consensus]
dispute_behavior = "ReturnError"
```

**Behavior**:
```
Query 3 upstreams, all respond differently:
├─ Upstream A: response X
├─ Upstream B: response Y
└─ Upstream C: response Z

No consensus (each response unique)
→ Return Err(UpstreamError::ConsensusFailure)
→ Client receives error
```

**Advantages**:
-  Maximum safety (never returns potentially incorrect data)
-  Forces client to handle consensus failure explicitly
-  Clear signal that data integrity is uncertain

**Disadvantages**:
-  Reduces availability (fails requests that could be valid)
-  May be overly conservative for minor discrepancies
-  Requires robust error handling in clients

**Recommended For**:
- Financial applications where incorrect data has severe consequences
- Critical infrastructure requiring absolute certainty
- Compliance scenarios requiring audit trails of data validation

---

#### DisputeBehavior::AcceptAnyValid

**Description**: Return the most common answer, or the one of the first upstream in the configuration if there is no most common one.

**Use Case**: Performance-focused applications where availability is more important than consensus

**Example**:
```toml
[consensus]
dispute_behavior = "AcceptAnyValid"
```

**Behavior**:
```
Query 3 upstreams, all respond differently:
├─ Upstream A: response X
├─ Upstream B: response Y
└─ Upstream C: response Z

No consensus (each response unique)
→ Return response X (A comes first in the configuration)
```

**Advantages**:
-  Maximizes availability (always returns a response)
-  Tolerates high disagreement rates

**Disadvantages**:
-  No validation benefit (essentially disables consensus)
-  May return incorrect data
-  Defeats purpose of consensus validation

**Recommended For**:
- Non-critical read operations
- Development/testing environments
- Temporary fallback during upstream issues

---

#### DisputeBehavior::PreferHighestScore

**Description**: Use the response from the upstream with the highest score according to the scoring engine.

**Use Case**: Trust the historically most reliable upstream

**Example**:
```toml
[consensus]
dispute_behavior = "PreferHighestScore"
```

**Behavior**:
```
Query 3 upstreams, all respond differently:
├─ Upstream A: score 95.0, response X
├─ Upstream B: score 87.5, response Y
└─ Upstream C: score 92.0, response Z

No consensus (each response unique)
→ Select Upstream A (highest score 95.0)
→ Return response X
```

**Advantages**:
-  Leverages historical reliability data
-  Tends to select consistently accurate upstreams
-  Adapts over time as scores change

**Disadvantages**:
-  High-scoring upstream could be compromised
-  May not reflect current state (score is historical)
-  Requires mature scoring data to be effective

**Note**: Scores are also recorded if `[scoring]` is not enabled. An upstream has no score, which counts as 0, until it has `scoring.min_samples` answers.

---

### `failure_behavior: FailureBehavior`

**Default**: `AcceptAnyValid`

Defines behavior when upstreams fail or do not answer in time.

JSON-RPC errors that the request itself causes, for example a block range that is too large, are not failures. If no upstream has a result, the client gets the most common of these errors with its original code and message.

A call that failed, for example with a revert, is an answer like a result. If `min_count` upstreams agree on it, the client gets the error with its original code, message and data, even if another upstream has a result. Reverts are the same if their data is the same. The code and the message do not matter, because each client software has its own. Without data, all reverts are the same, and other errors such as "out of gas" are compared by their message. Errors of upstreams that refuse a request do not count as answers.

#### FailureBehavior::AcceptAnyValid (DEFAULT)

**Description**: Accept any valid response, ignoring upstream failures.

**Use Case**: Prioritize availability over perfect consensus

**Example**:
```toml
[consensus]
failure_behavior = "AcceptAnyValid"
```

**Behavior**:
```
Query 3 upstreams:
├─ Upstream A: Error (timeout)
├─ Upstream B: Valid response X
└─ Upstream C: Error (connection failed)

1 valid response available
→ Return response X
→ Mark A and C as failed (no penalty for disagreement)
```

**Advantages**:
-  Maximizes availability (tolerates upstream failures)
-  Works well when failures are common
-  Reduces error rate to clients

**Disadvantages**:
-  Single response (no validation if only one upstream succeeds)
-  May hide systemic upstream issues

---

#### FailureBehavior::ReturnError

**Description**: Return an error if any upstream fails. Every query has to wait for all upstreams.

**Use Case**: Conservative applications requiring all upstreams to be operational

**Example**:
```toml
[consensus]
failure_behavior = "ReturnError"
```

**Behavior**:
```
Query 3 upstreams:
├─ Upstream A: Valid response X
├─ Upstream B: Valid response X
└─ Upstream C: Error (timeout)

Consensus could be achieved (2 agree), but 1 upstream failed
→ Return Err(UpstreamError::ConsensusFailure)
→ Client receives error
```

**Advantages**:
-  Ensures all upstreams are healthy
-  Detects partial outages immediately
-  Strict validation (all upstreams must participate)

**Disadvantages**:
-  Very low availability (any single failure fails the request)
-  May be overly strict for production use
-  Upstream timeouts cause client errors

**Recommended For**:
- Testing scenarios to validate upstream health
- Debugging consensus configuration
- Monitoring and alerting systems

---

#### FailureBehavior::UseHighestScore

**Description**: If an upstream failed and there is no consensus, use the response from the highest-scoring upstream that succeeded. This replaces `dispute_behavior`, except for `ReturnError`, and for answers that contradict each other with `RejectConflicts`.

**Use Case**: Trust historically reliable upstreams during partial failures

**Example**:
```toml
[consensus]
failure_behavior = "UseHighestScore"
```

**Behavior**:
```
Query 3 upstreams:
├─ Upstream A: score 95.0, Valid response X
├─ Upstream B: score 87.5, Error (timeout)
└─ Upstream C: score 92.0, Valid response Y

2 valid responses available, no consensus, dispute_behavior = "PreferBlockHeadLeader"
→ Select Upstream A (highest score 95.0)
→ Return response X
```

**Advantages**:
-  Leverages scoring data to make best decision
-  More intelligent than just accepting first valid
-  Adapts to upstream reliability over time

**Disadvantages**:
-  Still only validates against single response
-  Requires mature scoring data

---

### `low_participants_behavior: LowParticipantsBehavior`

**Default**: `AcceptAvailable`

Defines behavior when fewer than `min_count` upstreams are available. The answer is not [cached](#consensus-and-the-cache), because nobody confirmed it. Prism warns at the start if fewer upstreams are configured.

#### LowParticipantsBehavior::AcceptAvailable (DEFAULT)

**Description**: Proceed with available upstreams even if below `min_count`.

**Use Case**: Maintain availability when upstreams are degraded

**Example**:
```toml
[consensus]
low_participants_behavior = "AcceptAvailable"
```

**Behavior**:
```
Configuration: min_count = 2
Available upstreams: 1 (others are unhealthy)

Only 1 upstream available (< min_count)
→ Query the 1 available upstream
→ Return its response (no consensus validation)
→ Continue serving requests despite degraded state
```

**Advantages**:
-  Maximizes availability during outages
-  Graceful degradation (consensus → single upstream)
-  Prevents total service failure

**Disadvantages**:
-  No consensus validation when degraded
-  May hide upstream infrastructure issues
-  Data integrity not guaranteed

---

#### LowParticipantsBehavior::ReturnError

**Description**: Fail the request if insufficient upstreams are available.

**Use Case**: Conservative applications requiring minimum number of upstreams

**Example**:
```toml
[consensus]
low_participants_behavior = "ReturnError"
```

**Behavior**:
```
Configuration: min_count = 2
Available upstreams: 1 (others are unhealthy)

Only 1 upstream available (< min_count)
→ Return Err(UpstreamError::ConsensusFailure("Insufficient upstreams: 1 available, 2 required"))
→ Client receives error
```

**Advantages**:
-  Enforces minimum consensus requirements
-  Signals upstream infrastructure degradation clearly
-  Prevents accepting non-validated data

**Disadvantages**:
-  Reduces availability (fails during outages)
-  Requires robust upstream infrastructure
-  May cause cascading failures

**Recommended For**:
- Critical systems requiring guaranteed consensus
- Monitoring and alerting (detect degraded state)
- Testing minimum upstream requirements

---

#### LowParticipantsBehavior::OnlyBlockHeadLeader

**Description**: Query only the most synced upstream (highest block number) when insufficient upstreams available.

**Use Case**: Prefer most up-to-date node during degraded state

**Example**:
```toml
[consensus]
low_participants_behavior = "OnlyBlockHeadLeader"
```

**Behavior**:
```
Configuration: min_count = 2
Available upstreams: 1 healthy, 2 degraded but responsive

Healthy upstreams < min_count
→ Query scoring engine for block numbers:
  ├─ Upstream A (healthy): block 18000000
  ├─ Upstream B (degraded): block 17999995
  └─ Upstream C (degraded): block 17999990
→ Select Upstream A (highest block number)
→ Return its response
```

**Advantages**:
-  Logical fallback (most synced node likely correct)
-  Maintains availability
-  Better than random selection

**Disadvantages**:
-  Still only single-source validation
-  Assumes block number correlation with correctness

---

### `methods: Vec<String>`

**Default**: `["eth_getBlockByNumber", "eth_getBlockByHash", "eth_getBlockReceipts", "eth_getTransactionByHash", "eth_getTransactionReceipt", "eth_getLogs"]`. These are all methods that the cache answers.

List of RPC methods that require consensus validation.

**Default Methods**:
1. `eth_getBlockByNumber` - Block retrieval by number
2. `eth_getBlockByHash` - Block retrieval by hash
3. `eth_getBlockReceipts` - All receipts of a block. The answers can be megabytes, and every provider sends one
4. `eth_getTransactionByHash` - Transaction retrieval
5. `eth_getTransactionReceipt` - Transaction receipt
6. `eth_getLogs` - Event log queries

**Selection Criteria**:
- Methods that return blockchain state that could diverge across nodes
- Methods critical for data integrity in typical Web3 applications
- Methods where incorrect data has significant downstream impact

**Methods to EXCLUDE** (never require consensus):
- **Sending**: `eth_sendRawTransaction` (Prism does not start with it in this list, because a transaction is sent to one provider)
- **Chain metadata**: `eth_chainId`, `net_version` (static values)
- **Current state**: `eth_blockNumber` (changes constantly, no benefit from consensus)
- **Estimates and simulations**: `eth_estimateGas`, `eth_gasPrice`, `eth_maxPriorityFeePerGas`, `eth_blobBaseFee`, `eth_feeHistory`, `eth_createAccessList` and `eth_simulateV1` (differ between clients, so there is no penalty for them)

**Example - Minimal**:
```toml
[consensus]
methods = [
    "eth_getLogs"
]
```

**Example - Comprehensive**:
```toml
[consensus]
methods = [
    "eth_getBlockByNumber",
    "eth_getBlockByHash",
    "eth_getTransactionByHash",
    "eth_getTransactionReceipt",
    "eth_getLogs",
    "eth_getBalance",
    "eth_getCode",
    "trace_block",
    "trace_transaction"
]
```

**Performance Impact**:
- Each method in the list incurs `max_count`x load increase
- The list also decides what is [cached](#consensus-and-the-cache)
- Methods not in the list use normal single-upstream routing
- Empty list = consensus disabled for all methods (even if `enabled = true`)

**Recommendations by Use Case**:

| Use Case | Recommended Methods |
|----------|---------------------|
| DeFi | `eth_call`, `eth_getLogs`, `eth_getTransactionReceipt` |
| NFT Platform | `eth_getLogs`, `eth_getBlockByNumber`, `eth_call` |
| Block Explorer | `eth_getBlockByNumber`, `eth_getTransactionByHash`, `eth_getLogs` |
| Price Oracle | `eth_call` (critical for accurate prices) |
| General Web3 | Default list (balanced coverage) |

---

### `ignore_fields: HashMap<String, Vec<String>>`

**Default**: empty

Fields that are not compared, for each method. The names are paths in the result: `"timestamp"` is a field of an object, `"*.data"` is the field `data` of every element of a list, and `"transactions.*"` is everything below `transactions`.

```toml
[consensus.ignore_fields]
eth_getLogs = ["*.data"]
eth_getTransactionReceipt = ["l1Fee", "logs.*.data"]
```

Prism always ignores differences that say nothing about the data:

- Fields that only some client software returns: `blockTimestamp` in logs, also in those of receipts, and in transactions, `totalDifficulty` in blocks, `yParity` in transactions, which is the same as `v`, and `authority` in the authorizations of a transaction, which follows from their signature
- A `blobGasUsed` of zero, which some providers return for transactions without blobs
- A field that is `null` and one that is missing are the same
- Upper and lower case in hex strings, for example in an address with a checksum

If answers only differ in such a field, the client gets the one of the first upstream. So the value of an ignored field comes from one upstream.

**Effect on the cache**: if you configure fields for a method, its answers are only cached where no other method with consensus would use them, see the table in [Consensus and the Cache](#consensus-and-the-cache). Otherwise the other method would return values that nobody compared. With the default `methods`:

| Fields for | Cached |
|------------|--------|
| `eth_getLogs` | As before |
| `eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_getBlockReceipts`, `eth_getTransactionByHash` or `eth_getTransactionReceipt` | Answers to this method are not cached, because other methods use the same data |

The differences that Prism always ignores have no such effect.

---

### `compare_hashes: bool`

**Default**: `false`

Blocks with full transactions and the receipts of a block are large, and without this setting several upstreams send the same ones. But the hash of a block covers them. With this setting, one upstream sends the content, and Prism [compares it with the hash](../verification/README.md). The others only confirm this hash, with a request for the block without its transactions.

| Request | One upstream sends | Others |
|---------|--------------------|--------|
| `eth_getBlockByNumber` with full transactions | The block | `min_count - 1` upstreams confirm the hash, at the same time |
| `eth_getBlockByHash` with full transactions | The block | Nobody is asked, because the client already names the hash |
| `eth_getBlockReceipts` | The receipts. Prism has to know the block with its transactions already | As for the block |

Nobody is asked for the hash either

- if the [light client](../light-client/README.md) has proven the block, or
- if enough upstreams have confirmed it before, and the block is at least 12 below the chain tip. Newer ones can be replaced by a reorg.

**Content that the hash covers is never accepted if the comparison of whole answers would refuse it.** If an upstream fails, names another hash, or sends something that does not match or cannot be checked, whole answers are compared as without the setting. This also applies to

- all other requests: tags such as `latest`, blocks without full transactions, single transactions and receipts, logs
- chains whose hashes Prism cannot calculate, see [Chains](../verification/README.md#chains)
- methods in `ignore_fields`, and `failure_behavior = "ReturnError"`

The exception are the few fields that Prism cannot calculate: `size`, `totalDifficulty`, `blobGasPrice`, and `contractAddress` if the creation of the contract failed. They come from one upstream. If a field that Prism can calculate is wrong or missing, for example `effectiveGasPrice`, whole answers are compared. See [what is not checked](../verification/README.md#what-it-does-not-tell).

It needs `enabled = true` in `[verification]`, which is the default. In `rpc_consensus_queries_total`, these requests count as `agreed`.

---

### `disagreement_penalty: f64`

**Default**: `10.0`

Whether upstreams that disagree with a consensus are penalized.

- **0**: No penalty
- **Above 0**: The disagreement counts as one failed request for the score of the upstream. The size of the value makes no difference. How much errors matter is set by `scoring.weights.error_rate`.

Upstreams are only penalized if at least `min_count` others agreed on a different answer, and never if the difference can come from timing, because correct upstreams see new blocks at different times:

- The request depends on the latest, pending, safe or finalized block, or on a block above the known chain tip.
- One side does not have a block, transaction or receipt, or only has it as pending, and it is at most 64 blocks old.
- The answers have different block hashes, and the block is at most 12 below the known chain tip. During a reorg, two correct upstreams can be on different forks. This does not apply if the request names the block by its hash.

There is also no penalty for an error such as a revert, and none for a result if the others agree on an error that is no revert, for example "out of gas". Each provider has its own limits.

`dispute_threshold` is independent of this setting. It excludes upstreams from consensus queries for a while if they disagree too often.

---

### `timeout_seconds: u64`

**Default**: `10`

How long to wait for the answers of the upstreams.

**Example**:
```toml
[consensus]
timeout_seconds = 15  # Allow 15 seconds for consensus
```

**Timeout Behavior**:
```
Start consensus → Query 3 upstreams in parallel
├─ Upstream A: responds in 200ms with X
├─ Upstream B: responds in 500ms with X
└─ Upstream C: hangs (no response)

After 500 ms, C cannot change the result anymore (2 of 3 agree)
→ Wait 500 ms longer for C, to find out if it disagrees
→ Return response X after about 1 second
```

If the missing answers can still change the result, Prism waits until the timeout and then decides with the answers it has. `UpstreamError::Timeout` is only returned if no upstream answered at all.

Queries that are not finished by then go on in the background, so upstreams that do not answer are still noticed by the circuit breaker and the score.

**Value Recommendations**:

| Upstream Type | Recommended Timeout | Reason |
|---------------|---------------------|--------|
| Premium (Alchemy, Infura) | 5-10s | Fast, reliable |
| Public RPC | 15-30s | Variable performance |
| Self-hosted | 5-15s | Depends on infrastructure |
| Mixed | 10-15s | Balanced |

**Trade-offs**:
- **Short timeout (5s)**: Fast failure detection, may timeout on slow upstreams
- **Medium timeout (10s)**: Balanced (default)
- **Long timeout (30s+)**: Tolerates slow upstreams, poor user experience

## Consensus and the Cache

**What the cache answers for a method in `methods` was agreed on by `min_count` upstreams.** Everything else is not cached: answers without a consensus, whatever `dispute_behavior` does with them, and answers that nobody confirmed because there are too few upstreams. The next request asks the upstreams again. This also applies to the ranges of `eth_getLogs` that are missing in the cache.

An upstream answers `eth_getLogs` without an error if it does not have the last blocks of the range yet. So a range is only cached up to the newest block that `min_count` of the upstreams with this answer are known to have.

Most answers fill the cache for several methods, for example the receipts of a block for `eth_getTransactionReceipt` and `eth_getLogs`. If a method is not in `methods`, its answers come from one upstream, and are only stored where no method with consensus would use them:

| Part of the cache | Used for |
|-------------------|----------|
| Blocks | `eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_getBlockReceipts` |
| Transactions | `eth_getTransactionByHash`, and blocks with full transactions |
| Receipts | `eth_getTransactionReceipt`, `eth_getBlockReceipts` |
| Logs | `eth_getLogs` |

For example, with `methods = ["eth_getLogs"]`, receipts are cached, but their logs are not.

With a WebSocket connection, Prism usually loads each new block with its receipts into the cache when a provider announces it. This data comes from one provider, so it follows the same rule, and nothing is loaded if blocks need consensus. The first request for a new block then goes to the upstreams and takes longer. Announced blocks still update the chain tip, and Prism still notices reorgs.

If consensus is turned on at runtime, or for more methods, what is already in the cache stays there. Call `clear_cache()` of the `CacheManager` in this case.

## Configuration Presets

### Production (Balanced)

```toml
[consensus]
enabled = true
max_count = 3
min_count = 2
dispute_behavior = "RejectConflicts"
failure_behavior = "AcceptAnyValid"
low_participants_behavior = "AcceptAvailable"
disagreement_penalty = 10.0
timeout_seconds = 10

methods = [
    "eth_getBlockByNumber",
    "eth_getBlockByHash",
    "eth_getBlockReceipts",
    "eth_getTransactionByHash",
    "eth_getTransactionReceipt",
    "eth_getLogs"
]
```

**Profile**: General production use, balanced safety and performance

---

### High Assurance (Maximum Safety)

```toml
[consensus]
enabled = true
max_count = 5
min_count = 5  # Unanimous
dispute_behavior = "ReturnError"
failure_behavior = "ReturnError"
low_participants_behavior = "ReturnError"
disagreement_penalty = 25.0
timeout_seconds = 15

methods = [
    "eth_getBlockByNumber",
    "eth_getBlockByHash",
    "eth_getBlockReceipts",
    "eth_getTransactionByHash",
    "eth_getTransactionReceipt",
    "eth_getLogs",
    "eth_getBalance",
]
```

**Profile**: Financial applications, DeFi protocols, critical infrastructure

---

### Development (Permissive)

```toml
[consensus]
enabled = true
max_count = 2
min_count = 2
dispute_behavior = "AcceptAnyValid"
failure_behavior = "AcceptAnyValid"
low_participants_behavior = "AcceptAvailable"
disagreement_penalty = 2.0
timeout_seconds = 30

methods = [
    "eth_getLogs"
]
```

**Profile**: Development environments, testing, non-critical applications

---

### Performance Optimized (Minimal Overhead)

```toml
[consensus]
enabled = true
max_count = 2
min_count = 2
dispute_behavior = "PreferBlockHeadLeader"
failure_behavior = "AcceptAnyValid"
low_participants_behavior = "AcceptAvailable"
disagreement_penalty = 5.0
timeout_seconds = 5

methods = [
    "eth_getLogs"
]
```

**Profile**: High-throughput applications, cost-sensitive deployments

## Environment Variable Overrides

While the TOML configuration is the primary method, environment variables can override settings:

```bash
# Enable/disable consensus
export PRISM__CONSENSUS__ENABLED=true

# Upstream counts
export PRISM__CONSENSUS__MAX_COUNT=3
export PRISM__CONSENSUS__MIN_COUNT=2

# Timeout
export PRISM__CONSENSUS__TIMEOUT_SECONDS=10

# Penalty
export PRISM__CONSENSUS__DISAGREEMENT_PENALTY=10.0

# Behaviors (use enum variant names)
export PRISM__CONSENSUS__DISPUTE_BEHAVIOR=RejectConflicts
export PRISM__CONSENSUS__FAILURE_BEHAVIOR=AcceptAnyValid
export PRISM__CONSENSUS__LOW_PARTICIPANTS_BEHAVIOR=AcceptAvailable
```

`methods` can only be set in the file, because it is a list.

## Runtime Configuration Updates

Configuration can be updated without restarting the service:

```rust
use prism_core::upstream::{ConsensusEngine, ConsensusConfig, DisputeBehavior};

// Get current configuration
let current_config = engine.get_config().await;
println!("Current max_count: {}", current_config.max_count);

// Create updated configuration
let new_config = ConsensusConfig {
    max_count: 5,  // Increase to 5 upstreams
    min_count: 3,  // Require 3 agreeing
    dispute_behavior: DisputeBehavior::ReturnError,  // Stricter
    ..current_config  // Keep other settings
};

// Apply update
engine.update_config(new_config).await;

// Verify
let updated_config = engine.get_config().await;
println!("New max_count: {}", updated_config.max_count);
```

**Effects**:
-  Takes effect immediately for new requests
-  Does not affect in-flight consensus operations
-  Logged for audit trail
-  Not persisted to file (need to update TOML for restart)

## Validation Rules

If consensus is enabled, Prism does not start unless all of these are true:

```rust
// min_count must not exceed max_count
assert!(config.min_count <= config.max_count);

// Both counts must be at least 1
assert!(config.min_count >= 1);
assert!(config.max_count >= 1);

// Timeout must be positive
assert!(config.timeout_seconds > 0);

// Penalty must not be negative
assert!(config.disagreement_penalty >= 0.0);

// These must be positive, too
assert!(config.max_concurrent_queries > 0);
assert!(config.dispute_threshold != Some(0));

// Prism must support all methods
assert!(config.methods.iter().all(|method| is_method_allowed(method)));
```

## Common Configuration Mistakes

### Mistake 1: max_count < min_count

```toml
#  INVALID
max_count = 2
min_count = 3  # Cannot require more agreements than upstreams queried!
```

**Fix**: Ensure `min_count <= max_count`

---

### Mistake 2: Including Write Methods

```toml
#  INVALID
methods = [
    "eth_sendRawTransaction"  # Prism does not start with this
]
```

**Why**: There is nothing to compare. The first upstream accepts the transaction, and the others may answer with an error such as "already known", because they got it from the network. A chain executes a signed transaction only once, so sending it twice does not cost anything, but the client could get a misleading error.

**Fix**: Only include read methods

---

### Mistake 3: Too Strict for Available Upstreams

```toml
#  WILL FAIL
max_count = 5
min_count = 5  # Unanimous

# But only 3 upstreams configured!
```

**Fix**: Ensure enough upstreams are configured to meet `max_count`

---

### Mistake 4: Consensus on Chain Tip Methods

```toml
#  INEFFECTIVE
methods = [
    "eth_blockNumber"  # Changes every block, no consensus benefit
]
```

**Why**: Chain tip methods like `eth_blockNumber` change constantly and nodes may be slightly out of sync due to network propagation. Consensus provides little value.

**Fix**: Only use consensus for historical/stable data

---

### Mistake 5: Overly Conservative in Production

```toml
#  TOO STRICT FOR PRODUCTION
failure_behavior = "ReturnError"
low_participants_behavior = "ReturnError"
dispute_behavior = "ReturnError"
```

**Why**: Any single failure fails the entire request, leading to poor availability

**Fix**: Use the defaults `AcceptAnyValid`, `AcceptAvailable` and `RejectConflicts`. Clients then only get an error if the answers contradict each other

## Troubleshooting

### High Consensus Failure Rate

**Symptom**: Many requests return `ConsensusFailure` errors

**Possible Causes**:
1. `min_count` too high for available upstreams
2. `dispute_behavior = "ReturnError"` too strict
3. Upstreams genuinely disagreeing (data integrity issue!)
4. Upstreams that add fields of their own to blocks, receipts or logs

**Solutions**:
1. Lower `min_count` or increase upstream count. With more upstreams than `max_count`, the others can settle a dispute
2. Use `RejectConflicts`, which accepts differences in new data
3. Look for the warning `upstreams contradict each other` in the log. It contains the method, and which upstreams gave the same answer. `rpc_consensus_queries_total` with `outcome="conflict"` counts them
4. Put these fields into `ignore_fields`

---

### Consensus Timeouts

**Symptom**: Frequent `Timeout` errors during consensus. They mean that no upstream answered in time.

**Possible Causes**:
1. `timeout_seconds` too low for slow upstreams
2. Upstreams hanging or very slow
3. Network issues

**Solutions**:
1. Increase `timeout_seconds` to 15-30s
2. Remove slow upstreams from pool
3. Check network connectivity

---

### No Disagreement Penalties Applied

**Symptom**: Upstreams disagree but scores don't change

**Possible Causes**:
1. `disagreement_penalty = 0.0`
2. There was no quorum, or the requests are for the latest block

**Solutions**:
1. Set `disagreement_penalty > 0.0` (default 10.0)
2. Check with more upstreams, so that a majority is possible

---

### Consensus Overhead Too High

**Symptom**: High latency and upstream load

**Possible Causes**:
1. Too many methods in `methods` list
2. `max_count` too high (5+)
3. Not enough caching

**Solutions**:
1. Reduce `methods` list to critical methods only
2. Lower `max_count` to 2-3
3. Increase cache hit rate to reduce consensus operations. Answers without a consensus are not cached, so `outcome` should mostly be `agreed` in `rpc_consensus_queries_total`

---

**Last Updated**: November 2025
**Configuration Version**: 1.0
