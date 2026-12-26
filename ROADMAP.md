# Roadmap

Ideas for the next versions of Prism. The [changelog](CHANGELOG.md) lists what is already done.

Not decided yet:

- Make the limit of 10,000 blocks for `eth_getLogs` configurable.
- Allow requests larger than 1 MB, for example for big batches or for transactions with several blobs.
- Cache `eth_call` for blocks that do not change anymore.
- Replace the library `chrono`, which is not maintained anymore.
