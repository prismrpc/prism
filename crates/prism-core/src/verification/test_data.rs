//! Real blocks and transactions.

use serde_json::Value;

/// Two blocks of the test network Hoodi. The first one has transactions of the types 0, 2 and 3,
/// the second one also type 4 and a new contract.
pub(crate) fn hoodi() -> [TestBlock; 2] {
    [
        TestBlock::read(include_str!("test_data/hoodi-1049850.json")),
        TestBlock::read(include_str!("test_data/hoodi-1712890.json")),
    ]
}

/// A block from before the hard fork that added the status of a transaction to its receipt.
pub(crate) fn before_byzantium() -> TestBlock {
    TestBlock::read(include_str!("test_data/mainnet-1000000.json"))
}

/// Transactions of the types 1, 2 and 4.
pub(crate) fn transactions() -> [Value; 3] {
    serde_json::from_str(include_str!("test_data/mainnet-transactions.json")).unwrap()
}

/// A block with full transactions, and its receipts.
#[derive(Clone)]
pub(crate) struct TestBlock {
    pub(crate) block: Value,
    pub(crate) receipts: Value,
}

impl TestBlock {
    fn read(json: &str) -> Self {
        let mut all: Value = serde_json::from_str(json).unwrap();
        Self { block: all["block"].take(), receipts: all["receipts"].take() }
    }

    /// Returns the block as a provider sends it if only the hashes of the transactions are
    /// requested.
    pub(crate) fn with_hashes(&self) -> Value {
        let mut block = self.block.clone();
        for transaction in block["transactions"].as_array_mut().unwrap() {
            *transaction = transaction["hash"].take();
        }
        block
    }
}
