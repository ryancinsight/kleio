use crate::core::common::serialization::deserialize_bounded_bytes;
use crate::core::common::traits::DataSerializer;
use crate::core::common::OxidbError; // Changed
use crate::core::storage::engine::traits::{visible_version, VersionedValue};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{rename, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf}; // Added PathBuf for derive_wal_path

// Helper function to derive WAL path from DB path, needed for save_data_to_disk
// This was a local helper in the original tests, but useful here too.
// Made it internal to this module.
fn derive_wal_path(db_path: &Path) -> PathBuf {
    let mut wal_path = db_path.to_path_buf();
    let original_extension = wal_path.extension().map(std::ffi::OsStr::to_os_string);
    if let Some(ext) = original_extension {
        let mut new_ext = ext;
        new_ext.push(".wal");
        wal_path.set_extension(new_ext);
    } else {
        wal_path.set_extension("wal");
    }
    wal_path
}

/// Loads data from the main data file or a temporary recovery file into the cache.
/// This function does NOT handle WAL replay.
pub(super) fn load_data_from_disk(
    file_path: &Path,
    _wal_path: &Path, // Kept for signature compatibility if needed, but not used directly here
    cache: &mut HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>>,
) -> Result<(), OxidbError> {
    // Changed
    let temp_file_path = file_path.with_extension("tmp");

    if temp_file_path.exists() {
        match read_data_into_cache_internal(cache, &temp_file_path) {
            Ok(()) => {
                if let Err(e) = rename(&temp_file_path, file_path) {
                    return Err(OxidbError::Storage(format!( // Changed
                        "Successfully loaded from temporary file {} but failed to rename it to {}: {}",
                        temp_file_path.display(),
                        file_path.display(),
                        e
                    )));
                }
                return Ok(());
            }
            Err(load_err) => {
                eprintln!(
                    "Failed to load from temporary file {}: {}. Attempting to delete it.",
                    temp_file_path.display(),
                    load_err
                );
                if let Err(remove_err) = std::fs::remove_file(&temp_file_path) {
                    return Err(OxidbError::Storage(format!( // Changed
                        "Corrupted temporary file {} could not be loaded ({}) or deleted ({}). Manual intervention may be required.",
                        temp_file_path.display(),
                        load_err,
                        remove_err
                    )));
                }
            }
        }
    }
    // If temp file didn't exist, or loading from it failed and it was deleted, load main file.
    read_data_into_cache_internal(cache, file_path)
}

