//! Pure Rust binary serialization compatible with bincode format
//!
//! This module provides binary serialization that replaces the external
//! bincode dependency, following the YAGNI principle by implementing
//! only what we need for WAL log records.

use crate::core::common::{
    io_utils::{ReadExt, WriteExt},
    OxidbError,
};
use std::io::{Read, Write};

/// Error message constants
const VECTOR_SIZE_EXCEEDED_MSG: &str = "Vector length exceeds maximum size";
/// Existing upper bound on deserialized `Vec<f32>` elements (256M elements = 1 GiB).
const MAX_F32_ELEMENTS: u64 = 256 * 1024 * 1024;
/// Stack chunk buffer size for small `Vec<u8>` reads (avoids zeroing 8 KiB on small keys/strings).
const SMALL_BYTE_READ_CHUNK_SIZE: usize = 128;
/// Stack chunk buffer size for large incremental `Vec<u8>` reads without speculative allocation.
const BYTE_READ_CHUNK_SIZE: usize = 8192;

#[inline]
fn checked_len(len: u64) -> Result<usize, OxidbError> {
    usize::try_from(len)
        .map_err(|_| OxidbError::Deserialization(VECTOR_SIZE_EXCEEDED_MSG.to_string()))
}

#[inline]
fn try_push_bounded<T>(
    vec: &mut Vec<T>,
    item: T,
    remaining_after: usize,
) -> Result<(), OxidbError> {
    if vec.len() == vec.capacity() {
        let remaining_total = remaining_after.saturating_add(1);
        let extra = vec.len().max(1).min(remaining_total);
        if extra == remaining_total {
            vec.try_reserve_exact(extra).map_err(|e| {
                OxidbError::Deserialization(format!("Failed to grow deserialized vector: {e}"))
            })?;
        } else {
            vec.try_reserve(extra).map_err(|e| {
                OxidbError::Deserialization(format!("Failed to grow deserialized vector: {e}"))
            })?;
        }
    }
    vec.push(item);
    Ok(())
}

/// Serialize a value to a writer in bincode-compatible format
///
/// # Errors
///
/// Returns an error if the serialization fails or if writing to the writer fails
pub fn serialize<W: Write, T: Serialize>(value: &T, writer: &mut W) -> Result<(), OxidbError> {
    value.serialize(writer)
}

/// Deserialize a value from a reader in bincode-compatible format
///
/// # Errors
///
/// Returns an error if the deserialization fails or if reading from the reader fails
pub fn deserialize<R: Read, T: Deserialize>(reader: &mut R) -> Result<T, OxidbError> {
    T::deserialize(reader)
}

/// Serialize a value to a byte vector
///
/// # Errors
///
/// Returns an error if the serialization fails
pub fn serialize_to_vec<T: Serialize>(value: &T) -> Result<Vec<u8>, OxidbError> {
    let mut buffer = Vec::new();
    serialize(value, &mut buffer)?;
    Ok(buffer)
}

/// Trait for types that can be serialized
pub trait Serialize {
    /// Serialize self to a writer
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails or if writing to the writer fails
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError>;
}

/// Trait for types that can be deserialized
pub trait Deserialize: Sized {
    /// Deserialize from a reader
    ///
    /// # Errors
    ///
    /// Returns an error if deserialization fails or if reading from the reader fails
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError>;
}

// Implement for primitive types
impl Serialize for u8 {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        writer.write_all_oxidb(&[*self])
    }
}

impl Deserialize for u8 {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let mut buf = [0u8; 1];
        reader.read_exact_oxidb(&mut buf)?;
        Ok(buf[0])
    }
}

impl Serialize for u64 {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        writer.write_all_oxidb(&self.to_le_bytes())
    }
}

impl Deserialize for u64 {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let mut buf = [0u8; 8];
        reader.read_exact_oxidb(&mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }
}

impl Serialize for u32 {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        writer.write_all_oxidb(&self.to_le_bytes())
    }
}

