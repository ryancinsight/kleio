//! Bounded, streaming version-2 vendor logical importer targeting leased `v4` profiles.
//!
//! Preserves `vendor_import` v1 completely untouched. Accepts multi-table schemas,
//! all `v4` column types, `PRIMARY KEY` (single/composite), `UNIQUE`, `CHECK`,
//! `DEFAULT`, `FOREIGN KEY` constraints, and column-level `SERIAL`/`IDENTITY` sequences.

mod ingest;
mod manifest;

use super::{profile_admission, Connection};
use crate::core::common::OxidbError;
use manifest::{parse_and_validate, reject, PreparedManifestV2, MAX_MANIFEST_BYTES_V2};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Cursor, Read};
use std::path::{Path, PathBuf};

/// Per-table import tally in a [`VendorMigrationReceiptV2`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorTableReceiptV2 {
    pub table: String,
    pub rows: usize,
}

/// Verified destination receipt for a version-2 vendor logical import into `v4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorMigrationReceiptV2 {
    pub profile_directory: PathBuf,
    pub source_engine: String,
    pub source_version: String,
    pub source_namespace: String,
    pub format_version: u32,
    pub storage_format: &'static str,
    pub tables: Vec<VendorTableReceiptV2>,
    pub total_rows: usize,
    pub sequences_restored: usize,
}

struct StagingGuard {
    root: PathBuf,
    committed: bool,
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

fn read_bounded_manifest(path: &Path) -> Result<Vec<u8>, OxidbError> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(reject("Manifest path must be a regular file"));
    }
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES_V2 as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_MANIFEST_BYTES_V2 {
        return Err(reject("Logical v2 manifest exceeds bounded byte limit"));
    }
    Ok(bytes)
}

fn open_projection_reader(path: &Path) -> Result<BufReader<std::fs::File>, OxidbError> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(reject(format!("Projection file must be a regular file: {}", path.display())));
    }
    let file = std::fs::File::open(path)?;
    Ok(BufReader::new(file))
}

fn execute_import<'a>(
    manifest: PreparedManifestV2,
    destination: &Path,
    mut open_reader: impl FnMut(&str, Option<&str>) -> Result<Box<dyn BufRead + 'a>, OxidbError>,
) -> Result<VendorMigrationReceiptV2, OxidbError> {
    profile_admission::reject_leased_profile_ancestor(destination)?;
    if destination.exists() {
        return Err(reject("Destination directory already exists"));
    }
    // Validate all projection inputs exist before creating any directory.
    let mut readers = Vec::with_capacity(manifest.tables.len());
    for table in &manifest.tables {
        readers.push(open_reader(&table.table_name, table.projection_file.as_deref())?);
    }

    std::fs::create_dir(destination)?;
    let mut guard = StagingGuard { root: destination.to_path_buf(), committed: false };
    let staging = destination.join("staging");
    let published = destination.join("profile");

    let mut table_receipts = Vec::with_capacity(manifest.tables.len());
    let mut total_rows = 0usize;
    {
        let mut db = Connection::open_sql_transactional(&staging)?;
        ingest::create_all_tables(&mut db, &manifest)?;
        for (table, mut reader) in manifest.tables.iter().zip(readers) {
            let rows = ingest::stream_table_rows(&mut db, table, reader.as_mut())?;
            total_rows = total_rows
                .checked_add(rows)
                .ok_or_else(|| reject("Total migration row count overflow"))?;
            table_receipts.push(VendorTableReceiptV2 { table: table.table_name.clone(), rows });
        }
        ingest::restore_sequences(&mut db, &manifest)?;
        drop(db);
    }

    ingest::verify_reopened(&staging, &manifest)?;
    std::fs::rename(&staging, &published)?;
    guard.committed = true;

    Ok(VendorMigrationReceiptV2 {
        profile_directory: published,
        source_engine: manifest.source.engine.as_str().into(),
        source_version: manifest.source.version,
        source_namespace: manifest.source.namespace,
        format_version: 2,
        storage_format: "v4",
        tables: table_receipts,
        total_rows,
        sequences_restored: manifest.sequences.len(),
    })
}

impl Connection {
    /// Import a reviewed version-2 multi-table vendor logical manifest and JSONL
    /// row projections into a new leased `v4` profile directory.
    ///
    /// Preserves `migrate_vendor_logical_v1` behavior unchanged.
    pub fn migrate_vendor_logical_v2(
        manifest_json: &[u8],
        table_projections: &[(&str, &[u8])],
        destination_root: impl AsRef<Path>,
    ) -> Result<VendorMigrationReceiptV2, OxidbError> {
        let manifest = parse_and_validate(manifest_json)?;
        let mut map = BTreeMap::new();
        for &(name, data) in table_projections {
            if map.insert(name, data).is_some() {
                return Err(reject(format!("Duplicate projection buffer for table '{name}'")));
            }
        }
        if map.len() != manifest.tables.len() {
            return Err(reject("Projection buffer count must match manifest table count"));
        }
        execute_import(manifest, destination_root.as_ref(), |table_name, _| {
            let Some(&data) = map.get(table_name) else {
                return Err(reject(format!("Missing projection buffer for table '{table_name}'")));
            };
            Ok(Box::new(Cursor::new(data)))
        })
    }

    /// File-streaming equivalent of [`Self::migrate_vendor_logical_v2`].
    /// Resolves each table's `projection_file` safely inside `manifest_path`'s
    /// parent directory and streams JSONL rows in bounded transactions.
    pub fn migrate_vendor_logical_files_v2(
        manifest_path: impl AsRef<Path>,
        destination_root: impl AsRef<Path>,
    ) -> Result<VendorMigrationReceiptV2, OxidbError> {
        let manifest_path = manifest_path.as_ref();
        let bytes = read_bounded_manifest(manifest_path)?;
        let manifest = parse_and_validate(&bytes)?;
        let base_dir = manifest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        execute_import(manifest, destination_root.as_ref(), |table_name, file| {
            let Some(name) = file else {
                return Err(reject(format!(
                    "Table '{table_name}' missing projection_file for file-based import"
                )));
            };
            let full = base_dir.join(name);
            let reader = open_projection_reader(&full)?;
            Ok(Box::new(reader))
        })
    }
}
