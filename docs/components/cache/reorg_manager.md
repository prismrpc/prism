# Reorg Manager

## Overview

The `ReorgManager` keeps the cache consistent when the chain is reorganized (reorg), which means that blocks near the chain tip are replaced by others. It compares the hashes of new heads with the blocks it knows, and invalidates cached blocks that were, or can have been, replaced.

**File Location**: `crates/prism-core/src/cache/reorg_manager.rs`

New heads come from two sources:

- **WebSocket subscriptions** (`newHeads`), for providers with a `wss_url`
- **The health check**, which asks the provider with the highest block for its latest block. This way reorgs are also found without a WebSocket connection or while it is down, but only at the next check (`health_check.interval_seconds`)

## Configuration

### ReorgManagerConfig

```rust
pub struct ReorgManagerConfig {
    pub safety_depth: u64,
    pub max_reorg_depth: u64,
}
```

- **`safety_depth`** (default `12`): blocks this far below the tip are considered safe from reorgs. If no block is known to be finalized, a reorg of unknown depth invalidates this many blocks
- **`max_reorg_depth`** (default `100`): how many blocks below a new head a reorg can replace at most, and how many block hashes are remembered

## Reorg Detection

A block number alone says nothing, as providers are not equally fast. So a head is compared by its hash and the hash of its parent:

| New head | Meaning | Invalidated |
|----------|---------|-------------|
| Known height, same hash | Late or repeated notification | Nothing |
| Unknown height below the latest known one | Late notification | Nothing |
| Next height, parent is the known block | Normal progress | Nothing |
| Known height, other hash, parent is the known block | One block was replaced | This block and all above |
| Known height, other hash, parent unknown | Reorg of unknown depth | All blocks that can be replaced |
| Next height, parent is another block | Reorg of unknown depth | All blocks that can be replaced |
| Heights were skipped | Heads were missed, maybe a reorg | All blocks that can be replaced |

"All blocks that can be replaced" are the blocks after the finalized one. If no block is known to be finalized, they start `safety_depth` blocks below the head. They never go back more than `max_reorg_depth` blocks.

Finalized blocks are never invalidated, and heads at or below the finalized block are ignored. There is one exception: if all providers are at or below the finalized block in three health checks in a row, they have another chain than before, for example because a test network was reset. Then `reset_chain` forgets the finalized block and empties the cache.

If the health check finds that heights were skipped, it also asks the same provider for the last block that Prism knows. If its hash is still the same, only the blocks above it are invalidated.

After a reorg the new head is the chain tip, also if it is lower than before.

### Rollback

If all providers stay below the chain tip in two consecutive health checks, and the tip has not moved in between, the tip is lowered to the highest block of the providers. The cached blocks from there on are invalidated. A single check is not enough, because the provider that knows the latest block may just have failed.

### Large Ranges

Up to 10,000 blocks are invalidated one by one. For more, the whole cache is cleared. This only happens after a provider has reported an impossible block number.

## Public API

### Heads

```rust
pub struct Head {
    pub number: u64,
    pub hash: [u8; 32],
    pub parent_hash: Option<[u8; 32]>,
}
```

`Head::from_json(&Value)` reads a head from a block or a `newHeads` notification.

- **`update_head(head)`**: processes a new head as described above
- **`update_head_after(known, head)`**: the same for a provider that has just confirmed the block `known` as well
- **`update_tip(block_number, block_hash)`**: `update_head` without a parent hash
- **`update_tip_number_only(block_number)`**: sets the tip if only its number is known. A lower number is a rollback
- **`roll_back(expected_tip, block_number)`**: rolls back to `block_number`, unless the tip is not `expected_tip` anymore
- **`update_finalized_block(block_number)`**: raises the finalized block

These functions are `async` and wait for each other, including the invalidation.

### Reads

These functions never wait for an update:

- **`get_current_tip()`** and **`get_current_head_hash()`**: the chain tip. The hash is all zeros while it is unknown
- **`get_safe_head()`**: the tip minus `safety_depth`
- **`is_unsafe_block(block_number)`**: whether a block is above the safe head
- **`get_finalized_block()`** and **`classify_block_finality(block_number)`**
- **`latest_known_block()`**: the latest height whose hash is known
- **`validate_block_hash(block_number, block_hash)`**: whether this is the known block at this height. `false` if the hash of this height is not known
- **`get_reorg_stats()`**: tip, safe head and size of the hash history

## Thread Safety

- `update_lock` serializes all updates from WebSocket connections and the health check, so that comparing a head, invalidating blocks and moving the tip belong together
- Tip and finalized block live in the shared [`ChainState`](../chain/chain_state.md), which is read without locks
- The hash history is a `DashMap` in `ChainState`. The caches check it before they store the answer to a client, so that a provider that lags behind cannot bring back a replaced block

## Prefetching

The WebSocket handler fetches each new block with its receipts in the background. As it asks by block number, it only caches them if they have the announced hash and `validate_block_hash` still accepts it. Data that needs [consensus](../consensus/configuration.md#consensus-and-the-cache) is not cached this way. See [upstream clients](../upstream/upstream_clients.md).

## Usage Example

```rust
use prism_core::{
    cache::{
        reorg_manager::{Head, ReorgManager, ReorgManagerConfig},
        CacheManager, CacheManagerConfig,
    },
    chain::ChainState,
};
use std::sync::Arc;

// One chain state is shared by all components
let chain_state = Arc::new(ChainState::new());
let cache_manager =
    Arc::new(CacheManager::new(&CacheManagerConfig::default(), chain_state.clone())?);
let reorg_manager = ReorgManager::new(
    ReorgManagerConfig::default(),
    chain_state.clone(),
    cache_manager.clone(),
);

if let Some(head) = Head::from_json(&notification["params"]["result"]) {
    reorg_manager.update_head(head).await;
}
```

## Testing

- `crates/tests/src/reorg_tests.rs`: which blocks each kind of head invalidates
- `crates/prism-core/src/upstream/health.rs`: reorgs and rollbacks without a WebSocket
- `crates/prism-core/src/upstream/websocket.rs`: prefetched blocks have to be the announced ones
- `crates/tests/src/e2e/reorg_tests.rs`: reorgs of a local devnet