impl Deserialize for u32 {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let mut buf = [0u8; 4];
        reader.read_exact_oxidb(&mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }
}

impl Serialize for i32 {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        writer.write_all_oxidb(&self.to_le_bytes())
    }
}

impl Deserialize for i32 {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let mut buf = [0u8; 4];
        reader.read_exact_oxidb(&mut buf)?;
        Ok(i32::from_le_bytes(buf))
    }
}

impl Serialize for Vec<u8> {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        // Write length as u64 (bincode default)
        (self.len() as u64).serialize(writer)?;
        // Write data
        writer.write_all_oxidb(self)
    }
}

fn read_bytes_chunked<const CHUNK: usize, R: Read>(
    reader: &mut R,
    expected_len: usize,
) -> Result<Vec<u8>, OxidbError> {
    let mut data = Vec::new();
    let mut remaining = expected_len;
    let mut chunk = [0u8; CHUNK];
    while remaining > 0 {
        let to_read = remaining.min(CHUNK);
        match reader.read(&mut chunk[..to_read]) {
            Ok(0) => {
                return Err(OxidbError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "Unexpected EOF while deserializing byte vector",
                )));
            }
            Ok(n) => {
                if data.capacity() - data.len() < n {
                    if n == remaining {
                        data.try_reserve_exact(n).map_err(|e| {
                            OxidbError::Deserialization(format!(
                                "Failed to allocate {n} bytes for byte vector: {e}"
                            ))
                        })?;
                    } else {
                        let grow = n.max(data.len()).min(remaining);
                        data.try_reserve(grow).map_err(|e| {
                            OxidbError::Deserialization(format!(
                                "Failed to allocate buffer for byte vector: {e}"
                            ))
                        })?;
                    }
                }
                data.extend_from_slice(&chunk[..n]);
                remaining -= n;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(OxidbError::Io(e)),
        }
    }
    Ok(data)
}

#[inline(never)]
fn read_bytes_large<R: Read>(reader: &mut R, expected_len: usize) -> Result<Vec<u8>, OxidbError> {
    read_bytes_chunked::<BYTE_READ_CHUNK_SIZE, R>(reader, expected_len)
}

impl Deserialize for Vec<u8> {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let expected_len = checked_len(u64::deserialize(reader)?)?;
        if expected_len == 0 {
            return Ok(Vec::new());
        }
        if expected_len <= SMALL_BYTE_READ_CHUNK_SIZE {
            read_bytes_chunked::<SMALL_BYTE_READ_CHUNK_SIZE, R>(reader, expected_len)
        } else {
            read_bytes_large(reader, expected_len)
        }
    }
}

impl Serialize for String {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        // Serialize length first
        (self.len() as u64).serialize(writer)?;
        // Then write bytes directly
        writer.write_all(self.as_bytes()).map_err(OxidbError::Io)
    }
}

impl Deserialize for String {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let bytes = Vec::<u8>::deserialize(reader)?;
        String::from_utf8(bytes)
            .map_err(|e| OxidbError::Deserialization(format!("Invalid UTF-8: {e}")))
    }
}

// Implement for Option<T>
impl<T: Serialize> Serialize for Option<T> {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        match self {
            None => 0u8.serialize(writer),
            Some(value) => {
                1u8.serialize(writer)?;
                value.serialize(writer)
            }
        }
    }
}

impl<T: Deserialize> Deserialize for Option<T> {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let tag = u8::deserialize(reader)?;
        match tag {
            0 => Ok(None),
            1 => Ok(Some(T::deserialize(reader)?)),
            _ => Err(OxidbError::Deserialization(format!("Invalid Option tag: {tag}"))),
        }
    }
}

// Generic Vec implementation (excluding Vec<u8> which has its own implementation)
// Note: This would require negative trait bounds which Rust doesn't support well
// So we'll implement for specific types as needed

// Vec<ActiveTransactionInfo> implementation
use crate::core::wal::log_record::{ActiveTransactionInfo, DirtyPageInfo};

