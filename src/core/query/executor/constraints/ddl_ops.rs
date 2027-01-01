//! Transactional `CREATE TABLE` and `DROP TABLE [IF EXISTS] [RESTRICT|CASCADE]`.

use super::foreign_key::{delete_raw_key, put_raw_key, referencing_fks};
use super::indexes::drop_table_indexes;
use super::sequences::TableSequenceKeys;
use super::validate::scan_table_maps_with;
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::constraints::TableConstraint;
use crate::core::types::schema::ColumnDef;
use crate::core::types::Schema;

pub(super) fn exec_create_table<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    name: String,
    if_not_exists: bool,
    mut columns: Vec<ColumnDef>,
    mut constraints: Vec<TableConstraint>,
) -> Result<(), OxidbError> {
    if executor.temporary.contains(&name) || executor.get_table_schema(&name)?.is_some() {
        if if_not_exists {
            return Ok(());
        }
        return Err(OxidbError::AlreadyExists { name: format!("Table '{name}'") });
    }
    if let Some((namespace, _)) = name.split_once('.') {
        if executor.get(&format!("sys:namespace:{namespace}").into_bytes())?.is_none() {
            return Err(OxidbError::InvalidInput {
                message: format!("Unknown schema '{namespace}'"),
            });
        }
    }
    super::super::profile_rows::validate_profile_schema_flags(
        &name,
        &columns,
        executor.decimal_profile,
        true,
    )?;
    let primary_count = columns.iter().filter(|c| c.is_primary_key).count()
        + constraints.iter().filter(|c| matches!(c, TableConstraint::PrimaryKey(_))).count();
    if primary_count > 1 {
        return Err(OxidbError::ConstraintViolation("Multiple primary keys".into()));
    }
    if executor.get(&format!("sys:view:{}", name.to_ascii_lowercase()).into_bytes())?.is_some() {
        return Err(OxidbError::AlreadyExists { name });
    }
    // Promote table-level PRIMARY KEY cols to non-nullable and mark flag on single PK.
    for c in &constraints {
        if let TableConstraint::PrimaryKey(pk_cols) = c {
            for pkc in pk_cols {
                let col = columns
                    .iter_mut()
                    .find(|col| col.name.eq_ignore_ascii_case(pkc))
                    .ok_or_else(|| OxidbError::InvalidInput {
                        message: format!("PRIMARY KEY column '{pkc}' not found in '{name}'"),
                    })?;
                col.is_nullable = false;
                if pk_cols.len() == 1 {
                    col.is_primary_key = true;
                    col.is_unique = true;
                }
            }
        }
    }
    // Resolve omitted FK ref_columns to parent's primary key columns.
    for c in &mut constraints {
        if let TableConstraint::ForeignKey(fk) = c {
            let parent = executor
                .get_table_schema(&fk.ref_table)?
                .ok_or_else(|| OxidbError::TableNotFound(fk.ref_table.clone()))?;
            if fk.ref_columns.is_empty() {
                fk.ref_columns =
                    parent.primary_key_columns().into_iter().map(str::to_owned).collect();
            }
            if fk.ref_columns.len() != fk.columns.len() {
                return Err(OxidbError::InvalidInput {
                    message: format!(
                        "FOREIGN KEY column count mismatch referencing '{}'",
                        fk.ref_table
                    ),
                });
            }
        }
    }
    let schema = Schema::with_constraints(columns, constraints);
    let schema_key = super::super::QueryExecutor::<S>::schema_key(&name);
    let bytes = serde_json::to_vec(&schema).map_err(OxidbError::Json)?;
    put_raw_key(executor, schema_key, bytes)?;
    let mut mgr = executor
        .index_manager
        .write()
        .map_err(|e| OxidbError::LockTimeout(format!("index write: {e}")))?;
    for col in schema.columns.iter().filter(|c| c.is_primary_key || c.is_unique) {
        let idx_name = format!("idx_{name}_{}", col.name);
        if mgr.get_index(&idx_name).is_none() {
            let _ = mgr.create_empty_hash_index(idx_name);
        }
    }
    Ok(())
}

pub(super) fn exec_drop_table<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    name: &str,
    if_exists: bool,
    cascade: bool,
) -> Result<(), OxidbError> {
    let Some(schema) = executor.get_table_schema(name)? else {
        if if_exists {
            return Ok(());
        }
        return Err(OxidbError::TableNotFound(name.to_owned()));
    };
    let refs = referencing_fks(executor, name)?;
    if !refs.is_empty() {
        if !cascade {
            let child = &refs[0].0;
            return Err(OxidbError::ConstraintViolation(format!(
                "Cannot drop table '{name}': referenced by foreign key in '{child}'"
            )));
        }
        // CASCADE drops referencing FK constraints from child tables.
        for (child_name, fk) in refs {
            let Some(child_schema_arc) = executor.get_table_schema(&child_name)? else {
                continue;
            };
            let mut child_schema = (*child_schema_arc).clone();
            child_schema
                .constraints
                .retain(|c| !matches!(c, TableConstraint::ForeignKey(f) if f == &fk));
            let key = super::super::QueryExecutor::<S>::schema_key(&child_name);
            let bytes = serde_json::to_vec(&child_schema).map_err(OxidbError::Json)?;
            put_raw_key(executor, key, bytes)?;
        }
    }
    let mut sequences = TableSequenceKeys::new(name);
    let rows = scan_table_maps_with(executor, name, |key| sequences.observe(key))?;
    for (rk, _) in rows {
        delete_raw_key(executor, &rk)?;
    }
    sequences.delete(executor)?;
    drop_table_indexes(executor, name)?;
    let schema_key = super::super::QueryExecutor::<S>::schema_key(name);
    delete_raw_key(executor, &schema_key)?;
    let mut mgr = executor
        .index_manager
        .write()
        .map_err(|e| OxidbError::LockTimeout(format!("index write: {e}")))?;
    for col in schema.columns.iter().filter(|c| c.is_primary_key || c.is_unique) {
        let _ = mgr.drop_index(&format!("idx_{name}_{}", col.name));
    }
    Ok(())
}
