use super::{profile_rows, utils, DEFAULT_VALUE_INDEX_NAME};
use crate::core::common::{serialization::serialize_data_type, types::ColumnType, OxidbError};
use crate::core::indexing::manager::IndexManager;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::{DataType, Schema};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

fn unsupported() -> OxidbError {
    OxidbError::Storage(
        "Ambiguous or unsupported legacy SQL catalog; use a reviewed detached migration".into(),
    )
}

/// Only catalogs whose row locators, types and constraints can be proven are
/// eligible. Old index files are derived state and are never read here.
pub(crate) fn recover<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    store: &S,
    path: PathBuf,
    committed: &HashSet<u64>,
) -> Result<Option<IndexManager>, OxidbError> {
    let rows = store.scan_visible(0, committed)?;
    let mut schemas = BTreeMap::new();
    let mut names = HashSet::new();
    for (key, bytes) in &rows {
        let Some(raw) = key.strip_prefix(b"schema:") else {
            continue;
        };
        let table = std::str::from_utf8(raw).map_err(|_| unsupported())?;
        let schema: Schema = serde_json::from_slice(bytes)?;
        if serde_json::from_slice::<serde_json::Value>(bytes)? != serde_json::to_value(&schema)? {
            return Err(unsupported());
        }
        let mut columns = HashSet::new();
        if schema.columns.iter().filter(|col| col.is_primary_key).count() != 1
            || schema.columns.iter().any(|col| {
                !utils::unambiguous_legacy_column(table, &col.name)
                    || (col.is_primary_key
                        && !utils::unambiguous_legacy_namespace(table, &col.name))
                    || !columns.insert(&col.name)
                    || (col.is_primary_key
                        && (col.data_type != ColumnType::Integer
                            || col.is_nullable
                            || !col.is_unique))
            })
        {
            return Err(unsupported());
        }
        for col in schema.columns.iter().filter(|c| c.is_primary_key || c.is_unique) {
            if !names.insert(format!("idx_{table}_{}", col.name)) {
                return Err(unsupported());
            }
        }
        schemas.insert(table.to_owned(), schema);
    }
    if schemas.is_empty() {
        return Ok(None);
    } // No SQL catalog: retain raw KV path.
    names.insert(DEFAULT_VALUE_INDEX_NAME.into());
    // Validate rows and ensure no raw/foreign key is silently reinterpreted.
    let mut seen = HashSet::new();
    for (key, bytes) in &rows {
        if key.starts_with(b"schema:")
            || key.starts_with(b"sys:seq:")
            || key.starts_with(b"sys:index:")
        {
            continue;
        }
        let (table, values) =
            if let Some(decoded) = super::constraints::decode_parity_row(key, bytes, &schemas)? {
                decoded
            } else {
                let (t, _, v) = profile_rows::decode_profile_row(key, bytes, &schemas)?;
                (t, v)
            };
        for (col, value) in schemas[table].columns.iter().zip(values) {
            if (col.is_primary_key || col.is_unique)
                && value != DataType::Null
                && !seen.insert((table.to_owned(), col.name.clone(), value))
            {
                return Err(OxidbError::ConstraintViolation(
                    "Duplicate recovered UNIQUE value".into(),
                ));
            }
        }
    }
    if path.exists() {
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(unsupported());
        }
        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            let meta = entry.file_type()?;
            let file = entry.file_name();
            let file = file.to_str().ok_or_else(unsupported)?;
            if !meta.is_file()
                || meta.is_symlink()
                || !file
                    .strip_suffix(".idx")
                    .is_some_and(|name| names.contains(name) || name.starts_with("pidx_"))
            {
                return Err(unsupported());
            }
        }
    }
    let mut indexes = IndexManager::new_with_auto_discovery(path, false)?;
    for name in names {
        indexes.create_empty_hash_index(name)?;
    }
    for (key, bytes) in &rows {
        if key.starts_with(b"schema:")
            || key.starts_with(b"sys:seq:")
            || key.starts_with(b"sys:index:")
        {
            continue;
        }
        let Some((table, values)) = super::constraints::decode_parity_row(key, bytes, &schemas)?
        else {
            continue;
        };
        for (col, value) in schemas[table].columns.iter().zip(values) {
            if (col.is_primary_key || col.is_unique) && value != DataType::Null {
                indexes.insert_into_index(
                    &format!("idx_{table}_{}", col.name),
                    &serialize_data_type(&value)?,
                    key,
                )?;
            }
        }
        indexes.insert_into_index(DEFAULT_VALUE_INDEX_NAME, bytes, key)?;
    }
    Ok(Some(indexes))
}
