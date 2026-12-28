//! Proves older blocks with the state of a proven one.
//!
//! Since the hard fork Prague, a contract stores the hashes of the last 8191 blocks (EIP-2935). The
//! proof shows that a hash is in the state of the proven block, so it does not matter who sent it.

use super::follower::ProvenBlock;
use crate::verification::proven::BlockId;
use alloy_primitives::{address, keccak256, Address, Bytes, B256, U256};
use alloy_trie::{proof::verify_proof, Nibbles, TrieAccount};
use serde::Deserialize;
use serde_json::{json, Value};

const CONTRACT: Address = address!("0000F90827F1C53a10cb7A02335B175320002935");

/// How many blocks before a block its state contains.
pub(super) const LENGTH: u64 = 8191;

/// An answer to `eth_getProof`, without the fields that are not needed.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Answer {
    nonce: U256,
    balance: U256,
    storage_hash: B256,
    code_hash: B256,
    account_proof: Vec<Bytes>,
    storage_proof: Vec<StorageProof>,
}

#[derive(Deserialize)]
struct StorageProof {
    value: U256,
    proof: Vec<Bytes>,
}

/// Returns the parameters of `eth_getProof` for the hashes of these blocks.
pub(super) fn params(anchor: &ProvenBlock, numbers: &[u64]) -> Value {
    let slots: Vec<_> = numbers.iter().map(|number| format!("{:#x}", number % LENGTH)).collect();
    json!([CONTRACT, slots, format!("{:#x}", anchor.number)])
}

/// Returns the hashes of the blocks if the answer proves all of them.
pub(super) fn verify(
    anchor: &ProvenBlock,
    numbers: &[u64],
    answer: Value,
) -> Result<Vec<BlockId>, String> {
    let in_range = |number: &u64| *number < anchor.number && anchor.number - number <= LENGTH;
    if !numbers.iter().all(in_range) {
        return Err("a block is too old".into());
    }
    let answer: Answer = serde_json::from_value(answer).map_err(|error| error.to_string())?;
    let account = TrieAccount {
        nonce: answer.nonce.try_into().map_err(|_| "the nonce is too large")?,
        balance: answer.balance,
        storage_root: answer.storage_hash,
        code_hash: answer.code_hash,
    };
    let key = Nibbles::unpack(keccak256(CONTRACT));
    verify_proof(anchor.state_root, key, Some(alloy_rlp::encode(account)), &answer.account_proof)
        .map_err(|_| "the proof of the contract does not match the block")?;
    if answer.storage_proof.len() != numbers.len() {
        return Err("the number of proofs is wrong".into());
    }

    let mut blocks = Vec::with_capacity(numbers.len());
    for (number, StorageProof { value, proof }) in numbers.iter().zip(answer.storage_proof) {
        // The order of the answer is not trusted, because the key is calculated here
        let key = Nibbles::unpack(keccak256(B256::from(U256::from(number % LENGTH))));
        verify_proof(answer.storage_hash, key, Some(alloy_rlp::encode(value)), &proof)
            .map_err(|_| format!("the proof of block {number} does not match"))?;
        if value.is_zero() {
            return Err(format!("the hash of block {number} is not stored"));
        }
        blocks.push((*number, B256::from(value)));
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::{super::test_data::TestData, *};

    fn setup() -> (TestData, ProvenBlock, Vec<u64>) {
        let data = TestData::mainnet();
        let (number, hash) = data.head();
        let (parent_hash, state_root) = (B256::ZERO, data.state_root());
        let anchor = ProvenBlock { slot: 0, number, hash, parent_hash, state_root };
        let numbers = data.proven_hashes().into_iter().map(|(number, _)| number).collect();
        (data, anchor, numbers)
    }

    #[test]
    fn test_older_blocks_are_proven() {
        let (data, anchor, numbers) = setup();
        assert_eq!(anchor.number - numbers.last().unwrap(), LENGTH);
        assert_eq!(verify(&anchor, &numbers, data.proof()), Ok(data.proven_hashes()));
    }

    #[test]
    fn test_falsified_proofs_are_refused() {
        let (data, anchor, numbers) = setup();
        let other_state = ProvenBlock { state_root: B256::repeat_byte(1), ..anchor };
        assert!(verify(&other_state, &numbers, data.proof()).is_err());

        for (path, value) in [
            ("/storageProof/1/value", json!(B256::repeat_byte(7))),
            ("/storageProof/1/value", json!("0x0")),
            ("/storageProof/1/proof", json!([])),
            ("/storageHash", json!(B256::repeat_byte(7))),
            ("/accountProof", json!([])),
            ("/balance", json!("0x1")),
        ] {
            let mut proof = data.proof();
            *proof.pointer_mut(path).unwrap() = value;
            assert!(verify(&anchor, &numbers, proof).is_err(), "{path}");
        }
        assert!(verify(&anchor, &numbers, Value::Null).is_err());

        // Right values for other blocks
        let mut swapped = numbers.clone();
        swapped.swap(0, 1);
        assert!(verify(&anchor, &swapped, data.proof()).is_err());
        assert!(verify(&anchor, &numbers[1..], data.proof()).is_err());
    }

    /// The contract stores only one block per position, so an older one must not be mixed up.
    #[test]
    fn test_blocks_outside_of_the_range_are_refused() {
        let (data, anchor, numbers) = setup();
        for shift in [LENGTH, 2 * LENGTH] {
            let older: Vec<_> = numbers.iter().map(|number| number - shift).collect();
            assert!(verify(&anchor, &older, data.proof()).is_err());
        }
        assert!(verify(&anchor, &[anchor.number], data.proof()).is_err());
    }
}
