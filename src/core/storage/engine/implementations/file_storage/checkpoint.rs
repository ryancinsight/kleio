//! Crash-safe checkpoint and compaction format for leased transactional profiles.

use super::fsync::sync_parent_dir;
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::{visible_value, RowEvent};
use moirai_crypto::sha256;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

pub(crate) const CHECKPOINT_FILE: &str = "checkpoint.snap";
pub(crate) const CHECKPOINT_TMP_FILE: &str = "checkpoint.snap.tmp";
pub(crate) const WAL_NEXT_FILE: &str = "rows.db.wal.next";
const CHECKPOINT_MAGIC: &[u8; 16] = b"KLEIO_CKPT_V1\0\0\0";
const CHECKPOINT_FORMAT_VERSION: u32 = 1;
const HEADER_LEN: usize = 16 + 4 + 8 + 8 + 8 + 8 + 8;
const TRAILER_LEN: usize = 32;
pub(crate) const MAX_CHECKPOINT_BYTES: usize = 64 * 1024 * 1024;
const MAX_FIELD_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CheckpointWatermark {
    pub(crate) base_lsn: u64,
    pub(crate) latest_committed_tx: u64,
    pub(crate) highest_tx_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoadedCheckpoint {
    pub(crate) watermark: CheckpointWatermark,
    pub(crate) entries: Vec<(Vec<u8>, Vec<u8>)>,
    pub(crate) bytes_len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WrittenCheckpoint {
    pub(crate) watermark: CheckpointWatermark,
    pub(crate) live_entries: usize,
    pub(crate) checkpoint_bytes: u64,
    pub(crate) wal_bytes_before: u64,
}

pub(crate) fn checkpoint_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join(CHECKPOINT_FILE)
}

pub(crate) fn checkpoint_tmp_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join(CHECKPOINT_TMP_FILE)
}

pub(crate) fn wal_next_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join(WAL_NEXT_FILE)
}

fn ensure_regular_file(path: &Path) -> Result<fs::Metadata, OxidbError> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(OxidbError::Storage("Checkpoint path must be a regular file".into()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(OxidbError::Storage("Checkpoint path must not be a reparse point".into()));
        }
    }
    Ok(meta)
}

