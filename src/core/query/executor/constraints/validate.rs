//! Row validation: `DEFAULT`, `SERIAL`/`IDENTITY`, `NOT NULL`, type coercion,
//! `UNIQUE` (single/multi-column, NULLs distinct), `CHECK` (3VL), and `FOREIGN KEY`.

use super::super::relational::eval::{eval_expr, ColInfo, EvalCtx};
use super::super::relational::expr_parser::Cursor;
use super::super::relational::lexer::tokenize;
use super::row_codec::{decode_row_map, match_row_table};
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::constraints::{ForeignKeySpec, TableConstraint};
use crate::core::types::{DataType, Schema};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Evaluate a SQL `DEFAULT` expression string (no row context).
pub(crate) fn eval_default_expr(expr_sql: &str) -> Result<DataType, OxidbError> {
    let tokens = tokenize(expr_sql)?;
    let mut cursor = Cursor::new(&tokens);
    let expr = cursor.parse_expr()?;
    cursor.finish()?;
    let ctx = EvalCtx::new(&[], &[], &[]);
    let mut c = 0;
    eval_expr(&expr, &ctx, &mut c)
}

/// Evaluate a `CHECK` expression under SQL 3VL: `TRUE` and `NULL` (`UNKNOWN`) pass; `FALSE` fails.
pub(super) fn eval_check_3vl(
    expr_sql: &str,
    schema: &Schema,
    row_map: &HashMap<Vec<u8>, DataType>,
) -> Result<bool, OxidbError> {
    let tokens = tokenize(expr_sql)?;
    let mut cursor = Cursor::new(&tokens);
    let expr = cursor.parse_expr()?;
    cursor.finish()?;
    let layout: Vec<ColInfo> =
        schema.columns.iter().map(|c| ColInfo::new(None, c.name.clone())).collect();
    let row: Vec<DataType> = schema
        .columns
        .iter()
        .map(|c| row_map.get(c.name.as_bytes()).cloned().unwrap_or(DataType::Null))
        .collect();
    let ctx = EvalCtx::new(&layout, &row, &[]);
    let mut c = 0;
    match eval_expr(&expr, &ctx, &mut c)? {
        DataType::Boolean(false) => Ok(false),
        DataType::Boolean(true) | DataType::Null => Ok(true),
        other => Err(OxidbError::ConstraintViolation(format!(
            "CHECK expression must evaluate to BOOLEAN, got {}",
            other.type_name()
        ))),
    }
}

pub(super) fn validate_row_values(
    table: &str,
    schema: &Schema,
    row_map: &mut HashMap<Vec<u8>, DataType>,
) -> Result<(), OxidbError> {
    // 1. Coerce types + NOT NULL + column CHECK
    for col in &schema.columns {
        let raw = row_map.get(col.name.as_bytes()).cloned().unwrap_or(DataType::Null);
        let coerced =
            super::super::parity_types::coerce_and_validate(&col.data_type, raw, table, &col.name)?;
        if !col.is_nullable && matches!(coerced, DataType::Null) {
            return Err(OxidbError::ConstraintViolation(format!(
                "NOT NULL constraint failed for {table}.{}",
                col.name
            )));
        }
        row_map.insert(col.name.as_bytes().to_vec(), coerced);
    }
    for col in &schema.columns {
        if let Some(check_sql) = &col.check_expr {
            if !eval_check_3vl(check_sql, schema, row_map)? {
                return Err(OxidbError::ConstraintViolation(format!(
                    "CHECK constraint failed on {table}.{}: ({check_sql})",
                    col.name
                )));
            }
        }
    }
    Ok(())
}

