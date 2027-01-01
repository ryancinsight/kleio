//! Contiguous CSR-backed list of primary-key byte slices for index leaf buckets and hash postings.

use crate::core::common::bincode_compat::{Deserialize, Serialize};
use crate::core::common::OxidbError;
use crate::core::query::commands::Key as PrimaryKey;
use serde::ser::SerializeSeq;
use std::fmt;
use std::io::{Read, Write};

const MAX_PRIMARY_KEY_BYTES: usize = 1_000_000_000;
const INITIAL_PREALLOC_KEYS: usize = 1024;
const READ_CHUNK_BYTES: usize = 8192;

/// Flat byte-buffer storage for a list of primary keys (`data` + `offsets`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryKeyList {
    bytes: Vec<u8>,
    offsets: Vec<usize>,
}

impl Default for PrimaryKeyList {
    fn default() -> Self {
        Self::new()
    }
}

impl PrimaryKeyList {
    /// Create an empty primary-key list.
    #[must_use]
    pub fn new() -> Self {
        Self { bytes: Vec::new(), offsets: vec![0] }
    }

    /// Create a list containing a single primary key.
    #[must_use]
    pub fn from_single(pk: &[u8]) -> Self {
        let mut list = Self::new();
        list.push(pk);
        list
    }

    /// Number of stored primary keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// Whether no primary keys are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Borrow primary key `index`.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&[u8]> {
        let start = *self.offsets.get(index)?;
        let end = *self.offsets.get(index + 1)?;
        Some(&self.bytes[start..end])
    }

    /// Iterate over all stored primary keys as borrowed byte slices.
    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        self.offsets.windows(2).map(|w| &self.bytes[w[0]..w[1]])
    }

    /// Check whether `pk` is present in this list.
    #[must_use]
    pub fn contains(&self, pk: &[u8]) -> bool {
        self.iter().any(|existing| existing == pk)
    }

    /// Append a primary key to the contiguous buffer.
    pub fn push(&mut self, pk: &[u8]) {
        self.bytes.extend_from_slice(pk);
        self.offsets.push(self.bytes.len());
    }

    /// Retain only primary keys matching `predicate`.
    pub fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&[u8]) -> bool,
    {
        let mut new_bytes = Vec::with_capacity(self.bytes.len());
        let mut new_offsets = Vec::with_capacity(self.offsets.len());
        new_offsets.push(0);
        for pk in self.iter() {
            if predicate(pk) {
                new_bytes.extend_from_slice(pk);
                new_offsets.push(new_bytes.len());
            }
        }
        self.bytes = new_bytes;
        self.offsets = new_offsets;
    }

    /// Sort primary keys lexicographically in place.
    pub fn sort(&mut self) {
        if self.len() <= 1 {
            return;
        }
        let mut ranges: Vec<(usize, usize)> =
            self.offsets.windows(2).map(|w| (w[0], w[1])).collect();
        ranges.sort_by(|&(a0, a1), &(b0, b1)| self.bytes[a0..a1].cmp(&self.bytes[b0..b1]));
        let mut new_bytes = Vec::with_capacity(self.bytes.len());
        let mut new_offsets = Vec::with_capacity(self.offsets.len());
        new_offsets.push(0);
        for (start, end) in ranges {
            new_bytes.extend_from_slice(&self.bytes[start..end]);
            new_offsets.push(new_bytes.len());
        }
        self.bytes = new_bytes;
        self.offsets = new_offsets;
    }

    /// Materialize owned `PrimaryKey` copies for external trait boundaries.
    #[must_use]
    pub fn to_primary_keys(&self) -> Vec<PrimaryKey> {
        self.iter().map(<[u8]>::to_vec).collect()
    }
}

impl From<Vec<PrimaryKey>> for PrimaryKeyList {
    fn from(keys: Vec<PrimaryKey>) -> Self {
        let total_bytes: usize = keys.iter().map(Vec::len).sum();
        let mut bytes = Vec::with_capacity(total_bytes);
        let mut offsets = Vec::with_capacity(keys.len() + 1);
        offsets.push(0);
        for key in keys {
            bytes.extend_from_slice(&key);
            offsets.push(bytes.len());
        }
        Self { bytes, offsets }
    }
}

impl FromIterator<PrimaryKey> for PrimaryKeyList {
    fn from_iter<T: IntoIterator<Item = PrimaryKey>>(iter: T) -> Self {
        let mut list = Self::new();
        for key in iter {
            list.push(&key);
        }
        list
    }
}

impl Extend<PrimaryKey> for PrimaryKeyList {
    fn extend<T: IntoIterator<Item = PrimaryKey>>(&mut self, iter: T) {
        for key in iter {
            self.push(&key);
        }
    }
}

