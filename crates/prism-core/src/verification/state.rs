//! Checks the state of an account against the state root of a block.
//!
//! `eth_getProof` returns the nodes on the path from the state root to a value. Their hashes show
//! that the value is in the state, or that there is none, so it does not matter who sent them.

use alloy_consensus::constants::KECCAK_EMPTY;
use alloy_primitives::{keccak256, Address, Bytes, B256, U256};
use alloy_trie::{proof::verify_proof, Nibbles, TrieAccount, EMPTY_ROOT_HASH};
use serde::Deserialize;
use serde_json::Value;

/// Why a proof is not used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ProofError {
    /// This says nothing about whether the values are right.
    #[error("the proof cannot be read: {0}")]
    Unreadable(String),
    /// The values are not those of the block.
    #[error("the proof of {0} does not match the block")]
    Wrong(&'static str),
}

/// An answer to `eth_getProof`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_field_names)]
pub(crate) struct AccountProof {
    nonce: U256,
    balance: U256,
    storage_hash: B256,
    code_hash: B256,
    account_proof: Vec<Bytes>,
    storage_proof: Vec<StorageProof>,
}

/// The proof for one storage slot.
#[derive(Debug, Deserialize)]
pub(crate) struct StorageProof {
    pub(crate) value: U256,
    proof: Vec<Bytes>,
}

impl AccountProof {
    pub(crate) fn read(answer: Value) -> Result<Self, ProofError> {
        serde_json::from_value(answer).map_err(|error| ProofError::Unreadable(error.to_string()))
    }

    /// Returns the account if the state with this root contains it like this. If it proves that
    /// there is no such account, the result is an empty one.
    ///
    /// This says nothing about the storage, see [`Self::verify_slots`].
    pub(crate) fn verify(
        &self,
        state_root: B256,
        address: Address,
    ) -> Result<TrieAccount, ProofError> {
        let nonce = self.nonce.try_into();
        let nonce = nonce.map_err(|_| ProofError::Unreadable("the nonce is too large".into()))?;
        let account = TrieAccount::new(nonce, self.balance, self.storage_hash, self.code_hash);
        let key = Nibbles::unpack(keccak256(address));
        let is_proven = |value| verify_proof(state_root, key, value, &self.account_proof).is_ok();
        if is_proven(Some(alloy_rlp::encode(account))) {
            return Ok(account);
        }
        // Some providers return zeros as the hashes of an account that does not exist
        let is_empty = nonce == 0 &&
            self.balance.is_zero() &&
            [KECCAK_EMPTY, B256::ZERO].contains(&self.code_hash) &&
            [EMPTY_ROOT_HASH, B256::ZERO].contains(&self.storage_hash);
        if is_empty && is_proven(None) {
            return Ok(TrieAccount::default());
        }
        Err(ProofError::Wrong("the account"))
    }

    /// Returns the values of these storage slots if the storage of the account contains them.
    ///
    /// The order is the one of the request. The keys in the answer are not used, because the path
    /// is calculated here.
    pub(crate) fn verify_slots(
        &self,
        account: &TrieAccount,
        slots: impl ExactSizeIterator<Item = B256>,
    ) -> Result<Vec<U256>, ProofError> {
        if self.storage_proof.len() != slots.len() {
            return Err(ProofError::Unreadable("the number of slots is wrong".into()));
        }
        let verify = |(slot, StorageProof { value, proof }): (B256, &StorageProof)| {
            let key = Nibbles::unpack(keccak256(slot));
            // A slot with the value zero is not stored
            let expected = (!value.is_zero()).then(|| alloy_rlp::encode(value));
            verify_proof(account.storage_root, key, expected, proof)
                .map(|()| *value)
                .map_err(|_| ProofError::Wrong("a storage slot"))
        };
        slots.zip(&self.storage_proof).map(verify).collect()
    }
}

