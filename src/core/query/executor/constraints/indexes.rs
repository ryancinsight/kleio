//! Unbounded multi-column secondary index persistence under `sys:index:<name>`.

use super::foreign_key::{delete_raw_key, put_raw_key};
use super::validate::scan_table_maps;
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::constraints::IndexMeta;
use crate::core::types::{DataType, Schema};
use std::collections::{HashMap, HashSet};

pub(super) const INDEX_PREFIX: &str = "sys:index:";

fn index_meta_key(name: &str) -> Vec<u8> {
    format!("{INDEX_PREFIX}{name}").into_bytes()
}

pub(super) fn list_indexes<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
) -> Result<Vec<IndexMeta>, OxidbError> {
    let committed: HashSet<u64> = executor
        .transaction_manager
        .get_committed_tx_ids_snapshot()
        .into_iter()
        .map(|id| id.0)
        .collect();
    let snap = executor.transaction_manager.current_active_transaction_id().map_or(0, |id| id.0);
    let store =
        executor.store.read().map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?;
    let mut out = Vec::new();
    let mut collect = |key: &[u8], bytes: &[u8]| -> Result<(), OxidbError> {
        if key.starts_with(INDEX_PREFIX.as_bytes()) {
            out.push(serde_json::from_slice(bytes).map_err(OxidbError::Json)?);
        }
        Ok(())
    };
    match store.borrowed_visible_rows(snap, &committed) {
        Ok(rows) => {
            for (key, bytes) in rows {
                collect(key, bytes)?;
            }
        }
        Err(OxidbError::NotImplemented { .. }) => {
            for (key, bytes) in store.scan_visible(snap, &committed)? {
                collect(&key, &bytes)?;
            }
        }
        Err(err) => return Err(err),
    }
    Ok(out)
}

pub(crate) fn table_indexes<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
    table: &str,
) -> Result<Vec<IndexMeta>, OxidbError> {
    let mut metas = list_indexes(executor)?;
    metas.retain(|m| m.table.eq_ignore_ascii_case(table));
    Ok(metas)
}

pub(super) fn create_secondary_index<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    meta: IndexMeta,
    if_not_exists: bool,
) -> Result<(), OxidbError> {
    let key = index_meta_key(&meta.name);
    if executor.get(&key)?.is_some() {
        if if_not_exists {
            return Ok(());
        }
        return Err(OxidbError::AlreadyExists { name: format!("Index '{}'", meta.name) });
    }
    let Some(schema) = executor.get_table_schema(&meta.table)? else {
        return Err(OxidbError::TableNotFound(meta.table));
    };
    for col in &meta.columns {
        if !schema.columns.iter().any(|c| c.name.eq_ignore_ascii_case(col)) {
            return Err(OxidbError::InvalidInput {
                message: format!("Column '{col}' not found in table '{}'", meta.table),
            });
        }
    }
    let rows = scan_table_maps(executor, &meta.table)?;
    // Unbounded: no 1,024-row cap. Verify uniqueness if UNIQUE index requested.
    if meta.unique {
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        for (_, row) in &rows {
            let tuple: Vec<DataType> = meta
                .columns
                .iter()
                .map(|c| row.get(c.as_bytes()).cloned().unwrap_or(DataType::Null))
                .collect();
            if tuple.iter().any(|v| matches!(v, DataType::Null)) {
                continue;
            }
            let encoded = serde_json::to_vec(&tuple).map_err(OxidbError::Json)?;
            if !seen.insert(encoded) {
                return Err(OxidbError::ConstraintViolation(format!(
                    "Duplicate key violates UNIQUE index '{}'",
                    meta.name
                )));
            }
        }
    }
    let idx_name = format!("pidx_{}", meta.name);
    {
        let mut mgr = executor
            .index_manager
            .write()
            .map_err(|e| OxidbError::LockTimeout(format!("index write: {e}")))?;
        let _ = mgr.drop_index(&idx_name);
        mgr.create_empty_hash_index(idx_name.clone())?;
        for (row_key, row) in &rows {
            let tuple_bytes = encode_index_tuple(&meta.columns, row)?;
            if let Some(tb) = tuple_bytes {
                mgr.insert_into_index(&idx_name, &tb, row_key)?;
            }
        }
    }
    let meta_bytes = serde_json::to_vec(&meta).map_err(OxidbError::Json)?;
    put_raw_key(executor, key, meta_bytes)
}

