//! Reads transactions, encodes them as they are hashed and recovers their senders.

use super::{
    fields::{self, Fields},
    Reason,
};
use alloy_consensus::{
    transaction::{from_eip155_value, RlpEcdsaEncodableTx},
    SignableTransaction, Transaction, TxEip1559, TxEip2930, TxEip4844, TxEip7702, TxLegacy,
};
use alloy_eips::{
    eip2930::{AccessList, AccessListItem},
    eip7702::{Authorization, SignedAuthorization},
};
use alloy_primitives::{keccak256, Address, Signature, TxKind, B256, U256};
use serde_json::Value;

/// How a transaction is encoded: its type, and for the oldest type if the chain ID is part of the
/// signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Kind {
    pub(super) number: u8,
    pub(super) has_chain_id: bool,
}

/// What a transaction pays for gas.
#[derive(Debug, Clone, Copy)]
enum Price {
    Fixed(u128),
    Dynamic { max: u128, priority: u128 },
}

pub(super) struct ParsedTransaction<'a> {
    pub(super) kind: Kind,
    /// The transaction as it is stored in the block.
    pub(super) encoded: Vec<u8>,
    /// The hash of the content.
    pub(super) calculated_hash: B256,
    /// What the provider says.
    pub(super) hash: B256,
    pub(super) from: Address,
    /// `None` if the transaction creates a contract.
    pub(super) to: Option<Address>,
    pub(super) nonce: u64,
    /// The gas for blobs, if it has any.
    pub(super) blob_gas: Option<u64>,
    /// Whether the chain ID, the parity of the signature and the signers of authorizations are the
    /// ones in the content. Some answers contain them in addition.
    pub(super) is_signature_consistent: bool,
    price: Price,
    signature: Signature,
    signing_hash: B256,
    pub(super) fields: Fields<'a>,
}

/// Nobody can sign with a number this small, so it stands for a missing signature.
const MAX_PLACEHOLDER_BITS: usize = 128;

fn is_known(name: &str) -> bool {
    matches!(
        name,
        "accessList" |
            "authorizationList" |
            "blobVersionedHashes" |
            "blockHash" |
            "blockNumber" |
            "blockTimestamp" |
            "chainId" |
            "from" |
            "gas" |
            "gasPrice" |
            "hash" |
            "input" |
            "maxFeePerBlobGas" |
            "maxFeePerGas" |
            "maxPriorityFeePerGas" |
            "nonce" |
            "r" |
            "s" |
            "to" |
            "transactionIndex" |
            "type" |
            "v" |
            "value" |
            "yParity"
    )
}

/// Returns `true` for fields that a transaction of this type does not have. Its hash says nothing
/// about them.
fn is_of_other_type(name: &str, number: u8) -> bool {
    match name {
        "accessList" => number < 1,
        "maxFeePerGas" | "maxPriorityFeePerGas" => number < 2,
        "maxFeePerBlobGas" | "blobVersionedHashes" => number != 3,
        "authorizationList" => number != 4,
        _ => false,
    }
}

impl<'a> ParsedTransaction<'a> {
    pub(super) fn read(transaction: &'a Value) -> Result<Self, Reason> {
        // Before the fields, because other types also have other fields
        let number = type_number(transaction)?;
        let fields = Fields::new(transaction, is_known)?;
        if fields.names().any(|name| is_of_other_type(name, number)) {
            return Err(Reason::UnknownField);
        }
        let (r, s): (U256, U256) = (fields.required("r")?, fields.required("s")?);
        if r.bit_len().min(s.bit_len()) <= MAX_PLACEHOLDER_BITS {
            // Created by the chain itself, for example by Polygon. They have their own rules
            return Err(Reason::UnknownType);
        }

        let to: Option<Address> = fields.optional("to")?;
        let recipient = to.ok_or(Reason::Unreadable);
        let to = to.map_or(TxKind::Create, TxKind::Call);
        let nonce = fields.required("nonce")?;
        let gas_limit = fields.required("gas")?;
        let value = fields.required("value")?;
        let input = fields.required("input")?;

        if number == 0 {
            let v = fields.required("v")?;
            let (parity, chain_id) = from_eip155_value(v).ok_or(Reason::Unreadable)?;
            let stated: Option<u64> = fields.optional("chainId")?;
            let is_consistent = chain_id.is_none() || stated.is_none() || stated == chain_id;
            let kind = Kind { number, has_chain_id: chain_id.is_some() };
            let gas_price = fields.required("gasPrice")?;
            let transaction = TxLegacy { chain_id, nonce, gas_price, gas_limit, to, value, input };
            let signature = (Signature::new(r, s, parity), is_consistent);
            return Self::new(fields, kind, signature, Price::Fixed(gas_price), &transaction);
        }

        let chain_id = fields.required("chainId")?;
        let access_list = read_access_list(fields)?;
        let v: Option<u64> = fields.optional("v")?;
        let parity = fields.optional("yParity")?.or(v).ok_or(Reason::Unreadable)?;
        if parity > 1 {
            return Err(Reason::Unreadable);
        }
        let signature = (Signature::new(r, s, parity == 1), v.is_none_or(|v| v == parity));
        let kind = Kind { number, has_chain_id: true };
        if number == 1 {
            let gas_price = fields.required("gasPrice")?;
            let price = Price::Fixed(gas_price);
            let transaction =
                TxEip2930 { chain_id, nonce, gas_price, gas_limit, to, value, access_list, input };
            return Self::new(fields, kind, signature, price, &transaction);
        }

        let max_fee_per_gas = fields.required("maxFeePerGas")?;
        let max_priority_fee_per_gas = fields.required("maxPriorityFeePerGas")?;
        let price = Price::Dynamic { max: max_fee_per_gas, priority: max_priority_fee_per_gas };
        match number {
            2 => {
                let transaction = TxEip1559 {
                    chain_id,
                    nonce,
                    gas_limit,
                    max_fee_per_gas,
                    max_priority_fee_per_gas,
                    to,
                    value,
                    access_list,
                    input,
                };
                Self::new(fields, kind, signature, price, &transaction)
            }
            3 => {
                let transaction = TxEip4844 {
                    chain_id,
                    nonce,
                    gas_limit,
                    max_fee_per_gas,
                    max_priority_fee_per_gas,
                    to: recipient?,
                    value,
                    access_list,
                    blob_versioned_hashes: fields.values("blobVersionedHashes")?,
                    max_fee_per_blob_gas: fields.required("maxFeePerBlobGas")?,
                    input,
                };
                let blob_gas = transaction.blob_gas_used();
                let parsed = Self::new(fields, kind, signature, price, &transaction)?;
                Ok(Self { blob_gas, ..parsed })
            }
            4 => {
                let authorization_list = read_authorizations(fields)?;
                let is_consistent = signature.1 && has_authorities(fields, &authorization_list)?;
                let transaction = TxEip7702 {
                    chain_id,
                    nonce,
                    gas_limit,
                    max_fee_per_gas,
                    max_priority_fee_per_gas,
                    to: recipient?,
                    value,
                    access_list,
                    authorization_list,
                    input,
                };
                Self::new(fields, kind, (signature.0, is_consistent), price, &transaction)
            }
            _ => Err(Reason::UnknownType),
        }
    }