/// Returns `true` if this is the code of the account.
pub(crate) fn is_code_of(account: &TrieAccount, code: &[u8]) -> bool {
    keccak256(code) == account.code_hash
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy_trie::{proof::ProofRetainer, HashBuilder};
    use serde_json::json;

    /// A state with some accounts, which can prove its content like a provider.
    #[derive(Clone, Default)]
    pub(crate) struct TestState {
        accounts: Vec<(Address, TrieAccount, Vec<(B256, U256)>)>,
    }

    fn build(leaves: &[(B256, Vec<u8>)], target: B256) -> (B256, Vec<Bytes>) {
        let mut leaves: Vec<_> =
            leaves.iter().map(|(key, value)| (keccak256(key_bytes(key)), value)).collect();
        leaves.sort_unstable();
        let retainer = ProofRetainer::new(vec![Nibbles::unpack(target)]);
        let mut builder = HashBuilder::default().with_proof_retainer(retainer);
        for (key, value) in leaves {
            builder.add_leaf(Nibbles::unpack(key), value);
        }
        let root = builder.root();
        let nodes = builder.take_proof_nodes().into_nodes_sorted();
        (root, nodes.into_iter().map(|(_, node)| node).collect())
    }

    /// Addresses are kept as words, with the zeros of the word in front.
    fn key_bytes(key: &B256) -> &[u8] {
        if key.starts_with(ADDRESS_MARK) {
            &key[12..]
        } else {
            &key[..]
        }
    }

    const ADDRESS_MARK: &[u8] = &[0xff; 12];

    fn address_key(address: Address) -> B256 {
        let mut key = B256::repeat_byte(0xff);
        key[12..].copy_from_slice(address.as_slice());
        key
    }

    impl TestState {
        pub(crate) fn add(
            &mut self,
            address: Address,
            (nonce, balance): (u64, u64),
            code: &[u8],
            storage: &[(B256, U256)],
        ) {
            let leaves = Self::storage_leaves(storage);
            let (storage_root, _) = build(&leaves, B256::ZERO);
            let account =
                TrieAccount::new(nonce, U256::from(balance), storage_root, keccak256(code));
            self.accounts.push((address, account, storage.to_vec()));
        }

        fn storage_leaves(storage: &[(B256, U256)]) -> Vec<(B256, Vec<u8>)> {
            storage.iter().map(|(slot, value)| (*slot, alloy_rlp::encode(value))).collect()
        }

        fn prove_account(&self, address: Address) -> (B256, Vec<Bytes>) {
            let encode = |(address, account, _): &(Address, TrieAccount, _)| {
                (address_key(*address), alloy_rlp::encode(account))
            };
            let leaves: Vec<_> = self.accounts.iter().map(encode).collect();
            build(&leaves, keccak256(address))
        }

        pub(crate) fn root(&self) -> B256 {
            self.prove_account(Address::ZERO).0
        }

        /// Returns the answer to `eth_getProof`.
        pub(crate) fn proof(&self, address: Address, slots: &[B256]) -> Value {
            let known = self.accounts.iter().find(|(other, ..)| *other == address);
            let (account, storage) =
                known.map_or_default(|(_, account, storage)| (*account, storage.clone()));
            let leaves = Self::storage_leaves(&storage);
            let prove_slot = |slot: &B256| {
                let value = storage.iter().find(|(other, _)| other == slot);
                let value = value.map_or_default(|(_, value)| *value);
                let proof = if storage.is_empty() {
                    vec![]
                } else {
                    build(&leaves, keccak256(slot)).1
                };
                json!({"key": slot, "value": value, "proof": proof})
            };
            json!({
                "address": address,
                "nonce": format!("{:#x}", account.nonce),
                "balance": account.balance,
                "storageHash": account.storage_root,
                "codeHash": account.code_hash,
                "accountProof": self.prove_account(address).1,
                "storageProof": slots.iter().map(prove_slot).collect::<Vec<_>>(),
            })
        }
    }

    pub(crate) fn address(number: u8) -> Address {
        Address::repeat_byte(number)
    }

    pub(crate) fn slot(number: u64) -> B256 {
        B256::from(U256::from(number))
    }

    /// Some accounts without code, and one contract with two storage slots.
    pub(crate) fn state() -> TestState {
        let mut state = TestState::default();
        for number in 1..=40 {
            state.add(address(number), (u64::from(number), 1000 + u64::from(number)), &[], &[]);
        }
        let storage = [(slot(0), U256::from(7)), (slot(5), U256::MAX)];
        state.add(address(200), (1, 0), &[0x60, 0x01], &storage);
        state
    }

    fn verify(
        state_root: B256,
        address: Address,
        slots: &[B256],
        proof: Value,
    ) -> Result<(TrieAccount, Vec<U256>), ProofError> {
        let proof = AccountProof::read(proof)?;
        let account = proof.verify(state_root, address)?;
        let values = proof.verify_slots(&account, slots.iter().copied())?;
        Ok((account, values))
    }

    #[test]
    fn test_accounts_and_slots_are_proven() {
        let (state, root) = (state(), state().root());
        let (account, _) = verify(root, address(3), &[], state.proof(address(3), &[])).unwrap();
        assert_eq!((account.nonce, account.balance), (3, U256::from(1003)));
        assert!(is_code_of(&account, &[]));

        // The third one is not stored
        let slots = [slot(5), slot(0), slot(1)];
        let proof = state.proof(address(200), &slots);
        let (account, values) = verify(root, address(200), &slots, proof).unwrap();
        assert_eq!(values, [U256::MAX, U256::from(7), U256::ZERO]);
        assert!(is_code_of(&account, &[0x60, 0x01]) && !is_code_of(&account, &[]));

        // An account without storage has an empty proof
        let proof = state.proof(address(3), &[slot(1)]);
        let (_, values) = verify(root, address(3), &[slot(1)], proof).unwrap();
        assert_eq!(values, [U256::ZERO]);
    }

    #[test]
    fn test_a_missing_account_is_proven() {
        let (state, root) = (state(), state().root());
        let mut proof = state.proof(address(99), &[slot(1)]);
        let empty = (TrieAccount::default(), vec![U256::ZERO]);
        assert_eq!(verify(root, address(99), &[slot(1)], proof.clone()), Ok(empty.clone()));
        proof["codeHash"] = json!(B256::ZERO);
        proof["storageHash"] = json!(B256::ZERO);
        assert_eq!(verify(root, address(99), &[slot(1)], proof.clone()), Ok(empty));
        proof["codeHash"] = json!(B256::repeat_byte(1));
        assert!(verify(root, address(99), &[slot(1)], proof).is_err());
    }

    #[test]
    fn test_falsified_values_are_refused() {
        let (state, root) = (state(), state().root());
        let slots = [slot(0), slot(1)];
        let right = state.proof(address(200), &slots);
        assert!(verify(root, address(200), &slots, right.clone()).is_ok());
        for (path, value) in [
            ("/balance", json!("0x1")),
            ("/nonce", json!("0x2")),
            ("/codeHash", json!(KECCAK_EMPTY)),
            ("/storageHash", json!(EMPTY_ROOT_HASH)),
            ("/accountProof", json!([])),
            ("/storageProof/0/value", json!("0x8")),
            ("/storageProof/0/value", json!("0x0")),
            ("/storageProof/1/value", json!("0x1")),
            ("/storageProof/0/proof", json!([])),
        ] {
            let mut proof = right.clone();
            *proof.pointer_mut(path).unwrap() = value;
            let result = verify(root, address(200), &slots, proof);
            assert!(matches!(result, Err(ProofError::Wrong(_))), "{path}: {result:?}");
        }
        // The proof of another account, slot or block
        assert!(verify(root, address(3), &slots, right.clone()).is_err());
        assert!(verify(root, address(200), &[slot(1), slot(0)], right.clone()).is_err());
        assert!(verify(B256::repeat_byte(1), address(200), &slots, right.clone()).is_err());
        // Says that an account does not exist
        let mut missing = state.proof(address(99), &[]);
        assert!(verify(root, address(3), &[], missing.clone()).is_err());
        missing["accountProof"] = state.proof(address(3), &[])["accountProof"].clone();
        assert!(verify(root, address(3), &[], missing).is_err());
        // Cut off
        let mut cut = state.proof(address(3), &[]);
        for (name, value) in [("nonce", json!("0x0")), ("balance", json!("0x0"))] {
            cut[name] = value;
        }
        while !cut["accountProof"].as_array().unwrap().is_empty() {
            cut["accountProof"].as_array_mut().unwrap().pop();
            assert!(verify(root, address(3), &[], cut.clone()).is_err());
        }
    }

    #[test]
    fn test_other_formats_are_not_called_wrong() {
        let root = state().root();
        let mut wrong_count = state().proof(address(3), &[slot(1)]);
        wrong_count["storageProof"] = json!([]);
        let mut large_nonce = state().proof(address(3), &[slot(1)]);
        large_nonce["nonce"] = json!("0x10000000000000000");
        for proof in [Value::Null, json!({}), wrong_count, large_nonce] {
            let result = verify(root, address(3), &[slot(1)], proof);
            assert!(matches!(result, Err(ProofError::Unreadable(_))), "{result:?}");
        }
    }
}