impl PartialEq<Vec<PrimaryKey>> for PrimaryKeyList {
    fn eq(&self, other: &Vec<PrimaryKey>) -> bool {
        self.len() == other.len() && self.iter().zip(other.iter()).all(|(a, b)| a == b.as_slice())
    }
}

impl PartialEq<PrimaryKeyList> for Vec<PrimaryKey> {
    fn eq(&self, other: &PrimaryKeyList) -> bool {
        other == self
    }
}

impl serde::Serialize for PrimaryKeyList {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.len()))?;
        for pk in self.iter() {
            seq.serialize_element(pk)?;
        }
        seq.end()
    }
}

impl<'de> serde::Deserialize<'de> for PrimaryKeyList {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PrimaryKeyListVisitor;

        impl<'de> serde::de::Visitor<'de> for PrimaryKeyListVisitor {
            type Value = PrimaryKeyList;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sequence of primary-key byte vectors")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut list = PrimaryKeyList::new();
                if let Some(hint) = seq.size_hint() {
                    let _ = list.offsets.try_reserve(hint.min(INITIAL_PREALLOC_KEYS));
                }
                while let Some(pk) = seq.next_element::<Vec<u8>>()? {
                    list.push(&pk);
                }
                Ok(list)
            }
        }

        deserializer.deserialize_seq(PrimaryKeyListVisitor)
    }
}

impl Serialize for PrimaryKeyList {
    fn serialize<W: Write>(&self, writer: &mut W) -> Result<(), OxidbError> {
        (self.len() as u64).serialize(writer)?;
        for pk in self.iter() {
            (pk.len() as u64).serialize(writer)?;
            writer.write_all(pk).map_err(OxidbError::Io)?;
        }
        Ok(())
    }
}

const SMALL_PK_READ_CHUNK_BYTES: usize = 128;

fn read_pk_chunked<const CHUNK: usize, R: Read>(
    reader: &mut R,
    pk_len: usize,
    is_last_entry: bool,
    bytes: &mut Vec<u8>,
) -> Result<(), OxidbError> {
    let mut chunk = [0u8; CHUNK];
    let mut remaining = pk_len;
    while remaining > 0 {
        let to_read = remaining.min(CHUNK);
        match reader.read(&mut chunk[..to_read]) {
            Ok(0) => {
                return Err(OxidbError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "Unexpected EOF while deserializing PrimaryKeyList entry",
                )));
            }
            Ok(n) => {
                if bytes.capacity() - bytes.len() < n {
                    if is_last_entry && n == remaining {
                        bytes.try_reserve_exact(n).map_err(|e| {
                            OxidbError::Deserialization(format!(
                                "Cannot reserve PrimaryKeyList bytes: {e}"
                            ))
                        })?;
                    } else if is_last_entry {
                        let grow = n.max(bytes.len()).min(remaining);
                        bytes.try_reserve(grow).map_err(|e| {
                            OxidbError::Deserialization(format!(
                                "Cannot reserve PrimaryKeyList bytes: {e}"
                            ))
                        })?;
                    } else {
                        bytes.try_reserve(n).map_err(|e| {
                            OxidbError::Deserialization(format!(
                                "Cannot reserve PrimaryKeyList bytes: {e}"
                            ))
                        })?;
                    }
                }
                bytes.extend_from_slice(&chunk[..n]);
                remaining -= n;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(OxidbError::Io(e)),
        }
    }
    Ok(())
}

#[inline(never)]
fn read_pk_large<R: Read>(
    reader: &mut R,
    pk_len: usize,
    is_last_entry: bool,
    bytes: &mut Vec<u8>,
) -> Result<(), OxidbError> {
    read_pk_chunked::<READ_CHUNK_BYTES, R>(reader, pk_len, is_last_entry, bytes)
}

impl Deserialize for PrimaryKeyList {
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        let len_u64 = u64::deserialize(reader)?;
        let len = usize::try_from(len_u64).map_err(|_| {
            OxidbError::Deserialization(format!(
                "PrimaryKeyList length {len_u64} exceeds usize capabilities"
            ))
        })?;
        if len == 0 {
            return Ok(Self::new());
        }

        // Defer all heap allocations until bytes/keys are actually read from `reader`
        // so malformed length prefixes allocate 0 bytes before hitting EOF.
        let mut bytes: Vec<u8> = Vec::new();
        let mut offsets: Vec<usize> = Vec::new();

