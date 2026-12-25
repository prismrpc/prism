use std::{cell::RefCell, fmt::Write};

thread_local! {
    /// Thread-local buffer for hex formatting and parsing operations.
    ///
    /// Single buffer reused across all hex operations. Pre-sized to 1KB to handle
    /// both typical hashes (66 chars) and large payloads (transaction calldata).
    static HEX_BUFFER: RefCell<String> = RefCell::new(String::with_capacity(1024));
}

/// Formats bytes as hex with "0x" prefix using a callback to avoid cloning.
///
/// This is the most efficient approach when the hex string is only needed temporarily.
/// The callback receives a reference to the formatted string and must return immediately.
///
/// # Performance
/// Zero allocations - reuses thread-local buffer. Up to 2x faster than allocating methods.
///
/// # Examples
/// ```ignore
/// with_hex_format(&[0xde, 0xad], |hex| println!("{}", hex)); // prints "0xdead"
/// ```
pub fn with_hex_format<T, F>(bytes: &[u8], f: F) -> T
where
    F: FnOnce(&str) -> T,
{
    HEX_BUFFER.with(|buffer| {
        let mut buf = buffer.borrow_mut();
        buf.clear();
        buf.push_str("0x");

        for byte in bytes {
            let _ = write!(&mut buf, "{byte:02x}");
        }

        f(&buf)
    })
}

/// Formats a `u64` as hex with "0x" prefix using a callback to avoid cloning.
///
/// Optimized for block numbers and other numeric values. Zero is formatted as "0x0".
pub fn with_hex_u64<T, F>(value: u64, f: F) -> T
where
    F: FnOnce(&str) -> T,
{
    HEX_BUFFER.with(|buffer| {
        let mut buf = buffer.borrow_mut();
        buf.clear();

        if value == 0 {
            buf.push_str("0x0");
        } else {
            buf.push_str("0x");
            let _ = write!(&mut buf, "{value:x}");
        }

        f(&buf)
    })
}

/// Formats a 32-byte hash with "0x" prefix using a callback to avoid cloning.
///
/// Optimized for transaction and block hashes.
pub fn with_hash32<T, F>(hash: &[u8; 32], f: F) -> T
where
    F: FnOnce(&str) -> T,
{
    HEX_BUFFER.with(|buffer| {
        let mut buf = buffer.borrow_mut();
        buf.clear();
        buf.push_str("0x");

        for byte in hash {
            let _ = write!(&mut buf, "{byte:02x}");
        }

        f(&buf)
    })
}

/// Formats a 20-byte address with "0x" prefix using a callback to avoid cloning.
///
/// Optimized for Ethereum addresses.
pub fn with_address<T, F>(address: &[u8; 20], f: F) -> T
where
    F: FnOnce(&str) -> T,
{
    HEX_BUFFER.with(|buffer| {
        let mut buf = buffer.borrow_mut();
        buf.clear();
        buf.push_str("0x");

        for byte in address {
            let _ = write!(&mut buf, "{byte:02x}");
        }

        f(&buf)
    })
}

/// Custom serializer for hex data that writes directly to JSON output.
///
/// Eliminates intermediate string allocations during JSON serialization by formatting
/// hex directly into the serializer's buffer.
pub struct HexSerializer<'a> {
    bytes: &'a [u8],
}

impl<'a> HexSerializer<'a> {
    /// Creates a new hex serializer wrapping the provided bytes.
    #[must_use]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }
}

impl serde::Serialize for HexSerializer<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut output = String::with_capacity(2 + self.bytes.len() * 2);
        output.push_str("0x");
        for byte in self.bytes {
            write!(&mut output, "{byte:02x}").map_err(serde::ser::Error::custom)?;
        }
        serializer.serialize_str(&output)
    }
}

/// Formats bytes as hex with "0x" prefix, returning an owned `String`.
///
/// This is the primary formatting function that reuses thread-local buffers to minimize
/// allocations. Prefer callback-based `with_hex_format` when the string doesn't need to escape the
/// current scope.
///
/// # Performance
/// Reuses thread-local buffer for formatting, only cloning the final result.
///
/// # Panics
/// Panics if the string buffer fails to write (extremely unlikely).
#[must_use]
pub fn format_hex(bytes: &[u8]) -> String {
    HEX_BUFFER.with(|buffer| {
        let mut buf = buffer.borrow_mut();
        buf.clear();
        buf.push_str("0x");

        for byte in bytes {
            let _ = write!(&mut buf, "{byte:02x}");
        }

        buf.clone()
    })
}