/// Remove orphaned staging files left by a crash prior to atomic rename.
/// Only called under the exclusive writer lease after recovery validation.
pub(crate) fn cleanup_staging_files(profile_dir: &Path) -> Result<(), OxidbError> {
    let mut removed = false;
    for candidate in [checkpoint_tmp_path(profile_dir), wal_next_path(profile_dir)] {
        match fs::symlink_metadata(&candidate) {
            Ok(_) => {
                ensure_regular_file(&candidate)?;
                fs::remove_file(&candidate)?;
                removed = true;
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    if removed {
        sync_parent_dir(&checkpoint_path(profile_dir))?;
    }
    Ok(())
}

fn encode_checkpoint_bytes(
    watermark: CheckpointWatermark,
    sorted_entries: &[(Vec<u8>, Vec<u8>)],
) -> Result<Vec<u8>, OxidbError> {
    let mut payload_len: usize = 0;
    for (k, v) in sorted_entries {
        if k.len() > MAX_FIELD_BYTES || v.len() > MAX_FIELD_BYTES {
            return Err(OxidbError::Storage("Checkpoint entry exceeds field limit".into()));
        }
        payload_len = payload_len
            .checked_add(16)
            .and_then(|n| n.checked_add(k.len()))
            .and_then(|n| n.checked_add(v.len()))
            .ok_or_else(|| OxidbError::Storage("Checkpoint size overflow".into()))?;
    }
    let total_len = HEADER_LEN
        .checked_add(payload_len)
        .and_then(|n| n.checked_add(TRAILER_LEN))
        .ok_or_else(|| OxidbError::Storage("Checkpoint size overflow".into()))?;
    if total_len > MAX_CHECKPOINT_BYTES {
        return Err(OxidbError::Storage("Checkpoint exceeds maximum byte limit".into()));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(total_len)
        .map_err(|e| OxidbError::Storage(format!("Cannot reserve checkpoint buffer: {e}")))?;
    out.extend_from_slice(CHECKPOINT_MAGIC);
    out.extend_from_slice(&CHECKPOINT_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&watermark.base_lsn.to_le_bytes());
    out.extend_from_slice(&watermark.latest_committed_tx.to_le_bytes());
    out.extend_from_slice(&watermark.highest_tx_id.to_le_bytes());
    out.extend_from_slice(&(sorted_entries.len() as u64).to_le_bytes());
    out.extend_from_slice(&(payload_len as u64).to_le_bytes());
    for (k, v) in sorted_entries {
        out.extend_from_slice(&(k.len() as u64).to_le_bytes());
        out.extend_from_slice(k);
        out.extend_from_slice(&(v.len() as u64).to_le_bytes());
        out.extend_from_slice(v);
    }
    let digest = sha256(&out);
    out.extend_from_slice(&digest);
    Ok(out)
}

fn read_le_word(bytes: &[u8], cursor: &mut usize) -> Result<u32, OxidbError> {
    let end = cursor
        .checked_add(4)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| OxidbError::Storage("Truncated checkpoint header".into()))?;
    let mut buf = [0u8; 4];
    buf.copy_from_slice(&bytes[*cursor..end]);
    *cursor = end;
    Ok(u32::from_le_bytes(buf))
}

fn read_le_dword(bytes: &[u8], cursor: &mut usize) -> Result<u64, OxidbError> {
    let end = cursor
        .checked_add(8)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| OxidbError::Storage("Truncated checkpoint field".into()))?;
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&bytes[*cursor..end]);
    *cursor = end;
    Ok(u64::from_le_bytes(buf))
}

fn read_field_bytes(
    bytes: &[u8],
    cursor: &mut usize,
    end_limit: usize,
) -> Result<Vec<u8>, OxidbError> {
    let len_u64 = read_le_dword(&bytes[..end_limit], cursor)?;
    let len = usize::try_from(len_u64)
        .map_err(|_| OxidbError::Storage("Checkpoint field length overflow".into()))?;
    if len > MAX_FIELD_BYTES {
        return Err(OxidbError::Storage("Checkpoint entry exceeds field limit".into()));
    }
    let end = cursor
        .checked_add(len)
        .filter(|&end| end <= end_limit)
        .ok_or_else(|| OxidbError::Storage("Truncated checkpoint entry".into()))?;
    let mut field = Vec::new();
    field
        .try_reserve_exact(len)
        .map_err(|e| OxidbError::Storage(format!("Cannot reserve checkpoint field: {e}")))?;
    field.extend_from_slice(&bytes[*cursor..end]);
    *cursor = end;
    Ok(field)
}

/// Strictly decode and verify a checkpoint buffer with an optional byte cap.
pub(crate) fn decode_checkpoint_bytes(
    bytes: &[u8],
    max_bytes: usize,
) -> Result<LoadedCheckpoint, OxidbError> {
    if bytes.len() > max_bytes || bytes.len() > MAX_CHECKPOINT_BYTES {
        return Err(OxidbError::Storage("Checkpoint exceeds byte limit".into()));
    }
    if bytes.len() < HEADER_LEN + TRAILER_LEN {
        return Err(OxidbError::Storage("Truncated checkpoint file".into()));
    }
    let body_end = bytes.len() - TRAILER_LEN;
    let expected_digest = &bytes[body_end..];
    if sha256(&bytes[..body_end]).as_slice() != expected_digest {
        return Err(OxidbError::Storage("Checkpoint checksum mismatch".into()));
    }
    if &bytes[..16] != CHECKPOINT_MAGIC {
        return Err(OxidbError::Storage("Invalid checkpoint magic".into()));
    }
    let mut cursor = 16;
    let version = read_le_word(&bytes[..body_end], &mut cursor)?;
    if version != CHECKPOINT_FORMAT_VERSION {
        return Err(OxidbError::Storage("Unsupported checkpoint format version".into()));
    }
    let base_lsn = read_le_dword(&bytes[..body_end], &mut cursor)?;
    let latest_committed_tx = read_le_dword(&bytes[..body_end], &mut cursor)?;
    let highest_tx_id = read_le_dword(&bytes[..body_end], &mut cursor)?;
    if latest_committed_tx > highest_tx_id || base_lsn == u64::MAX {
        return Err(OxidbError::Storage("Invalid checkpoint watermark invariants".into()));
    }
    let entry_count = read_le_dword(&bytes[..body_end], &mut cursor)?;
    let payload_len = read_le_dword(&bytes[..body_end], &mut cursor)?;
    let expected_payload_len = (body_end - HEADER_LEN) as u64;
    if payload_len != expected_payload_len {
        return Err(OxidbError::Storage("Checkpoint payload length mismatch".into()));
    }
    let count = usize::try_from(entry_count)
        .map_err(|_| OxidbError::Storage("Checkpoint entry count overflow".into()))?;
    if count as u64 > payload_len / 16 {
        return Err(OxidbError::Storage("Checkpoint entry count exceeds payload".into()));
    }
    let mut entries = Vec::with_capacity(count);
    let mut prev_key: Option<&[u8]> = None;
    for idx in 0..count {
        let key = read_field_bytes(bytes, &mut cursor, body_end)?;
        let value = read_field_bytes(bytes, &mut cursor, body_end)?;
        if let Some(prev) = prev_key {
            if key.as_slice() <= prev {
                return Err(OxidbError::Storage(
                    "Checkpoint keys must be strictly sorted and unique".into(),
                ));
            }
        }
        entries.push((key, value));
        prev_key = Some(entries[idx].0.as_slice());
    }
    if cursor != body_end {
        return Err(OxidbError::Storage("Trailing bytes in checkpoint payload".into()));
    }
    Ok(LoadedCheckpoint {
        watermark: CheckpointWatermark { base_lsn, latest_committed_tx, highest_tx_id },
        entries,
        bytes_len: bytes.len() as u64,
    })
}

/// Load and validate `checkpoint.snap` from `profile_dir` if present.
pub(crate) fn load_checkpoint_if_present(
    profile_dir: &Path,
) -> Result<Option<LoadedCheckpoint>, OxidbError> {
    let path = checkpoint_path(profile_dir);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(OxidbError::Storage("Checkpoint path must be a regular file".into()));
    }
    ensure_regular_file(&path)?;
    if meta.len() > MAX_CHECKPOINT_BYTES as u64 {
        return Err(OxidbError::Storage("Checkpoint file exceeds maximum byte limit".into()));
    }
    let len = usize::try_from(meta.len())
        .map_err(|_| OxidbError::Storage("Checkpoint length overflow".into()))?;
    let file = File::open(&path)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|e| OxidbError::Storage(format!("Cannot reserve checkpoint buffer: {e}")))?;
    file.take(meta.len() + 1).read_to_end(&mut bytes)?;
    if bytes.len() != len {
        return Err(OxidbError::Storage("Checkpoint changed during read".into()));
    }
    decode_checkpoint_bytes(&bytes, MAX_CHECKPOINT_BYTES).map(Some)
}

