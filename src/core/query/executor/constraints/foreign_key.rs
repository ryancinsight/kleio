//! Foreign-key referential actions (`RESTRICT`, `NO ACTION`, `CASCADE`, `SET NULL`)
//! on parent row `DELETE` and `UPDATE`.

use super::row_codec::{encode_row_key, encode_row_map};
use super::validate::{list_all_schemas, scan_table_maps};
use crate::core::common::types::TransactionId;
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::transaction::Transaction;
use crate::core::types::constraints::{ForeignKeySpec, ReferentialAction, TableConstraint};
use crate::core::types::DataType;
use std::collections::HashMap;

const MAX_FK_CASCADE_DEPTH: usize = 16;

/// Collect all `(child_table, fk_spec)` referencing `parent_table`.
pub(crate) fn referencing_fks<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
    parent_table: &str,
) -> Result<Vec<(String, ForeignKeySpec)>, OxidbError> {
    let schemas = list_all_schemas(executor)?;
    let mut out = Vec::new();
    for (table, schema) in schemas {
        for c in schema.constraints {
            if let TableConstraint::ForeignKey(fk) = c {
                if fk.ref_table.eq_ignore_ascii_case(parent_table) {
                    out.push((table.clone(), fk));
                }
            }
        }
    }
    Ok(out)
}