impl Serialize for Vec<ActiveTransactionInfo> {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        (self.len() as u64).serialize(writer)?;
        for item in self {
            item.serialize(writer)?;
        }
        Ok(())
    }
}

impl Deserialize for Vec<ActiveTransactionInfo> {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let len = checked_len(u64::deserialize(reader)?)?;
        let mut vec = Vec::new();
        for idx in 0..len {
            let item = ActiveTransactionInfo::deserialize(reader)?;
            try_push_bounded(&mut vec, item, len - idx - 1)?;
        }
        Ok(vec)
    }
}

// Vec<DirtyPageInfo> implementation
impl Serialize for Vec<DirtyPageInfo> {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        (self.len() as u64).serialize(writer)?;
        for item in self {
            item.serialize(writer)?;
        }
        Ok(())
    }
}

impl Deserialize for Vec<DirtyPageInfo> {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let len = checked_len(u64::deserialize(reader)?)?;
        let mut vec = Vec::new();
        for idx in 0..len {
            let item = DirtyPageInfo::deserialize(reader)?;
            try_push_bounded(&mut vec, item, len - idx - 1)?;
        }
        Ok(vec)
    }
}

// Vec<f32> implementation for Vector values
impl Serialize for Vec<f32> {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        (self.len() as u64).serialize(writer)?;
        for item in self {
            item.serialize(writer)?;
        }
        Ok(())
    }
}

impl Deserialize for Vec<f32> {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let len_u64 = u64::deserialize(reader)?;
        if len_u64 > MAX_F32_ELEMENTS {
            return Err(OxidbError::Deserialization(format!(
                "Vector length {len_u64} exceeds maximum allowed elements {MAX_F32_ELEMENTS}"
            )));
        }
        let len = checked_len(len_u64)?;
        let mut vec = Vec::new();
        for idx in 0..len {
            let item = f32::deserialize(reader)?;
            try_push_bounded(&mut vec, item, len - idx - 1)?;
        }
        Ok(vec)
    }
}

// Implementations for ID types
use crate::core::common::types::ids::{PageId, SlotId, TransactionId};

// Implementations for Row and Value types
use crate::core::common::types::row::Row;
use crate::core::common::types::value::Value;

impl Serialize for Row {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        self.values.serialize(writer)
    }
}

impl Deserialize for Row {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        Ok(Row { values: Vec::<Value>::deserialize(reader)? })
    }
}

// Vec<Value> implementation
impl Serialize for Vec<Value> {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        (self.len() as u64).serialize(writer)?;
        for item in self {
            item.serialize(writer)?;
        }
        Ok(())
    }
}

impl Deserialize for Vec<Value> {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let len = checked_len(u64::deserialize(reader)?)?;
        let mut vec = Vec::new();
        for idx in 0..len {
            let item = Value::deserialize(reader)?;
            try_push_bounded(&mut vec, item, len - idx - 1)?;
        }
        Ok(vec)
    }
}

impl Serialize for Value {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        match self {
            Value::Integer(i) => {
                0u8.serialize(writer)?;
                i.serialize(writer)?;
            }
            Value::Float(f) => {
                1u8.serialize(writer)?;
                f.serialize(writer)?;
            }
            Value::Text(s) => {
                2u8.serialize(writer)?;
                s.serialize(writer)?;
            }
            Value::Boolean(b) => {
                3u8.serialize(writer)?;
                b.serialize(writer)?;
            }
            Value::Blob(data) => {
                4u8.serialize(writer)?;
                data.serialize(writer)?;
            }
            Value::Vector(vec) => {
                5u8.serialize(writer)?;
                vec.serialize(writer)?;
            }
            Value::Decimal(value) => {
                7u8.serialize(writer)?;
                writer.write_all_oxidb(&value.coefficient().to_le_bytes())?;
                value.scale().serialize(writer)?;
            }
            Value::Null => {
                6u8.serialize(writer)?;
            }
            Value::Date(d) => {
                8u8.serialize(writer)?;
                d.days_since_epoch().serialize(writer)?;
            }
            Value::Time(t) => {
                9u8.serialize(writer)?;
                t.micros_since_midnight().serialize(writer)?;
            }
            Value::Timestamp(ts) => {
                10u8.serialize(writer)?;
                ts.micros_since_epoch().serialize(writer)?;
            }
            Value::TimestampTz(ts) => {
                11u8.serialize(writer)?;
                ts.utc_micros().serialize(writer)?;
            }
            Value::Interval(iv) => {
                12u8.serialize(writer)?;
                iv.months.serialize(writer)?;
                iv.days.serialize(writer)?;
                iv.micros.serialize(writer)?;
            }
            Value::Uuid(bytes) => {
                13u8.serialize(writer)?;
                writer.write_all_oxidb(bytes)?;
            }
            Value::Json(json) => {
                14u8.serialize(writer)?;
                let encoded = serde_json::to_string(json).map_err(OxidbError::Json)?;
                encoded.serialize(writer)?;
            }
        }
        Ok(())
    }
}