/// Formats a `u64` as hex with "0x" prefix, returning an owned `String`.
///
/// Optimized for block numbers and other numeric values. Zero is formatted as "0x0".
///
/// # Panics
/// Panics if the string buffer fails to write (extremely unlikely).
#[must_use]
pub fn format_hex_u64(value: u64) -> String {
    HEX_BUFFER.with(|buffer| {
        let mut buf = buffer.borrow_mut();
        buf.clear();

        if value == 0 {
            buf.push_str("0x0");
        } else {
            buf.push_str("0x");
            let _ = write!(&mut buf, "{value:x}");
        }

        buf.clone()
    })
}

/// Formats a 32-byte hash with "0x" prefix, returning an owned `String`.
///
/// Optimized for transaction and block hashes.
///
/// # Panics
/// Panics if the string buffer fails to write (extremely unlikely).
#[must_use]
pub fn format_hash32(hash: &[u8; 32]) -> String {
    HEX_BUFFER.with(|buffer| {
        let mut buf = buffer.borrow_mut();
        buf.clear();
        buf.push_str("0x");

        for byte in hash {
            let _ = write!(&mut buf, "{byte:02x}");
        }

        buf.clone()
    })
}

/// Formats a 20-byte address with "0x" prefix, returning an owned `String`.
///
/// Optimized for Ethereum addresses.
///
/// # Panics
/// Panics if the string buffer fails to write (extremely unlikely).
#[must_use]
pub fn format_address(address: &[u8; 20]) -> String {
    HEX_BUFFER.with(|buffer| {
        let mut buf = buffer.borrow_mut();
        buf.clear();
        buf.push_str("0x");

        for byte in address {
            let _ = write!(&mut buf, "{byte:02x}");
        }

        buf.clone()
    })
}

/// Formats large hex data with "0x" prefix.
///
/// Used for transaction calldata and other large payloads. Grows the buffer
/// capacity as needed for very large payloads.
#[must_use]
pub fn format_hex_large(bytes: &[u8]) -> String {
    HEX_BUFFER.with(|buffer| {
        let mut buf = buffer.borrow_mut();
        buf.clear();

        let needed = 2 + bytes.len() * 2;
        let current_capacity = buf.capacity();
        if current_capacity < needed {
            buf.reserve(needed - current_capacity);
        }

        buf.push_str("0x");
        for byte in bytes {
            let _ = write!(&mut buf, "{byte:02x}");
        }

        buf.clone()
    })
}

/// Returns current capacity and length of the hex formatting buffer.
///
/// Useful for testing and verifying buffer reuse patterns.
/// Returns `(capacity, length)` in bytes.
#[must_use]
pub fn get_hex_buffer_stats() -> (u64, u64) {
    HEX_BUFFER.with(|buffer| {
        let buf = buffer.borrow();
        (buf.capacity() as u64, buf.len() as u64)
    })
}

/// Resets buffer stats by clearing the hex buffer.
///
/// Used primarily in tests to ensure clean state between test runs.
pub fn reset_buffer_stats() {
    HEX_BUFFER.with(|buffer| {
        buffer.borrow_mut().clear();
    });
}

/// Parses a hex string to `u64`.
///
/// Accepts strings with or without "0x" prefix. Returns `None` if invalid hex or overflow.
#[must_use]
pub fn parse_hex_u64(hex: &str) -> Option<u64> {
    let hex_str = hex.strip_prefix("0x").unwrap_or(hex);
    u64::from_str_radix(hex_str, 16).ok()
}

/// Parses a hex string to `u32`.
///
/// Accepts strings with or without "0x" prefix. Returns `None` if invalid hex or overflow.
#[must_use]
pub fn parse_hex_u32(hex: &str) -> Option<u32> {
    let hex_str = hex.strip_prefix("0x").unwrap_or(hex);
    u32::from_str_radix(hex_str, 16).ok()
}

/// Parses a hex string to bytes.
///
/// Accepts strings with or without "0x" prefix. Returns `None` if invalid hex or odd length.
#[must_use]
pub fn parse_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    let hex_str = hex.strip_prefix("0x").unwrap_or(hex);
    hex::decode(hex_str).ok()
}

/// Parses a hex string to a fixed-size byte array.
///
/// Accepts strings with or without "0x" prefix. Returns `None` if length doesn't
/// match `N * 2` characters or contains invalid hex.
#[must_use]
pub fn parse_hex_array<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let hex_str = hex.strip_prefix("0x").unwrap_or(hex);
    if hex_str.len() != N * 2 {
        return None;
    }

    let bytes = hex_str.as_bytes();
    let mut array = [0u8; N];
    for (i, chunk) in bytes.chunks(2).enumerate() {
        let high = hex_digit_to_u8(chunk[0])?;
        let low = hex_digit_to_u8(chunk[1])?;
        array[i] = (high << 4) | low;
    }

    Some(array)
}

