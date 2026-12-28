# Verification Module

**Modules**: `crates/prism-core/src/verification/` and `crates/prism-core/src/upstream/answers.rs`

## Overview

The hash of a block covers its header, and the header covers the transactions and the receipts of the block. So an answer that was changed, cut off or mixed up does not match its own hash. Prism calculates the hashes again and compares them.

If an answer does not match, Prism asks up to two other providers. An answer that matches is used and cached. If there is none, the client gets one that does not match, which is not cached. Only if this one is [certainly wrong](#what-happens-with-a-difference), the client gets an error.

```toml
[verification]
enabled = true   # Default
strict = false   # Default. With true, the client gets an error if no answer matches
```

Use `strict = true` only for chains whose hashes Prism can calculate, see [Chains](#chains). On others, requests for blocks can fail.

There are no additional requests as long as the answers match.

## What It Does Not Tell

**The content is only checked against the block hash. Nothing here shows that the block with this hash is part of the chain.** A provider can invent a whole block with a hash that fits, or return an old block that was replaced. On Ethereum mainnet, the optional [light client](../light-client/README.md) proves the block hash. On other chains, compare it between providers with [consensus](../consensus/README.md).

Not checked at all:

- `eth_getLogs`, `eth_getTransactionReceipt`, `eth_call`, balances, storage, nonces, gas prices and everything else that is not in the table below. The answer has no hash that covers them. Receipts and logs can be [compared with their blocks](#single-receipts-and-logs), which needs more requests. On Ethereum mainnet, balances, nonces, code and storage can be requested with a [proof](../light-client/README.md#state-proofs)
- The receipts of a block whose header Prism has not checked before. They are checked if the block itself was requested or announced earlier
- The transaction hashes in a block that was requested without full transactions, unless Prism has checked the full block before
- An answer that says that something does not exist, and an empty list of receipts for a block number or a tag
- The pending block, which has no hash
- The announcement of a new block over WebSocket. The block that is loaded after it is checked against the announced hash
- Prism's own requests for the newest and the finalized block, because reorgs have to be noticed on every chain
- What was cached while the check was off

Not checked in the answers below:

- An empty list of withdrawals that does not match is only counted, except on Ethereum, Sepolia, Hoodi and Gnosis. Networks of the OP Stack have no withdrawals and use their root for something else
- If a block has uncles, only their existence is compared, and a difference is only counted
- Fields that no hash covers: `size`, `totalDifficulty`, `blobGasPrice`, and additional fields of BNB Smart Chain (`milliTimestamp`), Base (`timestampMs`), Sonic (`epoch`, `timestampNano`) and Arbitrum (`l1BlockNumber`, `sendCount`, `sendRoot`)
- Fields that can be calculated, but that client software fills in different ways: `gasPrice`, `effectiveGasPrice`, `gasUsed` and `blobGasUsed` of a receipt, `logIndex`, `removed`, `blockTimestamp`, and the chain ID, the parity and the signers that are repeated in a transaction. Differences are only counted, so a changed value is returned and cached
- `contractAddress` if the transaction failed, or if it is missing
- `from`, `to`, `transactionHash` and `contractAddress` of receipts, if Prism has not checked the block with full transactions before
- Position and `gasPrice` of a single transaction, if its block is not known
- Fields that the answer does not have

**It finds errors, not every attack.** An answer with anything that Prism does not know is passed on without a check. A provider that falsifies answers on purpose can add an unknown field to avoid it.

## What Is Checked

| Request | Compared |
|---------|----------|
| `eth_getBlockByNumber`, `eth_getBlockByHash` | The hash of the header, the requested number or hash, and the root of the withdrawals |
| The same with full transactions | Also the hash and the sender of each transaction, the root of all transactions, and their position in the block |
| `eth_getTransactionByHash` | The hash and the sender. The position if Prism has checked the block with its transactions |
| `eth_getBlockReceipts` | The requested number or hash, and the root of the receipts in the header, which covers the status, the gas and all logs. Also the block and the position of each receipt and log. If the transactions of the block are known, also hash, sender, recipient and the address of a new contract |
| New blocks that are announced over WebSocket | The block with its transactions, and its receipts with their logs, before they are stored |

## Single Receipts and Logs

No hash covers a single receipt or the result of a filter. A provider can change them, or leave out logs, and nothing in the answer shows it. But the header of a block covers all of its receipts together. With these settings, Prism uses this:

```toml
[verification]
receipts = true        # Default: false
logs = true            # Default: false
max_log_blocks = 100   # Default
```

**`receipts`**: for `eth_getTransactionReceipt`, Prism also requests the block and all of its receipts, compares them, and returns the receipt from there. If a provider sent another one, it gets a worse score, and for a minute it is only asked if there is no other one. If nobody has receipts that match, or nobody has a block that contains the transaction, the client gets an error.

**`logs`**: for `eth_getLogs`, Prism does not ask for the logs. It requests the header of each block, which says if the block can have such logs. If so, it requests the block and its receipts, compares them, and takes the logs from there. So no log can be changed, invented or left out. If the receipts do not match, the client gets an error.

All blocks in the answer are from one chain. Each block names the hash of the one before it, and Prism compares them. After a reorg, some blocks can be from the old chain, because they are still in the cache or because the providers do not agree yet. The last block of the range decides then, and the ones that do not fit are requested by their hash. If no provider has them, or if the last block contradicts a block that the light client has proven, the request is answered as without the setting. For a finalized block or with `strict = true`, the client gets an error in the second case.

If an answer cannot be checked, for example because of an unknown field, up to two other providers are asked. So a single provider cannot avoid the check. This also applies to `gasUsed`, `effectiveGasPrice`, `blobGasUsed` and `blockTimestamp`: no hash covers them, but Prism calculates them, and prefers a provider that has them right.

As for all other checks, this shows that the content belongs to the block. That the block is part of the chain needs the [light client](../light-client/README.md) or [consensus](../consensus/README.md).

| | Requests to providers |
|---|---|
| First receipt of a block | Up to 3 instead of 1. After that, the cache has all receipts of the block |
| Logs | For each block 1, and 2 more if it can have logs that belong to the filter, instead of 1 for all blocks together |
| New blocks with a WebSocket connection | 0, because they are in the cache already |

Measured on mainnet with one provider that answers in about 45 ms (median of 40 requests, blocks that are not in the cache):

| | Without the check | With the check |
|---|---|---|
| First receipt of a block | 44 ms | 150 ms |
| Further receipts of the block | 45 ms | 1 ms |
| Logs of one block | 43 ms | 145 ms |

So `logs` fits applications that follow the newest blocks, and not those that read long ranges of old ones. A range with more than `max_log_blocks` blocks is not checked.

These are answered as without the settings:

- A transaction without a receipt. There is nothing to compare, so a provider can still say that a transaction does not exist
- Logs of more than `max_log_blocks` blocks, of blocks that Prism does not know yet, or with the tags `pending`, `safe` and `finalized`
- Blocks with something that Prism does not know, for example a new type of transactions, or with a missing or wrong field that no hash covers, if up to three providers all have this. The answer then comes from a single provider
- Requests for which no provider offers `eth_getBlockReceipts`

They are not cached, so all receipts and logs in the cache are checked. This also applies if only one of the settings is on: with `receipts`, logs are only cached if they come from checked receipts, and with `logs`, a single receipt is not cached. New blocks from a WebSocket connection are only stored with their receipts if those were checked completely. Both settings need the cache.

If [consensus](../consensus/README.md) is used for `eth_getTransactionReceipt` or `eth_getLogs`, these settings replace it: the answer is taken from the block. So `eth_getBlockByNumber` has to be in `consensus.methods` as well.

Prism loads up to 8 blocks at the same time for one request, and up to 64 for all requests for logs together. A batch with many requests for logs still causes many requests to providers. If clients can send any request, set a low `max_log_blocks`. `rpc_checked_requests_total{method,outcome}` counts how many requests are `checked`, `not_checked` or `wrong` (an error).

Use them only for chains whose receipts Prism can check, see [Chains](#chains). On others, requests can fail.

## What Happens With a Difference

Not every chain calculates hashes like Ethereum, and a hard fork can change it. So a difference is a reason to ask other providers, and no judgement by itself. The answer is set aside, and up to two other providers are asked one after the other, for at most 5 seconds each. For `latest`, this can happen a second time if another provider has a newer block.

An answer that matches the same block hash is used at once, and cached. Otherwise, this is the order:

1. Content that two providers have, although it does not match or cannot be checked. It is not cached.
2. An answer that matches, but is about another block. This happens for `latest`, or if one of both blocks was made up. If a block number was requested and nobody confirms this block, it is not cached.
3. An answer that cannot be checked. Nobody knows which one is right, so it is not cached.
4. The first answer, which is not cached. It does not matter why the others have no better one: an error, a rate limit, a method that is not supported, or `null`.

If the first answer is certainly wrong, 2 and 3 are cached as usual. Instead of 4, the client gets another answer that does not match but is not certainly wrong, or an error if there is none. If only the withdrawals of the first answer do not match, 2 needs two providers with the same block, and 3 does not apply.

If the client gets an answer that does not match, there is a warning in the log, at most once per minute. With `strict = true`, it gets an error instead. An answer that cannot be checked is still used with `strict`.

**Certainly wrong** is an answer if another provider had content that matches the same hash, in the same form. This also counts if it was before this request. Such an answer is never used. If there is no other one, the client gets an error, also without `strict`. "The same form" means the same optional fields in the header, and for receipts that both have a status or both have none. A provider that leaves out a new field, or that returns `status` for very old receipts, does not match, but it is not wrong.

A block or receipts from WebSocket that do not match are not stored. If only the receipts do not match, the block is stored. The first request for them asks the providers again.

### What Happens to the Provider

As long as its answer is not certainly wrong, nothing. If it is, there is a warning in the log, its [score](../scoring/README.md) gets worse, and for a minute it is only asked if there is no other provider.

A difference never opens the circuit breaker and does not make a provider unhealthy. So the check cannot take a provider out of service.

### Chains With Other Rules

On a chain that calculates something in another way, every answer would be requested from several providers, and nothing would be cached. So Prism suspends a calculation

- if two providers have the same content that does not match, for three different blocks, or
- if nothing has matched for ten different blocks, for example because there is only one provider.

Then these answers are used and cached as if there was no check, and there is a warning in the log. Content that is certainly wrong is still not used.

A calculation includes what it depends on, for example the optional fields of the header or the types of the transactions in the block. One answer that matches ends the suspension. After a restart, Prism starts from the beginning. With `strict = true`, nothing is suspended.

If only one provider works, and it returns wrong content for ten blocks in a row, this also suspends the calculation. If this must not happen, use `strict`.

This works if the calculation never fits. If it fits some blocks of a chain, the others cost up to two more calls and are not cached.

### What a Provider That Lies Can Do

It can invent blocks or add unknown fields, as described above. In addition, it can prevent or end a suspension with invented blocks that match. On a chain with other rules, this costs calls, and answers are not cached. Without consensus, its answer can also be used there although another provider was asked first, unless two other providers have the same content. It is not cached then.

It cannot take another provider out of service, and it cannot make one look wrong, because this needs other content for the same hash. The exception is a chain that has normal transactions whose sender did not sign them: an answer with the signer instead of the sender matches there.

## Chains

Tested with real blocks. "Header" means that only the header is checked, because the block contains transactions of the chain itself.

| Chain | Blocks | Receipts |
|-------|--------|----------|
| Ethereum, all hard forks up to Osaka, and Sepolia and Hoodi with the next one | Full | Yes. Before Byzantium only from providers that return `root`, see below |
| BNB Smart Chain, Gnosis since the merge, Linea, Sonic | Full | Yes |
| Polygon | Full. Only the header if a block contains a state sync | Yes, except for blocks with a state sync |
| Optimism, Base, Unichain, Mantle, Celo | Header, without withdrawals | No |
| Arbitrum | Header | No |
| zkSync, Avalanche, Berachain, Gnosis before the merge | No | No |

Single transactions are checked on most chains if they have one of the types 0 to 4.

Some providers return `status` in receipts from before the Byzantium hard fork, although the hash contains something else. These receipts do not match, so answers with `root` are preferred. If there is none, the receipts are used without the cache.

## With Consensus

With [`compare_hashes = true`](../consensus/configuration.md#compare_hashes-bool), one provider sends a block or its receipts, and the others only confirm the hash. Otherwise:

An answer that does not match is a normal vote, but the result is not cached if it wins. So a majority wins against a single provider, whatever that one sends. The exception are answers that are certainly wrong: they are no votes. This is also the case on a chain that has transactions whose sender did not sign them, see above. If the winner does not match, no provider is penalized.

If an answer only has another form than one that matches the same hash, the one that matches is preferred. With `failure_behavior` or `dispute_behavior` set to `ReturnError`, this needs `min_count` answers that match.

Further providers are asked until enough of them agree. With `failure_behavior = "ReturnError"`, an answer that is certainly wrong only counts as a failure if there are fewer than `min_count` others. With `strict = true`, answers that do not match are never votes, and the client gets an error if there is no other.

## Metrics and Logs

`rpc_answer_checks_total{upstream,check,outcome}` counts the parts of the checked answers.

| `check` | Part |
|---------|------|
| `header` | The header of a block |
| `transactions` | All transactions of a block |
| `withdrawals` | The withdrawals of a block |
| `transaction` | A single transaction |
| `receipts` | All receipts of a block with their logs |
| `receipt_transactions` | Hash, sender, recipient and new contract in these receipts |
| `fields` | Fields that no hash covers |
| `state` | The state of an account, compared with a proven block. Only with [state proofs](../light-client/README.md#state-proofs) |
| `chain` | Whether it is the block that the [light client](../light-client/README.md) has proven. Only counted if there is one |

| `outcome` | Meaning |
|-----------|---------|
| `verified` | All of it was compared and matches |
| `mismatch` | It does not match the hash. Other providers were asked |
| `wrong` | Counted in addition if the answer is certainly wrong |
| `differs` | A difference that does not matter for the hash |
| `unchecked` | Nothing was compared, or fields were missing |
| `suspended` | It does not match, but the calculation does not fit this chain |

A provider with many `wrong` has wrong data. If providers have many `mismatch`, but no `wrong`, the chain has other rules, or they return the data in another form.

## Performance

Measured with mainnet blocks of 150 to 250 transactions on a Ryzen 9 7950X3D:

| Check | Time |
|-------|------|
| Header | 0.03 ms |
| Single transaction | 0.03 ms |
| Block with full transactions | 1 to 5 ms with several cores, 5 to 10 ms with one |
| The same block from another provider | 1 to 4 ms |
| All receipts of a block | 1 to 3 ms |

Most of the time goes into the senders of the transactions, which are remembered. Large answers are checked on separate threads, so they do not hold up other requests, and not more at once than there are cores. Prism remembers 10,000 headers and 40,000 transactions to check receipts later. All of this takes about 10 MB.

`cargo bench -p prism-core --bench verification_benchmarks` measures a small block.

## Code

- `verification/fields.rs`, `header.rs`, `transaction.rs`, `receipt.rs`: read the JSON strictly and encode it as it is hashed. The hashes, the encoding, the tries and the signatures come from the `alloy` crates and `secp256k1`
- `verification/content.rs`: compares an answer with its hashes, without deciding anything
- `verification/rules.rs`: what each calculation depends on, and what a difference means
- `verification/doubts.rs`: suspends calculations that do not fit the chain
- `verification/proven.rs`: the blocks that the light client has proven
- `verification/mod.rs`: `Verifier` returns `Verified` with the parts that were compared, `Mismatch` or `Unchecked`
- `upstream/answers.rs`: sets answers aside and finds out who was wrong. `UpstreamEndpoint` checks every answer to a client here
- `upstream/router/smart.rs`: `ask_others` asks the other providers and chooses an answer. `upstream/consensus/engine.rs` does the same for consensus

In the library, `UpstreamManager::update_verification_config` changes the settings at runtime. The cache keeps what it has.