impl Deserialize for Value {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        match u8::deserialize(reader)? {
            0 => Ok(Value::Integer(i64::deserialize(reader)?)),
            1 => Ok(Value::Float(f64::deserialize(reader)?)),
            2 => Ok(Value::Text(String::deserialize(reader)?)),
            3 => Ok(Value::Boolean(bool::deserialize(reader)?)),
            4 => Ok(Value::Blob(Vec::<u8>::deserialize(reader)?)),
            5 => Ok(Value::Vector(Vec::<f32>::deserialize(reader)?)),
            6 => Ok(Value::Null),
            7 => {
                let mut bytes = [0; 16];
                reader.read_exact_oxidb(&mut bytes)?;
                let scale = u8::deserialize(reader)?;
                crate::core::common::types::Decimal::from_coefficient(
                    i128::from_le_bytes(bytes),
                    scale,
                )
                .map(Value::Decimal)
                .map_err(|e| OxidbError::Deserialization(e.to_string()))
            }
            8 => {
                let days = i32::deserialize(reader)?;
                let s = serde_json::to_string(&days).map_err(OxidbError::Json)?;
                serde_json::from_str(&s).map(Value::Date).map_err(OxidbError::Json)
            }
            9 => {
                let micros = i64::deserialize(reader)?;
                let s = serde_json::to_string(&micros).map_err(OxidbError::Json)?;
                serde_json::from_str(&s).map(Value::Time).map_err(OxidbError::Json)
            }
            10 => {
                let micros = i64::deserialize(reader)?;
                let s = serde_json::to_string(&micros).map_err(OxidbError::Json)?;
                serde_json::from_str(&s).map(Value::Timestamp).map_err(OxidbError::Json)
            }
            11 => {
                let micros = i64::deserialize(reader)?;
                let s = serde_json::to_string(&micros).map_err(OxidbError::Json)?;
                serde_json::from_str(&s).map(Value::TimestampTz).map_err(OxidbError::Json)
            }
            12 => {
                let months = i32::deserialize(reader)?;
                let days = i32::deserialize(reader)?;
                let micros = i64::deserialize(reader)?;
                Ok(Value::Interval(crate::core::common::types::SqlInterval {
                    months,
                    days,
                    micros,
                }))
            }
            13 => {
                let mut bytes = [0u8; 16];
                reader.read_exact_oxidb(&mut bytes)?;
                Ok(Value::Uuid(bytes))
            }
            14 => {
                let encoded = String::deserialize(reader)?;
                serde_json::from_str(&encoded).map(Value::Json).map_err(OxidbError::Json)
            }
            n => Err(OxidbError::Deserialization(format!("Invalid Value variant: {n}"))),
        }
    }
}

impl Serialize for PageId {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        self.0.serialize(writer)
    }
}

impl Deserialize for PageId {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        Ok(PageId(u64::deserialize(reader)?))
    }
}

impl Serialize for TransactionId {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        self.0.serialize(writer)
    }
}

