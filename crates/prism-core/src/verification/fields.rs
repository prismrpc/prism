//! Reads the fields of blocks, transactions and receipts.
//!
//! This is stricter than the conversion for the cache: a field that Prism does not know can be part
//! of what is hashed, so nothing can be said about an object that has one.

use super::Reason;
use alloy_primitives::{Address, Bloom, Bytes, FixedBytes, U256};
use serde_json::{Map, Value};

/// A value that is written as a hex string with `0x`.
pub(super) trait FromHex: Sized {
    fn from_hex(digits: &str) -> Option<Self>;
}

impl FromHex for u64 {
    fn from_hex(digits: &str) -> Option<Self> {
        Self::from_str_radix(digits, 16).ok()
    }
}

impl FromHex for u128 {
    fn from_hex(digits: &str) -> Option<Self> {
        Self::from_str_radix(digits, 16).ok()
    }
}

impl FromHex for U256 {
    fn from_hex(digits: &str) -> Option<Self> {
        (!digits.is_empty()).then(|| Self::from_str_radix(digits, 16).ok())?
    }
}

impl<const N: usize> FromHex for FixedBytes<N> {
    fn from_hex(digits: &str) -> Option<Self> {
        let mut bytes = [0; N];
        hex::decode_to_slice(digits, &mut bytes).ok()?;
        Some(Self(bytes))
    }
}

impl FromHex for Address {
    fn from_hex(digits: &str) -> Option<Self> {
        FixedBytes::from_hex(digits).map(Self)
    }
}

impl FromHex for Bloom {
    fn from_hex(digits: &str) -> Option<Self> {
        FixedBytes::from_hex(digits).map(Self)
    }
}

impl FromHex for Bytes {
    fn from_hex(digits: &str) -> Option<Self> {
        hex::decode(digits).ok().map(Into::into)
    }
}

/// Reads a hex string. Signs and separators, which Rust accepts in numbers, are not allowed.
pub(super) fn read<T: FromHex>(value: &Value) -> Result<T, Reason> {
    let digits = value.as_str().and_then(|text| text.strip_prefix("0x"));
    let digits = digits.filter(|digits| digits.bytes().all(|digit| digit.is_ascii_hexdigit()));
    digits.and_then(T::from_hex).ok_or(Reason::Unreadable)
}

/// The fields of an object. A field that is `null` counts as missing.
#[derive(Clone, Copy)]
pub(super) struct Fields<'a>(&'a Map<String, Value>);

impl<'a> Fields<'a> {
    /// Returns an error if there is a field that is not known.
    pub(super) fn new(value: &'a Value, is_known: fn(&str) -> bool) -> Result<Self, Reason> {
        let fields = value.as_object().ok_or(Reason::Unreadable)?;
        if fields.iter().any(|(name, value)| !value.is_null() && !is_known(name)) {
            return Err(Reason::UnknownField);
        }
        Ok(Self(fields))
    }

    pub(super) fn get(self, name: &str) -> Option<&'a Value> {
        self.0.get(name).filter(|value| !value.is_null())
    }

    /// Returns the names of the fields that are not `null`.
    pub(super) fn names(self) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(name, _)| name.as_str())
    }

    pub(super) fn optional<T: FromHex>(self, name: &str) -> Result<Option<T>, Reason> {
        self.get(name).map(read).transpose()
    }

    pub(super) fn required<T: FromHex>(self, name: &str) -> Result<T, Reason> {
        read(self.get(name).ok_or(Reason::Unreadable)?)
    }

    pub(super) fn list(self, name: &str) -> Result<&'a [Value], Reason> {
        let list = self.get(name).and_then(Value::as_array);
        list.map(Vec::as_slice).ok_or(Reason::Unreadable)
    }

    /// Reads a list of hex strings.
    pub(super) fn values<T: FromHex>(self, name: &str) -> Result<Vec<T>, Reason> {
        self.list(name)?.iter().map(read).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_only_hex_strings_are_read() {
        assert_eq!(read::<u64>(&json!("0x1f")), Ok(31));
        assert_eq!(read::<U256>(&json!("0x0")), Ok(U256::ZERO));
        assert_eq!(read::<Bytes>(&json!("0x")), Ok(Bytes::new()));
        let numbers = ["31", "0x", "0xzz", "0x+5", "0x-5", "0x1_0", "0x 1"].map(|text| json!(text));
        for value in numbers.into_iter().chain([json!(31), json!(null)]) {
            assert_eq!(read::<u64>(&value), Err(Reason::Unreadable), "{value}");
            assert_eq!(read::<U256>(&value), Err(Reason::Unreadable), "{value}");
        }
        assert_eq!(read::<FixedBytes<2>>(&json!("0x01")), Err(Reason::Unreadable));
    }

    #[test]
    fn test_unknown_fields_are_an_error_unless_they_are_null() {
        let is_known = |name: &str| name == "known";
        let value = json!({"known": "0x1", "other": null});
        let fields = Fields::new(&value, is_known).unwrap();
        assert_eq!(fields.required::<u64>("known"), Ok(1));
        assert_eq!(fields.optional::<u64>("other"), Ok(None));
        let value = json!({"known": "0x1", "other": false});
        assert_eq!(Fields::new(&value, is_known).err(), Some(Reason::UnknownField));
    }
}