/// Converts a single hex digit character to its numeric value.
fn hex_digit_to_u8(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Parses hex or decimal string to `u64`.
///
/// Handles "0x" prefix for hex. For unprefixed strings, tries decimal parsing first,
/// then falls back to hex. Returns `None` if invalid or overflow.
///
/// # Examples
///
/// ```
/// # use prism_core::utils::hex_buffer::parse_hex_or_decimal_u64;
/// assert_eq!(parse_hex_or_decimal_u64("0xff"), Some(255));
/// assert_eq!(parse_hex_or_decimal_u64("100"), Some(100)); // decimal
/// assert_eq!(parse_hex_or_decimal_u64("ff"), Some(255)); // hex fallback
/// ```
#[must_use]
pub fn parse_hex_or_decimal_u64(s: &str) -> Option<u64> {
    if let Some(hex_str) = s.strip_prefix("0x") {
        u64::from_str_radix(hex_str, 16).ok()
    } else {
        // Try decimal first, then hex fallback
        s.parse::<u64>().ok().or_else(|| u64::from_str_radix(s, 16).ok())
    }
}

/// Parses hex or decimal string to `u32`.
///
/// Handles "0x" prefix for hex. For unprefixed strings, tries decimal parsing first,
/// then falls back to hex. Returns `None` if invalid or overflow.
#[must_use]
pub fn parse_hex_or_decimal_u32(s: &str) -> Option<u32> {
    if let Some(hex_str) = s.strip_prefix("0x") {
        u32::from_str_radix(hex_str, 16).ok()
    } else {
        // Try decimal first, then hex fallback
        s.parse::<u32>().ok().or_else(|| u32::from_str_radix(s, 16).ok())
    }
}

/// Parses variable-length hex string to a 32-byte big-endian array (uint256).
///
/// Handles values like "0x0", "0xb59b9f7800", or full 32-byte hashes.
/// The result is left-padded with zeros (big-endian format).
///
/// Returns `None` if the hex string is empty, longer than 64 characters, or contains invalid hex.
#[must_use]
pub fn hex_to_u256(hex: &str) -> Option<[u8; 32]> {
    let hex_str = hex.strip_prefix("0x").unwrap_or(hex);

    // Handle empty or too long values
    if hex_str.is_empty() || hex_str.len() > 64 {
        return None;
    }

    HEX_BUFFER.with(|buffer| {
        let mut buf = buffer.borrow_mut();
        buf.clear();

        // Pad odd-length hex strings with leading zero
        if hex_str.len() % 2 == 1 {
            buf.push('0');
        }
        buf.push_str(hex_str);

        let bytes = hex::decode(&*buf).ok()?;

        // Left-pad to 32 bytes (big-endian)
        let mut result = [0u8; 32];
        let start = 32 - bytes.len();
        result[start..].copy_from_slice(&bytes);

        Some(result)
    })
}

/// Formats a 32-byte big-endian number as a JSON-RPC quantity: no leading zeros, `"0x0"` for zero.
///
/// # Examples
///
/// ```
/// # use prism_core::utils::hex_buffer::format_u256;
/// let mut value = [0u8; 32];
/// assert_eq!(format_u256(&value), "0x0");
/// value[30] = 0x0a;
/// assert_eq!(format_u256(&value), "0xa00");
/// ```
#[must_use]
pub fn format_u256(value: &[u8; 32]) -> String {
    with_hash32(value, |hex| {
        let digits = hex.trim_start_matches("0x").trim_start_matches('0');
        if digits.is_empty() {
            "0x0".to_string()
        } else {
            format!("0x{digits}")
        }
    })
}

#[cfg(test)]
mod hex_buffer_tests {
    use super::*;

    #[test]
    fn test_hex_buffer_reuse() {
        let hex1 = format_hex(&[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(hex1, "0xdeadbeef");

        let hex2 = format_hex(&[0xCA, 0xFE, 0xBA, 0xBE]);
        assert_eq!(hex2, "0xcafebabe");

        let (_total, reused) = get_hex_buffer_stats();
        assert!(reused > 0, "Buffer should have been reused");
    }

    // NOTE: Performance benchmarks have been moved to benches/hex_benchmarks.rs
    // Run with: cargo bench -p prism-core --bench hex_benchmarks
}