    fn new<T: RlpEcdsaEncodableTx + SignableTransaction<Signature>>(
        fields: Fields<'a>,
        kind: Kind,
        (signature, is_signature_consistent): (Signature, bool),
        price: Price,
        transaction: &T,
    ) -> Result<Self, Reason> {
        let mut encoded = Vec::with_capacity(transaction.eip2718_encoded_length(&signature));
        transaction.eip2718_encode(&signature, &mut encoded);
        Ok(Self {
            kind,
            calculated_hash: keccak256(&encoded),
            encoded,
            hash: fields.required("hash")?,
            from: fields.required("from")?,
            to: fields.optional("to")?,
            nonce: fields.required("nonce")?,
            blob_gas: None,
            is_signature_consistent,
            price,
            signature,
            signing_hash: transaction.signature_hash(),
            fields,
        })
    }

    /// Returns the address that signed the transaction, or `None` if the signature is not valid.
    pub(super) fn recover_sender(&self) -> Option<Address> {
        self.signature.recover_address_from_prehash(&self.signing_hash).ok()
    }

    /// Returns what the transaction pays in a block with this base fee.
    pub(super) fn price_in_block(&self, base_fee: Option<u64>) -> u128 {
        match self.price {
            Price::Fixed(price) => price,
            Price::Dynamic { max, priority } => {
                u128::from(base_fee.unwrap_or(0)).saturating_add(priority).min(max)
            }
        }
    }
}

/// Returns the type of a transaction or a receipt. The first ones had none.
pub(super) fn type_number(value: &Value) -> Result<u8, Reason> {
    let number = match value.get("type") {
        None | Some(Value::Null) => 0,
        Some(number) => fields::read::<u64>(number)?,
    };
    match u8::try_from(number) {
        Ok(number @ 0..=4) => Ok(number),
        _ => Err(Reason::UnknownType),
    }
}

fn read_access_list(fields: Fields<'_>) -> Result<AccessList, Reason> {
    let is_known = |name: &str| matches!(name, "address" | "storageKeys");
    let read = |item| {
        let item = Fields::new(item, is_known)?;
        Ok(AccessListItem {
            address: item.required("address")?,
            storage_keys: item.values("storageKeys")?,
        })
    };
    Ok(AccessList(fields.list("accessList")?.iter().map(read).collect::<Result<_, _>>()?))
}

fn read_authorizations(fields: Fields<'_>) -> Result<Vec<SignedAuthorization>, Reason> {
    // Some providers add the address that signed it
    let is_known = |name: &str| {
        matches!(name, "chainId" | "address" | "authority" | "nonce" | "yParity" | "r" | "s")
    };
    let read = |item| {
        let item = Fields::new(item, is_known)?;
        let inner = Authorization {
            chain_id: item.required("chainId")?,
            address: item.required("address")?,
            nonce: item.required("nonce")?,
        };
        let parity = u8::try_from(item.required::<u64>("yParity")?);
        let (r, s) = (item.required("r")?, item.required("s")?);
        Ok(SignedAuthorization::new_unchecked(inner, parity.map_err(|_| Reason::Unreadable)?, r, s))
    };
    fields.list("authorizationList")?.iter().map(read).collect()
}

/// Returns whether the addresses that the provider adds are the ones that signed the
/// authorizations.
fn has_authorities(
    fields: Fields<'_>,
    authorizations: &[SignedAuthorization],
) -> Result<bool, Reason> {
    for (item, authorization) in fields.list("authorizationList")?.iter().zip(authorizations) {
        let Some(authority) = item.get("authority").filter(|address| !address.is_null()) else {
            continue;
        };
        let signature =
            Signature::new(authorization.r(), authorization.s(), authorization.y_parity() == 1);
        let signer = signature.recover_address_from_prehash(&authorization.signature_hash()).ok();
        if signer != Some(fields::read(authority)?) {
            return Ok(false);
        }
    }
    Ok(true)
}