        for idx in 0..len {
            let pk_len_u64 = u64::deserialize(reader)?;
            let pk_len = usize::try_from(pk_len_u64).map_err(|_| {
                OxidbError::Deserialization(format!(
                    "PrimaryKey length {pk_len_u64} exceeds usize capabilities"
                ))
            })?;
            if pk_len > MAX_PRIMARY_KEY_BYTES {
                return Err(OxidbError::Deserialization(format!(
                    "PrimaryKey length {pk_len} exceeds maximum allowed size of {MAX_PRIMARY_KEY_BYTES} bytes"
                )));
            }

            if pk_len > 0 {
                let is_last_entry = idx + 1 == len;
                if pk_len <= SMALL_PK_READ_CHUNK_BYTES {
                    read_pk_chunked::<SMALL_PK_READ_CHUNK_BYTES, R>(
                        reader,
                        pk_len,
                        is_last_entry,
                        &mut bytes,
                    )?;
                } else {
                    read_pk_large(reader, pk_len, is_last_entry, &mut bytes)?;
                }
            }

            if offsets.is_empty() {
                if len == 1 {
                    offsets.try_reserve_exact(2).map_err(|e| {
                        OxidbError::Deserialization(format!(
                            "Cannot reserve PrimaryKeyList offsets: {e}"
                        ))
                    })?;
                } else {
                    offsets.try_reserve(2).map_err(|e| {
                        OxidbError::Deserialization(format!(
                            "Cannot reserve PrimaryKeyList offsets: {e}"
                        ))
                    })?;
                }
                offsets.push(0);
            } else if offsets.len() == offsets.capacity() {
                let remaining_entries = len - idx;
                let extra = offsets.len().min(remaining_entries);
                if extra == remaining_entries {
                    offsets.try_reserve_exact(extra).map_err(|e| {
                        OxidbError::Deserialization(format!(
                            "Cannot reserve PrimaryKeyList offsets: {e}"
                        ))
                    })?;
                } else {
                    offsets.try_reserve(extra).map_err(|e| {
                        OxidbError::Deserialization(format!(
                            "Cannot reserve PrimaryKeyList offsets: {e}"
                        ))
                    })?;
                }
            }
            offsets.push(bytes.len());
        }
        Ok(Self { bytes, offsets })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::common::bincode_compat;

    #[test]
    fn bincode_wire_format_matches_legacy_vec_of_vec_u8() {
        let mut list = PrimaryKeyList::new();
        assert!(list.is_empty());
        assert_eq!(list.get(0), None);
        list.push(b"pk_b");
        list.push(b"");
        list.push(b"pk_a");

        let bytes = bincode_compat::serialize_to_vec(&list).unwrap();
        // Legacy format: u64 count (3), then each u64 len + payload bytes.
        let mut expected = Vec::new();
        expected.extend_from_slice(&3u64.to_le_bytes());
        expected.extend_from_slice(&4u64.to_le_bytes());
        expected.extend_from_slice(b"pk_b");
        expected.extend_from_slice(&0u64.to_le_bytes());
        expected.extend_from_slice(&4u64.to_le_bytes());
        expected.extend_from_slice(b"pk_a");
        assert_eq!(bytes, expected);

        let mut decoded: PrimaryKeyList =
            bincode_compat::deserialize(&mut bytes.as_slice()).unwrap();
        assert_eq!(decoded, list);
        decoded.sort();
        assert_eq!(
            decoded.to_primary_keys(),
            vec![b"".to_vec(), b"pk_a".to_vec(), b"pk_b".to_vec()]
        );
        decoded.retain(|pk| !pk.is_empty());
        assert_eq!(decoded.to_primary_keys(), vec![b"pk_a".to_vec(), b"pk_b".to_vec()]);
    }

    #[test]
    fn serde_json_wire_format_matches_legacy_and_rejects_corrupt_csr() {
        let mut list = PrimaryKeyList::new();
        list.push(b"pk1");
        list.push(b"pk2");
        let json = serde_json::to_string(&list).unwrap();
        let legacy_json = serde_json::to_string(&vec![b"pk1".to_vec(), b"pk2".to_vec()]).unwrap();
        assert_eq!(json, legacy_json);
        let decoded: PrimaryKeyList = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, list);
        assert!(serde_json::from_str::<PrimaryKeyList>(r#"{"bytes":[],"offsets":[0,99]}"#).is_err());
    }

    #[test]
    fn bincode_deserialize_rejects_malformed_lengths_without_panic() {
        let huge_count = u64::MAX.to_le_bytes();
        assert!(
            bincode_compat::deserialize::<_, PrimaryKeyList>(&mut huge_count.as_slice()).is_err()
        );
        let bogus_count = 1_000_000_000u64.to_le_bytes();
        assert!(
            bincode_compat::deserialize::<_, PrimaryKeyList>(&mut bogus_count.as_slice()).is_err()
        );
        let mut bogus_pk_len = Vec::new();
        bogus_pk_len.extend_from_slice(&1u64.to_le_bytes());
        bogus_pk_len.extend_from_slice(&u64::MAX.to_le_bytes());
        assert!(
            bincode_compat::deserialize::<_, PrimaryKeyList>(&mut bogus_pk_len.as_slice()).is_err()
        );
    }
}
