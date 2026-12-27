//! What a calculation depends on, and what a difference from it means.

use super::{header::HeaderFields, transaction::Kind};

/// The types of the transactions or receipts in a block. One bit for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(super) struct Types(u8);

impl FromIterator<u8> for Types {
    fn from_iter<T: IntoIterator<Item = u8>>(types: T) -> Self {
        // Only the types from 0 to 4 are known
        Self(types.into_iter().fold(0, |all, number| all | 1_u8.wrapping_shl(number.into())))
    }
}

/// A way to calculate a value that is also part of the answer.
///
/// Each variant contains what the calculation depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Rule {
    /// The hash of a header with these optional fields
    HeaderHash(HeaderFields),
    /// The answer is about the requested hash
    RequestedHash,
    /// The answer is about the requested block number
    RequestedNumber,
    /// Whether there are uncles
    Uncles,
    WithdrawalsRoot(HeaderFields),
    /// The root of a list without withdrawals, on a chain that can store something else there
    NoWithdrawals,
    TransactionHash(Kind),
    Sender(Kind),
    TransactionsRoot(Types),
    /// The hashes of all transactions of a block that was checked before
    TransactionHashes,
    ReceiptsRoot {
        types: Types,
        has_status: bool,
        is_before_london: bool,
    },
    /// Hash and number of the block, and the index in it
    Position,
    /// Hash, sender and recipient in a receipt are the ones of the transaction
    ReceiptOfTransaction,
    ContractAddress,
    /// The chain ID, the parity of the signature and the signers of authorizations
    SignatureFields,
    GasPrice,
    BlockTimestamp,
    GasUsed,
    BlobGasUsed,
    LogIndex,
}

/// The form of the data in an answer, see [`Rule::form`]. `None` if there is only one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Form(Option<u8>);

impl Form {
    pub(super) fn is_same(self, other: Self) -> bool {
        self.0.is_none() || other.0.is_none() || self == other
    }
}

/// What a difference means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Weight {
    /// The content and its hash do not belong together. Another provider is asked
    Hash,
    /// This part of the block is not checked, but the header can be right. The networks of the OP
    /// Stack use the root of the withdrawals for something else, for example
    BesideHeader,
    /// No hash covers the field, and client software fills it in different ways. Only counted
    Field,
}

impl Rule {
    pub(super) fn weight(self) -> Weight {
        match self {
            Self::HeaderHash(_) |
            Self::RequestedHash |
            Self::RequestedNumber |
            Self::TransactionHash(_) |
            Self::Sender(_) |
            Self::WithdrawalsRoot(_) |
            Self::TransactionsRoot(_) |
            Self::TransactionHashes |
            Self::ReceiptsRoot { .. } |
            Self::Position |
            Self::ReceiptOfTransaction |
            Self::ContractAddress => Weight::Hash,
            Self::NoWithdrawals => Weight::BesideHeader,
            Self::Uncles |
            Self::SignatureFields |
            Self::GasPrice |
            Self::BlockTimestamp |
            Self::GasUsed |
            Self::BlobGasUsed |
            Self::LogIndex => Weight::Field,
        }
    }

    /// Returns in which form the answer has the data, if there are several. Client software can
    /// leave out a new field of the header, or return old receipts with a status. Such an answer
    /// does not match, but this does not make it wrong.
    pub(super) fn form(self) -> Form {
        match self {
            Self::HeaderHash(HeaderFields(fields)) => Form(Some(fields)),
            Self::ReceiptsRoot { has_status, .. } => Form(Some(u8::from(has_status))),
            _ => Form(None),
        }
    }

    /// Returns what is compared, for logs.
    pub(super) fn describe(self) -> &'static str {
        match self {
            Self::HeaderHash(_) => "hash of the header",
            Self::RequestedHash => "requested hash",
            Self::RequestedNumber => "requested block number",
            Self::Uncles => "existence of uncles",
            Self::WithdrawalsRoot(_) | Self::NoWithdrawals => "root of the withdrawals",
            Self::TransactionHash(_) => "hash of a transaction",
            Self::Sender(_) => "sender of a transaction",
            Self::TransactionsRoot(_) => "root of the transactions",
            Self::TransactionHashes => "hashes of the transactions",
            Self::ReceiptsRoot { .. } => "root of the receipts",
            Self::Position => "position in the block",
            Self::ReceiptOfTransaction => "transaction of a receipt",
            Self::ContractAddress => "address of a new contract",
            Self::SignatureFields => "signature of a transaction",
            Self::GasPrice => "gas price",
            Self::BlockTimestamp => "timestamp of the block",
            Self::GasUsed => "used gas",
            Self::BlobGasUsed => "used blob gas",
            Self::LogIndex => "position of a log",
        }
    }
}
