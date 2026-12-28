# Light Client

**Modules**: `crates/prism-core/src/light_client/` and `crates/prism-core/src/verification/proven.rs`

## Overview

The [check of answers](../verification/README.md) shows that the content of a block matches its hash. It does not show that this block is part of the chain, so a provider can invent a whole block. The light client closes this gap for Ethereum mainnet: it proves the block hashes with the signatures of Ethereum's validators, and Prism compares the blocks of all providers with them.

It is a part of Prism. There is no node to run, and nothing is stored on disk.

```toml
[light_client]
enabled = true   # Default: false
```

It needs a [beacon node](#beacon-nodes), which can be a public one, and `enabled = true` in `[verification]`, which is the default. All providers need `chain_id = 1`. Other chains are not supported.

## How It Works

Ethereum has a sync committee: 512 validators that sign every new block. Every 27 hours, others take over, and each committee also signs the next one. So a single trusted starting point is enough to check everything after it.

1. **Starting point.** Several independent services name a finalized block, see [below](#the-starting-point).
2. **New blocks.** For each one, Prism loads about 2.5 KB from a beacon node and checks that at least two thirds of the committee have signed it.
3. **Older blocks.** Ethereum stores the hashes of the last 8,191 blocks, about 27 hours, in a contract ([EIP-2935](https://eips.ethereum.org/EIPS/eip-2935)). Prism requests them with `eth_getProof` from your providers and checks the proof against a block that is already proven. Blocks that were missed in between are proven in the same way.

## What Is Proven

| Data | Proven |
|------|--------|
| Block hash and header, by number or tag | Yes |
| The transactions of a block, if they are requested in full | Yes, with the check against the block hash |
| `eth_getBlockReceipts` | Yes, if Prism has checked the header of the block before |
| `eth_getTransactionByHash` | The transaction, and that its block is part of the chain. Its position only if Prism knows the transactions of the block |
| Blocks that are requested by their hash | Only counted. Whoever knows the hash of a replaced block can still ask for it |
| Balances, nonces, code and storage, and `eth_getProof` | With `state_proofs = true`, see [State Proofs](#state-proofs) |
| `eth_getTransactionReceipt`, `eth_getLogs` | With `receipts = true` and `logs = true`, see [Single Receipts and Logs](../verification/README.md#single-receipts-and-logs) |
| `eth_call`, gas prices | No |

**When:**

- **The newest block is not proven yet.** The signatures for a block are in the next one, so the proof arrives about 12 seconds after the block. Until then, answers are used as without the light client. If another block turns out to be the right one, the cached one is removed
- **Older blocks than the last 27 hours before the start are not proven.** While Prism runs, it remembers the last 50,000 blocks, about one week. After the start, it takes one to two minutes until all blocks of the last 27 hours are proven

An answer that says that a block does not exist is never checked.

## What Happens With Another Block

If the block in an answer is not the proven one, Prism asks up to two other providers, as for any [difference](../verification/README.md#what-happens-with-a-difference).

- **If the block is finalized**, about 13 to 20 minutes old, the answer is certainly wrong. It is never used. If no provider has the right one, the client gets an error. The provider gets a worse score, and for a minute it is only asked if there is no other one
- **If it is not finalized**, the provider may not have noticed a reorg yet. It is not penalized, and if no provider has the proven block, the client gets the other one, which is not cached. With `strict = true` in `[verification]`, it gets an error instead. Also with consensus, the proven block wins against a majority

Very rarely, a block that two thirds of the committee have signed is still replaced. Until Prism has the proof for the next one, usually 12 to 24 seconds, it then prefers the replaced block

As with every check, no provider is taken out of service.

## State Proofs

The answer to `eth_getBalance` is just a number, so there is nothing in it that could be checked. With this setting, Prism requests the same value with `eth_getProof` instead. The provider then also sends the path from the state root of the block to the value, and Prism calculates the hashes on this path. If they lead to the state root of a proven block, the value is right.

```toml
[light_client]
enabled = true

[verification]
state_proofs = true   # Default: false
```

| Request | What is compared |
|---------|------------------|
| `eth_getBalance`, `eth_getTransactionCount`, `eth_getStorageAt` | The value, also if the account or the slot does not exist |
| `eth_getCode` | The hash of the code. The code itself is requested in addition |
| `eth_getProof` | All values in the answer, if the block is requested by its number |

**`latest` is the newest proven block.** This is 12 to 24 seconds behind the newest block, and up to two minutes if the beacon nodes are slow. So a balance changes a little later than `eth_blockNumber` and the receipt of a transaction suggest. If your application reads a value right after its own transaction, wait for the next block, or request the value by block number. `finalized` is the newest block that the light client knows as finalized.

These are answered as without the setting:

- Blocks that are not proven: a number above the newest proven block, or before the blocks that the light client knows
- `pending`, `safe`, `earliest` and a block hash
- `eth_getProof` with a tag, because the client compares the proof with the block that it knows
- Requests for which no provider has a proof. If a provider does not offer `eth_getProof`, it is not asked for one again for 10 minutes. Many providers can prove the last 128 blocks, and older ones only with an archive node. If one has no proof for an older block, it is not asked for blocks of this age for 10 minutes, so that the requests do not have to wait for the same error each time

**A wrong proof is never used.** Up to three providers are asked. If one of them sends values that do not match, and no other one proves the right ones, the client gets an error. If another one does, the provider that was wrong gets a worse score, and for a minute it is only asked if there is no other one. With [consensus](../consensus/README.md) for these methods, a proven answer is used at once, and the providers are not compared.

`rpc_checked_requests_total{method,outcome}` shows how many answers are `checked`. `not_checked` were answered as without the setting, and `wrong` are the errors.

`eth_getProof` can cost more than the simple request at providers with a price for each method, and it is a larger answer, about 5 to 10 KB. `eth_getCode` takes two calls, at the same time. For `latest`, the proof takes about as long as the simple request: 41 ms instead of 43 ms for a balance (median of 30, one provider). The first request for an older block takes about twice as long, 78 ms instead of 38 ms, because Prism needs the header of the block as well. Further requests for the same block do not.

## Whom You Trust

- **The starting point.** If it is wrong, everything after it is wrong
- **Two thirds of the sync committee.** The members are chosen at random from all validators. If two thirds of them work together, they can sign a wrong block, and only a part of them can be punished for it. This is less than the security of a full node
- **Not the beacon nodes.** They can hold back new blocks, but not falsify them
- **Not your providers**, for everything in the table above that is proven

### The Starting Point

By default, Prism asks eight public services for the newest finalized block. At least three have to name the same one, and more than half of those that answer. If they do not agree, Prism tries again every 30 seconds.

With `checkpoint`, you set it yourself, and nobody is asked:

```toml
[light_client]
enabled = true
checkpoint = "0x..."   # Hash of a finalized block of the beacon chain
```

This is the hash in the beacon chain, not the one that `eth_getBlockByNumber` returns. Block explorers such as beaconcha.in show it as the block root. It has to be the first block of an epoch, because beacon nodes only have the data for those. Do not use one that is older than two weeks, and set a new one before you restart Prism later: it is needed at every start.

## Beacon Nodes

By default, Prism uses three public nodes: PublicNode, Lodestar (ChainSafe) and Operation Solarstorm (the default of [Helios](https://github.com/a16z/helios)). It stays with one as long as this works. They are free services without a guarantee, so for production use your own node or a provider with the beacon API as the first one:

```toml
[light_client]
enabled = true
beacon_urls = [
    "http://localhost:5052",
    "https://ethereum-beacon-api.publicnode.com",
]
```

The list replaces the default one, and the same applies to `checkpoint_urls`. A node needs the light client API (`/eth/v1/beacon/light_client/`). Lighthouse (since version 7) and Nimbus offer it by default, and Lodestar offers it as well. For others, see their documentation.

The public nodes and services see the IP address of your server, but nothing about your requests.

URLs can contain [environment variables](../config/config.md), for example `https://example.com/${BEACON_KEY}`. Logs and the admin API do not show keys.

## If Something Does Not Work

**The light client never stops requests.** If no new block can be proven for two minutes, there is a warning in the log, and answers are used as without it. Finalized blocks stay proven. The others are forgotten, because they can have been replaced since then. When it works again, the log says so.

| Problem | Effect |
|---------|--------|
| No beacon node works | No new blocks are proven |
| The services do not agree at the start | Nothing is proven until they do |
| No provider supports `eth_getProof` for the newest blocks | Only new and finalized blocks are proven, not those before the start. The log says so |
| **A hard fork of Ethereum** | **Prism needs a new version in time.** The signatures depend on the fork, so an old version proves nothing after it |
| The clock of the server is wrong | Nothing new is proven. A few seconds do not matter |

## Costs

| | |
|---|---|
| Time per block | 3 to 6 ms |
| Beacon node | One to three requests per block with 2.5 KB each, and 60 KB per day for the next committee |
| Your providers | At the start one `eth_getProof` for the blocks since the last finalized one, and 8 with 1,000 blocks each for the last 27 hours. Such an answer has about 3.5 MB. After that only if blocks were missed. They are counted as `internal` in `rpc_upstream_calls_total` |
| Memory | Less than 10 MB |

## Metrics

| Metric | Meaning |
|--------|---------|
| `rpc_light_client_block{kind="head"}` | The newest proven block. If it stops, nothing new is proven |
| `rpc_light_client_block{kind="finalized"}` | The newest finalized block that is proven |
| `rpc_checked_requests_total{method,outcome}` | Requests for the state of an account, see [State Proofs](#state-proofs) |
| `rpc_answer_checks_total{check="chain"}` | Answers that were compared with a proven block. `verified`: it is the proven one, and its content matches. `mismatch`: another block. `wrong`: counted in addition if this block is finalized. `unchecked`: the content could not be checked, or another block was requested by its hash |

If no block with this number is proven, nothing is counted.

## Code

- `light_client/follower.rs`: checks the signatures. The calculations are from `helios-consensus-core` (a16z, MIT), at a fixed version. It takes new blocks with fewer signatures than two thirds, so Prism checks this itself. The hard forks are also here
- `light_client/beacon.rs`: loads the data from beacon nodes
- `light_client/history.rs`: checks the proofs for older blocks
- `verification/state.rs`: checks the proof of an account and its storage. `upstream/router/state.rs` requests it
- `light_client/mod.rs`: starting point, choice of the beacon node, and the loop. `light_client::start` runs it in the background. `PrismRuntime` in the library does not start it
- `verification/proven.rs`: the proven blocks. They are always linked with each other or finalized
- `verification/mod.rs`: `compare_with_chain` compares an answer with them
- `cache/reorg_manager.rs`: `confirm_blocks` removes other blocks from the cache

The tests use recorded mainnet data, which contains a change of the committee.