impl Deserialize for TransactionId {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        Ok(TransactionId(u64::deserialize(reader)?))
    }
}

impl Serialize for SlotId {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        self.0.serialize(writer)
    }
}

impl Deserialize for SlotId {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        Ok(SlotId(u16::deserialize(reader)?))
    }
}

// Implementation for u16
impl Serialize for u16 {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        writer.write_all_oxidb(&self.to_le_bytes())
    }
}

impl Deserialize for u16 {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let mut bytes = [0u8; 2];
        reader.read_exact_oxidb(&mut bytes)?;
        Ok(u16::from_le_bytes(bytes))
    }
}

// Implementation for i64
impl Serialize for i64 {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        writer.write_all_oxidb(&self.to_le_bytes())
    }
}

impl Deserialize for i64 {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let mut bytes = [0u8; 8];
        reader.read_exact_oxidb(&mut bytes)?;
        Ok(i64::from_le_bytes(bytes))
    }
}

// Implementation for f64
impl Serialize for f64 {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        writer.write_all_oxidb(&self.to_le_bytes())
    }
}

impl Deserialize for f64 {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let mut bytes = [0u8; 8];
        reader.read_exact_oxidb(&mut bytes)?;
        Ok(f64::from_le_bytes(bytes))
    }
}

// Implementation for bool
impl Serialize for bool {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        u8::from(*self).serialize(writer)
    }
}

impl Deserialize for bool {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        Ok(u8::deserialize(reader)? != 0)
    }
}

// Implementation for f32
impl Serialize for f32 {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        writer.write_all_oxidb(&self.to_le_bytes())
    }
}

impl Deserialize for f32 {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let mut bytes = [0u8; 4];
        reader.read_exact_oxidb(&mut bytes)?;
        Ok(f32::from_le_bytes(bytes))
    }
}

// Implementation for HashMap
use std::collections::HashMap;

impl<K, V> Serialize for HashMap<K, V>
where
    K: Serialize,
    V: Serialize,
{
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        // Write the number of entries
        (self.len() as u64).serialize(writer)?;

        // Write each key-value pair
        for (key, value) in self {
            key.serialize(writer)?;
            value.serialize(writer)?;
        }

        Ok(())
    }
}