/// SQL admission is read-only: never promote or remove an ambiguous staging
/// file, and reject duplicate checkpoint keys before materializing rows.
pub(super) fn load_sql_data_from_disk(
    file_path: &Path,
    cache: &mut HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>>,
) -> Result<(), OxidbError> {
    match std::fs::symlink_metadata(file_path.with_extension("tmp")) {
        Ok(_) => {
            return Err(OxidbError::Storage(
                "Legacy SQL checkpoint staging exists; preserve both files for reviewed recovery"
                    .into(),
            ))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    match std::fs::symlink_metadata(file_path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(OxidbError::Storage("Legacy SQL checkpoint requires a regular file".into()))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    read_snapshot_pairs(BufReader::new(File::open(file_path)?), 1_000_000_000, |key, value| {
        if cache
            .insert(key, vec![VersionedValue { value, created_tx_id: 0, expired_tx_id: None }])
            .is_some()
        {
            return Err(OxidbError::Storage("Duplicate legacy SQL checkpoint key".into()));
        }
        Ok(())
    })
}
/// Reads key-value pairs from the specified file path into the cache.
/// Assumes data is version 0 (base version).
fn read_data_into_cache_internal(
    cache: &mut HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>>,
    file_to_load: &Path,
) -> Result<(), OxidbError> {
    // Changed
    cache.clear();
    let file = match File::open(file_to_load) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(OxidbError::Io(e)),
    };

    read_snapshot_pairs(BufReader::new(file), 1_000_000_000, |key, value| {
        cache.insert(key, vec![VersionedValue { value, created_tx_id: 0, expired_tx_id: None }]);
        Ok(())
    })
}

fn read_snapshot_pairs(
    mut reader: impl BufRead,
    max_field: usize,
    mut visit: impl FnMut(Vec<u8>, Vec<u8>) -> Result<(), OxidbError>,
) -> Result<(), OxidbError> {
    while !reader.fill_buf()?.is_empty() {
        let key = deserialize_bounded_bytes(&mut reader, max_field)
            .map_err(|e| OxidbError::Storage(format!("Failed to deserialize key: {e}")))?;
        let value = deserialize_bounded_bytes(&mut reader, max_field).map_err(|e| {
            OxidbError::Storage(format!("Failed to deserialize value for key: {e}"))
        })?;
        visit(key, value)?;
    }
    Ok(())
}

fn reject_snapshot_sidecars(path: &Path) -> Result<(), OxidbError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    for sidecar in [
        derive_wal_path(path),
        path.with_extension("tmp"),
        parent.join("oxidb.wal"),
        parent.join("oxidb_indexes"),
    ] {
        match std::fs::symlink_metadata(sidecar) {
            Ok(_) => return Err(OxidbError::Storage("Reviewed legacy snapshot must be a detached copy without WAL, temporary data, or legacy indexes".into())),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Decode a detached reviewed legacy main snapshot without instantiating a
/// store (which may promote temporary files or checkpoint on Drop). The
/// format lacks historical transaction authority; caller supplies the
/// reviewed committed-row snapshot, not a live database or WAL.
pub(super) fn read_reviewed_snapshot(path: &Path) -> Result<Vec<(Vec<u8>, Vec<u8>)>, OxidbError> {
    const MAX_SNAPSHOT: u64 = 64 * 1024 * 1024;
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(OxidbError::Storage("Reviewed legacy snapshot must be a regular file".into()));
    }
    reject_snapshot_sidecars(path)?;
    let file = File::open(path)?;
    let before = file.metadata()?;
    if before.len() > MAX_SNAPSHOT {
        return Err(OxidbError::Storage(
            "Reviewed snapshot exceeds the 64 MiB initial migration limit".into(),
        ));
    }
    let max_field = usize::try_from(before.len())
        .map_err(|_| OxidbError::Storage("Snapshot size exceeds address space".into()))?;
    let mut rows = BTreeMap::new();
    read_snapshot_pairs(BufReader::new((&file).take(before.len())), max_field, |key, value| {
        if rows.insert(key, value).is_some() {
            return Err(OxidbError::Storage("Duplicate key in reviewed legacy snapshot".into()));
        }
        Ok(())
    })?;
    let after = file.metadata()?;
    if before.len() != after.len() || before.modified()? != after.modified()? {
        return Err(OxidbError::Storage(
            "Reviewed legacy snapshot changed while being read".into(),
        ));
    }
    reject_snapshot_sidecars(path)?;
    Ok(rows.into_iter().collect())
}
/// Saves the current in-memory cache to disk and clears the WAL.
pub(super) fn save_data_to_disk(
    file_path: &Path,
    cache: &HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>>,
    committed_ids: &HashSet<u64>,
) -> Result<(), OxidbError> {
    // Changed
    let temp_file_path = file_path.with_extension("tmp");

    struct TempFileGuard<'a>(&'a PathBuf);
    impl Drop for TempFileGuard<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    let _temp_file_guard = TempFileGuard(&temp_file_path);

    let temp_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temp_file_path)
        .map_err(OxidbError::Io)?;

    let mut writer = BufWriter::new(temp_file);

    for (key, versions) in cache {
        if let Some(value_bytes) = visible_version(versions, 0, committed_ids) {
            // If a live version was found, serialize the key and that version's value.
            <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(key, &mut writer)
                .map_err(|e| OxidbError::Storage(format!("Failed to serialize key: {e}")))?;
            <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(value_bytes, &mut writer)
                .map_err(|e| OxidbError::Storage(format!("Failed to serialize value: {e}")))?;
        }
        // If value_to_persist is None (all versions were expired, i.e., key was deleted),
        // then nothing is written for this key, effectively removing it from the new data file.
    }

    writer.flush().map_err(OxidbError::Io)?;
    writer.get_ref().sync_all().map_err(OxidbError::Io)?;

    rename(&temp_file_path, file_path).map_err(|e| {
        let _ = std::fs::remove_file(&temp_file_path);
        OxidbError::Io(e)
    })?;

    // A failed unlink is not a successful checkpoint. The caller poisons
    // further writes until recovery, preserving the remaining WAL evidence.
    match std::fs::remove_file(derive_wal_path(file_path)) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(OxidbError::Io(error)),
    }
    Ok(())
}