pub(super) fn drop_secondary_index<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    name: &str,
    if_exists: bool,
) -> Result<(), OxidbError> {
    let key = index_meta_key(name);
    if executor.get(&key)?.is_none() {
        if if_exists {
            return Ok(());
        }
        return Err(OxidbError::Index(format!("Index '{name}' does not exist")));
    }
    delete_raw_key(executor, &key)?;
    let idx_name = format!("pidx_{name}");
    let _ = executor
        .index_manager
        .write()
        .map_err(|e| OxidbError::LockTimeout(format!("index write: {e}")))?
        .drop_index(&idx_name);
    Ok(())
}

pub(super) fn drop_table_indexes<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
) -> Result<(), OxidbError> {
    let metas: Vec<IndexMeta> = list_indexes(executor)?
        .into_iter()
        .filter(|m| m.table.eq_ignore_ascii_case(table))
        .collect();
    for meta in metas {
        drop_secondary_index(executor, &meta.name, true)?;
    }
    Ok(())
}

pub(crate) fn check_unique_secondary_indexes<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
>(
    executor: &super::super::QueryExecutor<S>,
    table: &str,
    row: &HashMap<Vec<u8>, DataType>,
    exclude_key: Option<&[u8]>,
) -> Result<(), OxidbError> {
    let metas = table_indexes(executor, table)?;
    check_unique_with_indexes(executor, table, row, exclude_key, &metas)
}

