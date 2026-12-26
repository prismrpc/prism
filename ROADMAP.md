# Roadmap

What is planned for Prism. The [changelog](CHANGELOG.md) lists what is already done.

## 0.2.0: methods for wallets, dapps and bots

Prism only accepts methods that read blocks, transactions, receipts, logs, balances and code. The next version adds the ones that most applications also need, so that they can use Prism as their only endpoint:

| Method | What has to be considered |
|--------|---------------------------|
| `eth_call` | The most frequent request of many applications. The result depends on the block, so it can only be cached for blocks that do not change anymore. Expensive calls must not block providers |
| `eth_getTransactionCount` | With `pending`, providers give different answers, because each has its own pending transactions |
| `eth_estimateGas` | Like `eth_call`. Reverts have to reach the client with their data |
| `eth_sendRawTransaction` | Must be sent on purpose and not by accident: a retry, hedging or consensus can send the same transaction to a second provider. That one answers with an error such as "already known", although the transaction was accepted |

For all of them:

- Choose a provider that has the requested block, as for `eth_getBalance`.
- Consensus must not penalize providers for the latest or pending block.
- Update the documentation and the website, which send users to their provider for these methods.

## Ideas

Not decided yet:

- Make the limit of 10,000 blocks for `eth_getLogs` configurable.
- Allow requests larger than 1 MB, for example for big batches.
- Replace the library `chrono`, which is not maintained anymore.