/// Atomically write a durable checkpoint snapshot and rotate the WAL file.
pub(crate) fn write_leased_checkpoint(
    profile_dir: &Path,
    wal_path: &Path,
    cache: &HashMap<Vec<u8>, Vec<RowEvent<Vec<u8>>>>,
    committed: &HashSet<u64>,
    watermark: CheckpointWatermark,
) -> Result<WrittenCheckpoint, OxidbError> {
    let wal_bytes_before = fs::metadata(wal_path)?.len();
    let mut sorted_entries: Vec<(Vec<u8>, Vec<u8>)> = cache
        .iter()
        .filter_map(|(k, versions)| {
            visible_value(versions, 0, committed).map(|v| (k.clone(), v.clone()))
        })
        .collect();
    sorted_entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    let encoded = encode_checkpoint_bytes(watermark, &sorted_entries)?;
    let checkpoint_bytes = encoded.len() as u64;
    let live_entries = sorted_entries.len();

    let tmp_path = checkpoint_tmp_path(profile_dir);
    let final_path = checkpoint_path(profile_dir);
    let next_wal = wal_next_path(profile_dir);
    cleanup_staging_files(profile_dir)?;

    {
        let mut tmp_file = OpenOptions::new().write(true).create_new(true).open(&tmp_path)?;
        tmp_file.write_all(&encoded)?;
        tmp_file.sync_all()?;
    }
    fs::rename(&tmp_path, &final_path)?;
    sync_parent_dir(&final_path)?;

    {
        let next_wal_file = OpenOptions::new().write(true).create_new(true).open(&next_wal)?;
        next_wal_file.sync_all()?;
    }
    fs::rename(&next_wal, wal_path)?;
    sync_parent_dir(wal_path)?;

    Ok(WrittenCheckpoint { watermark, live_entries, checkpoint_bytes, wal_bytes_before })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_roundtrip_and_corruption_rejection() {
        let watermark =
            CheckpointWatermark { base_lsn: 42, latest_committed_tx: 9, highest_tx_id: 11 };
        let entries = vec![
            (b"a".to_vec(), b"one".to_vec()),
            (b"b".to_vec(), b"".to_vec()),
            (b"z".to_vec(), b"last".to_vec()),
        ];
        let encoded = encode_checkpoint_bytes(watermark, &entries).expect("encode checkpoint");
        let decoded =
            decode_checkpoint_bytes(&encoded, MAX_CHECKPOINT_BYTES).expect("decode checkpoint");
        assert_eq!(decoded.watermark, watermark);
        assert_eq!(decoded.entries, entries);
        assert_eq!(decoded.bytes_len, encoded.len() as u64);

        let mut flipped = encoded.clone();
        flipped[HEADER_LEN] ^= 0x01;
        assert!(matches!(
            decode_checkpoint_bytes(&flipped, MAX_CHECKPOINT_BYTES),
            Err(OxidbError::Storage(msg)) if msg.contains("checksum mismatch")
        ));

        assert!(matches!(
            decode_checkpoint_bytes(&encoded[..encoded.len() - 1], MAX_CHECKPOINT_BYTES),
            Err(OxidbError::Storage(_))
        ));

        let unsorted = vec![(b"b".to_vec(), b"1".to_vec()), (b"a".to_vec(), b"2".to_vec())];
        let bad_order = encode_checkpoint_bytes(watermark, &unsorted).expect("encode unsorted");
        assert!(matches!(
            decode_checkpoint_bytes(&bad_order, MAX_CHECKPOINT_BYTES),
            Err(OxidbError::Storage(msg)) if msg.contains("sorted and unique")
        ));
    }
}