/// Enforce `ON DELETE` actions across all child tables referencing `parent_table`.
pub(crate) fn enforce_fk_on_delete<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    parent_table: &str,
    deleted_parent: &HashMap<Vec<u8>, DataType>,
    depth: usize,
) -> Result<(), OxidbError> {
    if depth > MAX_FK_CASCADE_DEPTH {
        return Err(OxidbError::Execution("FOREIGN KEY CASCADE depth limit exceeded".into()));
    }
    let refs = referencing_fks(executor, parent_table)?;
    for (child_table, fk) in refs {
        let child_rows = scan_table_maps(executor, &child_table)?;
        let Some(child_schema) = executor.get_table_schema(&child_table)? else {
            continue;
        };
        let parent_vals: Vec<DataType> = fk
            .ref_columns
            .iter()
            .map(|c| deleted_parent.get(c.as_bytes()).cloned().unwrap_or(DataType::Null))
            .collect();
        if parent_vals.iter().any(|v| matches!(v, DataType::Null)) {
            continue;
        }
        let matching: Vec<_> = child_rows
            .into_iter()
            .filter(|(_, r)| {
                fk.columns.iter().zip(&parent_vals).all(|(cc, pv)| r.get(cc.as_bytes()) == Some(pv))
            })
            .collect();
        if matching.is_empty() {
            continue;
        }
        match fk.on_delete {
            ReferentialAction::NoAction if fk.initially_deferred => {
                executor.deferred_check.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            ReferentialAction::Restrict | ReferentialAction::NoAction => {
                return Err(OxidbError::ConstraintViolation(format!(
                    "FOREIGN KEY RESTRICT: row in {parent_table} is referenced by {child_table}"
                )));
            }
            ReferentialAction::Cascade => {
                for (ckey, crow) in matching {
                    enforce_fk_on_delete(executor, &child_table, &crow, depth + 1)?;
                    delete_raw_key(executor, &ckey)?;
                    super::indexes::remove_row_from_table_indexes(
                        executor,
                        &child_table,
                        &ckey,
                        &crow,
                    )?;
                }
            }
            ReferentialAction::SetNull => {
                for (ckey, mut crow) in matching {
                    let old_row = crow.clone();
                    for cc in &fk.columns {
                        let col_def = child_schema.columns.iter().find(|c| c.name == *cc);
                        if col_def.is_some_and(|c| !c.is_nullable) {
                            return Err(OxidbError::ConstraintViolation(format!(
                                "FOREIGN KEY SET NULL failed: {child_table}.{cc} is NOT NULL"
                            )));
                        }
                        crow.insert(cc.as_bytes().to_vec(), DataType::Null);
                    }
                    let encoded = encode_row_map(crow.clone())?;
                    put_raw_key(executor, ckey.clone(), encoded)?;
                    super::indexes::update_row_in_table_indexes(
                        executor,
                        &child_table,
                        &ckey,
                        &old_row,
                        &ckey,
                        &crow,
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// Enforce `ON UPDATE` actions across child tables when a referenced parent key changes.
pub(crate) fn enforce_fk_on_update<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    parent_table: &str,
    old_parent: &HashMap<Vec<u8>, DataType>,
    new_parent: &HashMap<Vec<u8>, DataType>,
    depth: usize,
) -> Result<(), OxidbError> {
    if depth > MAX_FK_CASCADE_DEPTH {
        return Err(OxidbError::Execution("FOREIGN KEY CASCADE depth limit exceeded".into()));
    }
    let refs = referencing_fks(executor, parent_table)?;
    for (child_table, fk) in refs {
        let old_vals: Vec<DataType> = fk
            .ref_columns
            .iter()
            .map(|c| old_parent.get(c.as_bytes()).cloned().unwrap_or(DataType::Null))
            .collect();
        let new_vals: Vec<DataType> = fk
            .ref_columns
            .iter()
            .map(|c| new_parent.get(c.as_bytes()).cloned().unwrap_or(DataType::Null))
            .collect();
        if old_vals == new_vals || old_vals.iter().any(|v| matches!(v, DataType::Null)) {
            continue;
        }
        let Some(child_schema) = executor.get_table_schema(&child_table)? else {
            continue;
        };
        let matching: Vec<_> = scan_table_maps(executor, &child_table)?
            .into_iter()
            .filter(|(_, r)| {
                fk.columns.iter().zip(&old_vals).all(|(cc, pv)| r.get(cc.as_bytes()) == Some(pv))
            })
            .collect();
        if matching.is_empty() {
            continue;
        }
        match fk.on_update {
            ReferentialAction::NoAction if fk.initially_deferred => {
                executor.deferred_check.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            ReferentialAction::Restrict | ReferentialAction::NoAction => {
                return Err(OxidbError::ConstraintViolation(format!(
                    "FOREIGN KEY RESTRICT: update on {parent_table} breaks reference in {child_table}"
                )));
            }
            ReferentialAction::Cascade => {
                for (old_key, mut crow) in matching {
                    let old_row = crow.clone();
                    for (cc, nv) in fk.columns.iter().zip(&new_vals) {
                        crow.insert(cc.as_bytes().to_vec(), nv.clone());
                    }
                    enforce_fk_on_update(executor, &child_table, &old_row, &crow, depth + 1)?;
                    let new_key = encode_row_key(&child_table, &child_schema, &crow)?;
                    if new_key != old_key {
                        delete_raw_key(executor, &old_key)?;
                    }
                    put_raw_key(executor, new_key.clone(), encode_row_map(crow.clone())?)?;
                    super::indexes::update_row_in_table_indexes(
                        executor,
                        &child_table,
                        &old_key,
                        &old_row,
                        &new_key,
                        &crow,
                    )?;
                }
            }
            ReferentialAction::SetNull => {
                for (ckey, mut crow) in matching {
                    let old_row = crow.clone();
                    for cc in &fk.columns {
                        crow.insert(cc.as_bytes().to_vec(), DataType::Null);
                    }
                    put_raw_key(executor, ckey.clone(), encode_row_map(crow.clone())?)?;
                    super::indexes::update_row_in_table_indexes(
                        executor,
                        &child_table,
                        &ckey,
                        &old_row,
                        &ckey,
                        &crow,
                    )?;
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn put_raw_key<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    key: Vec<u8>,
    value: Vec<u8>,
) -> Result<(), OxidbError> {
    let tx = executor
        .transaction_manager
        .get_active_transaction()
        .map_or_else(|| Transaction::new(TransactionId(0)), Transaction::clone_for_store);
    super::super::savepoints::record_before_image(executor, &key)?;
    let lsn = if tx.id.0 == 0 { 0 } else { executor.log_manager.allocate_physical::<false>()? };
    executor
        .store
        .write()
        .map_err(|e| OxidbError::LockTimeout(format!("store write: {e}")))?
        .put(key, value, &tx, lsn)
}

pub(crate) fn delete_raw_key<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    key: &[u8],
) -> Result<(), OxidbError> {
    let tx = executor
        .transaction_manager
        .get_active_transaction()
        .map_or_else(|| Transaction::new(TransactionId(0)), Transaction::clone_for_store);
    let committed: std::collections::HashSet<u64> = executor
        .transaction_manager
        .get_committed_tx_ids_snapshot()
        .into_iter()
        .map(|id| id.0)
        .collect();
    super::super::savepoints::record_before_image(executor, key)?;
    let lsn = if tx.id.0 == 0 { 0 } else { executor.log_manager.allocate_physical::<false>()? };
    executor
        .store
        .write()
        .map_err(|e| OxidbError::LockTimeout(format!("store write: {e}")))?
        .delete(&key.to_vec(), &tx, lsn, &committed)?;
    Ok(())
}
