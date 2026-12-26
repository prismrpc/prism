//! Calculates the hash of a signed transaction.

use sha3::{Digest, Keccak256};

/// Type of transactions with blobs (EIP-4844).
const BLOB_TRANSACTION: u8 = 3;

/// Newest transaction type whose hash is calculated as in EIP-2718 (EIP-7702).
const LAST_KNOWN_TYPE: u8 = 4;

/// Returns the hash of a signed transaction, as `eth_sendRawTransaction` gets it.
///
/// Returns `None` if this is not a hex string, or if the type of the transaction is unknown. Some
/// chains have types of their own, and calculate the hash in a different way.
///
/// # Examples
/// ```
/// use prism_core::utils::transaction_hash::transaction_hash;
///
/// assert_eq!(transaction_hash("0x7e01"), None);
/// assert_eq!(transaction_hash("transaction"), None);
/// ```
#[must_use]
pub fn transaction_hash(raw: &str) -> Option<String> {
    let raw = hex::decode(raw.strip_prefix("0x")?).ok()?;
    let mut hasher = Keccak256::new();
    match *raw.first()? {
        BLOB_TRANSACTION => {
            hasher.update([BLOB_TRANSACTION]);
            hasher.update(without_blobs(&raw[1..])?);
        }
        // Transactions without a type start with an RLP list
        1..=LAST_KNOWN_TYPE | 0xc0.. => hasher.update(&raw),
        _ => return None,
    }
    Some(format!("0x{}", hex::encode(hasher.finalize())))
}

/// Returns the part of a blob transaction that its hash is made of.
///
/// Transactions are sent together with their blobs, as a list that starts with the transaction.
/// The transaction itself is a list that starts with a number.
fn without_blobs(rlp: &[u8]) -> Option<&[u8]> {
    let (header, _) = list_lengths(rlp)?;
    let content = rlp.get(header..)?;
    match list_lengths(content) {
        Some((header, length)) => content.get(..header.checked_add(length)?),
        None => Some(rlp),
    }
}

/// Returns the lengths of the header and the content of an RLP list, or `None` if it is no list.
fn list_lengths(rlp: &[u8]) -> Option<(usize, usize)> {
    let first = *rlp.first()?;
    match first {
        0xc0..=0xf7 => Some((1, usize::from(first - 0xc0))),
        0xf8.. => {
            let header = 1 + usize::from(first - 0xf7);
            let length = rlp.get(1..header)?.iter().try_fold(0_usize, |length, byte| {
                length.checked_mul(256)?.checked_add(usize::from(*byte))
            })?;
            Some((header, length))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transaction_without_type() {
        // The example of EIP-155
        let raw =
            "0xf86c098504a817c800825208943535353535353535353535353535353535353535880de0b6b3a7\
                   6400008025a028ef61340bd939bc2195fe537567866003e1a15d3c71ff63e1590620aa636276a067\
                   cbe9d8997f761aecb703304b3800ccf555c9f3dc64214b297fb1966a3b6d83";
        assert_eq!(
            transaction_hash(raw).unwrap(),
            "0x33469b22e9f636356c4160a87eb19df52b7412e8eac32a4a55ffe88ea8350788"
        );
    }

    #[test]
    fn test_blobs_are_not_part_of_the_hash() {
        let hash = transaction_hash("0x03c20102");
        assert!(hash.is_some());
        // With blobs, commitments and proofs, and since EIP-7594 also with a version
        assert_eq!(transaction_hash("0x03c6c20102c0c0c0"), hash);
        assert_eq!(transaction_hash("0x03c7c2010201c0c0c0"), hash);
        // Lists with more than 55 bytes have a longer header
        let blobs = "00".repeat(60);
        assert_eq!(transaction_hash(&format!("0x03f83fc20102{blobs}")), hash);
        assert_ne!(transaction_hash("0x03c20103"), hash);
    }

    #[test]
    fn test_malformed_transactions_have_no_hash() {
        for raw in ["", "0x", "0x0", "f86c", "0xzz", "0x03", "0x0301", "0x03c3c80102", "0x03ff01"] {
            assert_eq!(transaction_hash(raw), None, "{raw}");
        }
        for unknown_type in ["0x00c0", "0x05c0", "0x71c0", "0x7ec0"] {
            assert_eq!(transaction_hash(unknown_type), None, "{unknown_type}");
        }
    }
}
