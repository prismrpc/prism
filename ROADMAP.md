# Roadmap

Ideas for the next versions of Prism. The [changelog](CHANGELOG.md) lists what is already done.

## Planned

In this order:

1. **Arbitrum, Optimism and Base.** They mostly work already: in short tests, blocks, receipts, logs and transactions came from the cache as on Ethereum. These chains have up to five blocks per second, so still missing are:
   - Fewer calls to providers for new blocks. Prism loads each one in advance, which is more than 800,000 calls per day on Base
   - Limits and defaults that fit short block times, for example for the blocks in the cache
   - Checks of all transactions and receipts against the block hash, not only of the header
   - Example configurations, and tests over a longer time
2. **A cache shared between several Prism instances.** One Prism can already be the provider of others, so they share its cache. Missing are a guide, and a test of what happens if the shared one fails.
3. **WebSocket connections from your app to Prism.** Requests and `eth_subscribe` for new blocks first, then for logs. Many apps can then share one subscription, which also survives the outage of a provider.
4. **OpenTelemetry tracing.** Shows where the time of a request goes: cache, choice of the provider, each call, checks. Off by default, because it must not slow down answers from the cache.
5. **Several chains in one Prism, and batches that mix them.** For now, run one Prism for each chain. JSON-RPC has no field for the chain, so apps would have to support such batches.

## Not decided yet

- Make the limit of 10,000 blocks for `eth_getLogs` configurable.
- Allow requests larger than 1 MB, for example for big batches or for transactions with several blobs.
- Cache `eth_call` for blocks that do not change anymore.
- Replace the library `chrono`, which is not maintained anymore.