pub(crate) fn check_unique_with_indexes<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
>(
    executor: &super::super::QueryExecutor<S>,
    table: &str,
    row: &HashMap<Vec<u8>, DataType>,
    exclude_key: Option<&[u8]>,
    metas: &[IndexMeta],
) -> Result<(), OxidbError> {
    type TableRows = Vec<(Vec<u8>, HashMap<Vec<u8>, DataType>)>;
    let mut fallback_rows: Option<TableRows> = None;
    for meta in metas.iter().filter(|m| m.unique) {
        let Some(target) = encode_index_tuple(&meta.columns, row)? else {
            continue;
        };
        // Fast path: probe the in-memory `pidx_<name>` hash index when complete and valid.
        if executor.index_cache_valid {
            let idx_name = format!("pidx_{}", meta.name);
            let candidates = {
                let mgr = executor
                    .index_manager
                    .read()
                    .map_err(|e| OxidbError::LockTimeout(format!("index read: {e}")))?;
                if mgr.get_index(&idx_name).is_some() {
                    Some(mgr.find_by_index(&idx_name, &target)?.unwrap_or_default())
                } else {
                    None
                }
            };
            if let Some(row_keys) = candidates {
                for rk in row_keys {
                    if exclude_key.is_some_and(|ek| ek == rk.as_slice()) {
                        continue;
                    }
                    if let Some(bytes) = executor.get(&rk)? {
                        let existing = super::row_codec::decode_row_map(&bytes)?;
                        if encode_index_tuple(&meta.columns, &existing)?.as_deref()
                            == Some(target.as_slice())
                        {
                            return Err(OxidbError::ConstraintViolation(format!(
                                "Duplicate value violates UNIQUE index '{}'",
                                meta.name
                            )));
                        }
                    }
                }
                continue;
            }
        }
        let rows = match &fallback_rows {
            Some(r) => r,
            None => fallback_rows.insert(scan_table_maps(executor, table)?),
        };
        for (rk, existing) in rows {
            if exclude_key.is_some_and(|ek| ek == rk.as_slice()) {
                continue;
            }
            if encode_index_tuple(&meta.columns, existing)?.as_deref() == Some(target.as_slice()) {
                return Err(OxidbError::ConstraintViolation(format!(
                    "Duplicate value violates UNIQUE index '{}'",
                    meta.name
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn insert_row_into_table_indexes<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
    schema: &Schema,
    row_key: &[u8],
    row: &HashMap<Vec<u8>, DataType>,
) -> Result<(), OxidbError> {
    let metas = table_indexes(executor, table)?;
    insert_with_indexes(executor, table, schema, row_key, row, &metas)
}

pub(crate) fn insert_with_indexes<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
    schema: &Schema,
    row_key: &[u8],
    row: &HashMap<Vec<u8>, DataType>,
    metas: &[IndexMeta],
) -> Result<(), OxidbError> {
    let mgr = executor
        .index_manager
        .write()
        .map_err(|e| OxidbError::LockTimeout(format!("index write: {e}")))?;
    for col in schema.columns.iter().filter(|c| c.is_primary_key || c.is_unique) {
        if let Some(val) = row.get(col.name.as_bytes()) {
            if *val != DataType::Null || col.is_primary_key {
                let idx_name = format!("idx_{table}_{}", col.name);
                // Never lazily create a partial index on single-row insert.
                if mgr.get_index(&idx_name).is_some() {
                    let encoded = crate::core::common::serialization::serialize_data_type(val)?;
                    let _ = mgr.insert_into_index(&idx_name, &encoded, &row_key.to_vec());
                }
            }
        }
    }
    for meta in metas {
        let idx_name = format!("pidx_{}", meta.name);
        if mgr.get_index(&idx_name).is_some() {
            if let Some(tb) = encode_index_tuple(&meta.columns, row)? {
                let _ = mgr.insert_into_index(&idx_name, &tb, &row_key.to_vec());
            }
        }
    }
    Ok(())
}

pub(crate) fn remove_row_from_table_indexes<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
    row_key: &[u8],
    row: &HashMap<Vec<u8>, DataType>,
) -> Result<(), OxidbError> {
    let metas: Vec<IndexMeta> = list_indexes(executor)?
        .into_iter()
        .filter(|m| m.table.eq_ignore_ascii_case(table))
        .collect();
    let Some(schema) = executor.get_table_schema(table)? else {
        return Ok(());
    };
    let mgr = executor
        .index_manager
        .write()
        .map_err(|e| OxidbError::LockTimeout(format!("index write: {e}")))?;
    for col in schema.columns.iter().filter(|c| c.is_primary_key || c.is_unique) {
        if let Some(val) = row.get(col.name.as_bytes()) {
            let idx_name = format!("idx_{table}_{}", col.name);
            let encoded = crate::core::common::serialization::serialize_data_type(val)?;
            let _ = mgr.delete_from_index(&idx_name, &encoded, Some(&row_key.to_vec()));
        }
    }
    for meta in metas {
        let idx_name = format!("pidx_{}", meta.name);
        if let Some(tb) = encode_index_tuple(&meta.columns, row)? {
            let _ = mgr.delete_from_index(&idx_name, &tb, Some(&row_key.to_vec()));
        }
    }
    Ok(())
}

pub(crate) fn update_row_in_table_indexes<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
    old_key: &[u8],
    old_row: &HashMap<Vec<u8>, DataType>,
    new_key: &[u8],
    new_row: &HashMap<Vec<u8>, DataType>,
) -> Result<(), OxidbError> {
    remove_row_from_table_indexes(executor, table, old_key, old_row)?;
    if let Some(schema) = executor.get_table_schema(table)? {
        insert_row_into_table_indexes(executor, table, &schema, new_key, new_row)?;
    }
    Ok(())
}

fn encode_index_tuple(
    cols: &[String],
    row: &HashMap<Vec<u8>, DataType>,
) -> Result<Option<Vec<u8>>, OxidbError> {
    let mut vals = Vec::with_capacity(cols.len());
    for c in cols {
        let v = row.get(c.as_bytes()).cloned().unwrap_or(DataType::Null);
        if matches!(v, DataType::Null) {
            return Ok(None);
        }
        vals.push(v);
    }
    serde_json::to_vec(&vals).map(Some).map_err(OxidbError::Json)
}