/// Validate one row's types, `NOT NULL`, `CHECK` constraints, and `FOREIGN KEY`s.
pub(crate) fn validate_row_constraints<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
>(
    executor: &super::super::QueryExecutor<S>,
    table: &str,
    schema: &Schema,
    row_map: &mut HashMap<Vec<u8>, DataType>,
    exclude_key: Option<&[u8]>,
) -> Result<(), OxidbError> {
    validate_row_values(table, schema, row_map)?;
    // 2. Table-level CHECK + PRIMARY KEY NOT NULL + UNIQUE + FOREIGN KEY
    // INSERT already probes the encoded primary key. UPDATE must still
    // check uniqueness when the key changes.
    let check = |col: &crate::core::types::schema::ColumnDef| {
        col.is_unique && (!col.is_primary_key || exclude_key.is_some())
    };
    let existing = if schema.columns.iter().any(check)
        || schema.constraints.iter().any(|c| matches!(c, TableConstraint::Unique { .. }))
    {
        scan_table_maps(executor, table)?
    } else {
        Vec::new()
    };
    for col in &schema.columns {
        if check(col) {
            let val = row_map.get(col.name.as_bytes()).cloned().unwrap_or(DataType::Null);
            if !matches!(val, DataType::Null) {
                for (k, r) in &existing {
                    if exclude_key.is_some_and(|ek| ek == k.as_slice()) {
                        continue;
                    }
                    if r.get(col.name.as_bytes()) == Some(&val) {
                        return Err(OxidbError::ConstraintViolation(format!(
                            "UNIQUE constraint failed on {table}.{}",
                            col.name
                        )));
                    }
                }
            }
        }
    }
    for constraint in &schema.constraints {
        match constraint {
            TableConstraint::PrimaryKey(cols) => {
                for c in cols {
                    let val = row_map.get(c.as_bytes()).unwrap_or(&DataType::Null);
                    if matches!(val, DataType::Null) {
                        return Err(OxidbError::ConstraintViolation(format!(
                            "PRIMARY KEY column {table}.{c} cannot be NULL"
                        )));
                    }
                }
            }
            TableConstraint::Unique { name, columns } => {
                let vals: Vec<DataType> = columns
                    .iter()
                    .map(|c| row_map.get(c.as_bytes()).cloned().unwrap_or(DataType::Null))
                    .collect();
                // SQL standard: any NULL makes the tuple distinct from all others.
                if vals.iter().any(|v| matches!(v, DataType::Null)) {
                    continue;
                }
                for (k, r) in &existing {
                    if exclude_key.is_some_and(|ek| ek == k.as_slice()) {
                        continue;
                    }
                    let same =
                        columns.iter().zip(&vals).all(|(c, v)| r.get(c.as_bytes()) == Some(v));
                    if same {
                        let label = name.as_deref().unwrap_or("unique");
                        return Err(OxidbError::ConstraintViolation(format!(
                            "UNIQUE constraint '{label}' failed on {table}"
                        )));
                    }
                }
            }
            TableConstraint::Check { name, expr_sql } => {
                if !eval_check_3vl(expr_sql, schema, row_map)? {
                    let label = name.as_deref().unwrap_or("check");
                    return Err(OxidbError::ConstraintViolation(format!(
                        "CHECK constraint '{label}' failed on {table}: ({expr_sql})"
                    )));
                }
            }
            TableConstraint::ForeignKey(fk) if fk.initially_deferred => {
                executor.deferred_check.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            TableConstraint::ForeignKey(fk) => {
                check_fk_parent_exists(executor, table, fk, row_map)?;
            }
        }
    }
    Ok(())
}

fn check_fk_parent_exists<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
    child_table: &str,
    fk: &ForeignKeySpec,
    row_map: &HashMap<Vec<u8>, DataType>,
) -> Result<(), OxidbError> {
    let vals: Vec<DataType> = fk
        .columns
        .iter()
        .map(|c| row_map.get(c.as_bytes()).cloned().unwrap_or(DataType::Null))
        .collect();
    // MATCH SIMPLE: any NULL FK column skips referential check.
    if vals.iter().any(|v| matches!(v, DataType::Null)) {
        return Ok(());
    }
    let parent_rows = scan_table_maps(executor, &fk.ref_table)?;
    let found = parent_rows.iter().any(|(_, prow)| {
        fk.ref_columns.iter().zip(&vals).all(|(pcol, v)| prow.get(pcol.as_bytes()) == Some(v))
    });
    if !found {
        return Err(OxidbError::ConstraintViolation(format!(
            "FOREIGN KEY violation on {child_table} -> {}: referenced key not found",
            fk.ref_table
        )));
    }
    Ok(())
}