impl<K, V> Deserialize for HashMap<K, V>
where
    K: Deserialize + Eq + std::hash::Hash,
    V: Deserialize,
{
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        // Read the number of entries
        let len = checked_len(u64::deserialize(reader)?)?;

        let mut map = HashMap::new();

        // Read each key-value pair before growing storage so truncated prefixes
        // never speculatively allocate, and duplicate keys at capacity update
        // in place without triggering a reservation or rehash.
        for idx in 0..len {
            let key = K::deserialize(reader)?;
            let value = V::deserialize(reader)?;
            if map.len() == map.capacity() {
                if !map.is_empty() {
                    if let Some(existing) = map.get_mut(&key) {
                        *existing = value;
                        continue;
                    }
                }
                let remaining = len - idx;
                let extra = map.len().max(1).min(remaining);
                map.try_reserve(extra).map_err(|e| {
                    OxidbError::Deserialization(format!("Failed to grow deserialized map: {e}"))
                })?;
            }
            map.insert(key, value);
        }

        Ok(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_u8_roundtrip() {
        let value = 42u8;
        let serialized = serialize_to_vec(&value).unwrap();
        let deserialized: u8 = deserialize(&mut &serialized[..]).unwrap();
        assert_eq!(value, deserialized);
    }

    #[test]
    fn test_u64_roundtrip() {
        let value = 0x1234_5678_9ABC_DEF0u64;
        let serialized = serialize_to_vec(&value).unwrap();
        let deserialized: u64 = deserialize(&mut &serialized[..]).unwrap();
        assert_eq!(value, deserialized);
    }

    #[test]
    fn test_vec_roundtrip() {
        let value = vec![1, 2, 3, 4, 5];
        let serialized = serialize_to_vec(&value).unwrap();
        let deserialized: Vec<u8> = deserialize(&mut &serialized[..]).unwrap();
        assert_eq!(value, deserialized);
    }

    #[test]
    fn test_string_roundtrip() {
        let value = "Hello, World!".to_string();
        let serialized = serialize_to_vec(&value).unwrap();
        let deserialized: String = deserialize(&mut &serialized[..]).unwrap();
        assert_eq!(value, deserialized);
    }

    #[test]
    fn test_option_roundtrip() {
        let value1: Option<u64> = Some(42);
        let serialized1 = serialize_to_vec(&value1).unwrap();
        let deserialized1: Option<u64> = deserialize(&mut &serialized1[..]).unwrap();
        assert_eq!(value1, deserialized1);

        let value2: Option<u64> = None;
        let serialized2 = serialize_to_vec(&value2).unwrap();
        let deserialized2: Option<u64> = deserialize(&mut &serialized2[..]).unwrap();
        assert_eq!(value2, deserialized2);
    }

    #[test]
    fn test_malformed_lengths_rejected_without_oom() {
        for bad_len in [u64::MAX, u64::MAX / 2, 10_000_000_u64] {
            let bytes = bad_len.to_le_bytes();
            assert!(deserialize::<_, Vec<u8>>(&mut &bytes[..]).is_err());
            assert!(deserialize::<_, String>(&mut &bytes[..]).is_err());
            assert!(deserialize::<_, Vec<f32>>(&mut &bytes[..]).is_err());
            assert!(deserialize::<_, Vec<Value>>(&mut &bytes[..]).is_err());
            assert!(deserialize::<_, Vec<ActiveTransactionInfo>>(&mut &bytes[..]).is_err());
            assert!(deserialize::<_, Vec<DirtyPageInfo>>(&mut &bytes[..]).is_err());
            assert!(deserialize::<_, HashMap<Vec<u8>, Vec<u8>>>(&mut &bytes[..]).is_err());
        }
        // Existing f32 cap error message preserved.
        let over_f32_cap = (MAX_F32_ELEMENTS + 1).to_le_bytes();
        let err = deserialize::<_, Vec<f32>>(&mut &over_f32_cap[..]).unwrap_err();
        assert!(
            matches!(err, OxidbError::Deserialization(msg) if msg.contains("maximum allowed elements"))
        );
    }

    #[test]
    fn test_vec_u8_retries_interrupted_and_handles_multi_chunk_payload() {
        struct FlakyReader<'a> {
            data: &'a [u8],
            pos: usize,
            interrupt_every_other: bool,
        }
        impl Read for FlakyReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.interrupt_every_other = !self.interrupt_every_other;
                if self.interrupt_every_other {
                    return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "retry"));
                }
                let remaining = &self.data[self.pos..];
                if remaining.is_empty() {
                    return Ok(0);
                }
                let n = remaining.len().min(buf.len()).min(1024);
                buf[..n].copy_from_slice(&remaining[..n]);
                self.pos += n;
                Ok(n)
            }
        }

        let payload: Vec<u8> =
            (0..(BYTE_READ_CHUNK_SIZE * 2 + 123)).map(|i| (i % 251) as u8).collect();
        let encoded = serialize_to_vec(&payload).unwrap();
        let mut reader = FlakyReader { data: &encoded, pos: 0, interrupt_every_other: false };
        let decoded: Vec<u8> = deserialize(&mut reader).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn test_hashmap_duplicate_key_overwrite_preserved() {
        let mut encoded = Vec::new();
        2u64.serialize(&mut encoded).unwrap();
        b"k".to_vec().serialize(&mut encoded).unwrap();
        b"first".to_vec().serialize(&mut encoded).unwrap();
        b"k".to_vec().serialize(&mut encoded).unwrap();
        b"second".to_vec().serialize(&mut encoded).unwrap();
        let decoded: HashMap<Vec<u8>, Vec<u8>> = deserialize(&mut &encoded[..]).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded.get(b"k".as_slice()), Some(&b"second".to_vec()));
    }
}
