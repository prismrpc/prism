//! Which data the cache may keep if methods need consensus.

/// A part of the cache. Several methods are answered from each of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachedData {
    /// Blocks with the hashes of their transactions
    Blocks,
    /// Transactions, which also complete blocks with full transactions
    Transactions,
    /// Receipts, single ones and those of a block
    Receipts,
    /// Logs, and which blocks have no others
    Logs,
}

impl CachedData {
    /// Returns the methods that are answered with this data.
    pub(super) fn methods(self) -> &'static [&'static str] {
        match self {
            // The hashes in a block tell which receipts it has
            Self::Blocks => &["eth_getBlockByNumber", "eth_getBlockByHash", "eth_getBlockReceipts"],
            Self::Transactions => {
                &["eth_getTransactionByHash", "eth_getBlockByNumber", "eth_getBlockByHash"]
            }
            Self::Receipts => &["eth_getTransactionReceipt", "eth_getBlockReceipts"],
            Self::Logs => &["eth_getLogs"],
        }
    }
}