pub(super) type StoredRow = (Vec<u8>, HashMap<Vec<u8>, DataType>);

/// Visit only borrowed bytes when the backend offers them. A caller keeps
/// only the keys and decoded fields it actually needs.
pub(super) fn visit_visible<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
    mut collect: impl FnMut(&[u8], &[u8]) -> Result<(), OxidbError>,
) -> Result<(), OxidbError> {
    let committed: HashSet<u64> =
        executor.transaction_manager.committed_tx_ids().iter().map(|id| id.0).collect();
    let snap = executor.transaction_manager.current_active_transaction_id().map_or(0, |id| id.0);
    let store =
        executor.store.read().map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?;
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
    Ok(())
}

/// Scan all visible row keys + maps belonging to `table`.
pub(crate) fn scan_table_maps<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
    table: &str,
) -> Result<Vec<StoredRow>, OxidbError> {
    scan_table_maps_with(executor, table, |_| {})
}

/// Observe disjoint metadata keys in the same transaction-visible scan as rows.
pub(super) fn scan_table_maps_with<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
    table: &str,
    mut observe_metadata: impl FnMut(&[u8]),
) -> Result<Vec<StoredRow>, OxidbError> {
    let Some(schema) = executor.get_table_schema(table)? else {
        return Err(OxidbError::TableNotFound(table.to_owned()));
    };
    let mut schemas = BTreeMap::new();
    schemas.insert(table.to_owned(), (*schema).clone());
    let mut out = Vec::new();
    visit_visible(executor, |key, bytes| {
        if key.starts_with(b"sys:") {
            observe_metadata(key);
        } else if !key.starts_with(b"schema:") && match_row_table(key, &schemas).is_some() {
            out.push((key.to_vec(), decode_row_map(bytes)?));
        }
        Ok(())
    })?;
    Ok(out)
}

/// List all `(table_name, Schema)` pairs visible in the current snapshot.
pub(super) fn list_all_schemas<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
) -> Result<BTreeMap<String, Schema>, OxidbError> {
    let mut schemas = BTreeMap::new();
    visit_visible(executor, |key, bytes| {
        if let Some(rest) = key.strip_prefix(b"schema:") {
            let name = std::str::from_utf8(rest)
                .map_err(|_| OxidbError::Storage("Invalid schema key".into()))?;
            let schema: Schema = serde_json::from_slice(bytes).map_err(OxidbError::Json)?;
            schemas.insert(name.to_owned(), schema);
        }
        Ok(())
    })?;
    Ok(schemas)
}

/// Re-read visible constraints and rows after any savepoint compensation.
/// A released or rolled-back statement never leaves a stale pending row.
pub(crate) fn check_deferred<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
) -> Result<(), OxidbError> {
    for (table, schema) in list_all_schemas(executor)? {
        for constraint in schema.constraints {
            let TableConstraint::ForeignKey(fk) = constraint else { continue };
            if !fk.initially_deferred {
                continue;
            }
            let mut parents = HashSet::new();
            for (_, mut row) in scan_table_maps(executor, &fk.ref_table)? {
                let key: Vec<_> = fk
                    .ref_columns
                    .iter()
                    .map(|c| row.remove(c.as_bytes()).unwrap_or(DataType::Null))
                    .collect();
                parents.insert(key);
            }
            for (_, mut row) in scan_table_maps(executor, &table)? {
                let key: Vec<_> = fk
                    .columns
                    .iter()
                    .map(|c| row.remove(c.as_bytes()).unwrap_or(DataType::Null))
                    .collect();
                if !key.contains(&DataType::Null) && !parents.contains(&key) {
                    return Err(OxidbError::ConstraintViolation(format!(
                        "Deferred FOREIGN KEY violation on {table}"
                    )));
                }
            }
        }
    }
    Ok(())
}
