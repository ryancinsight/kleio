//! General multi-row/non-PK `UPDATE`, `DELETE` (including unfiltered `DELETE`),
//! `TRUNCATE [TABLE]`, and `RETURNING` projection.

use super::super::constraints::{
    check_unique_secondary_indexes, delete_raw_key, drop_table_seqs, encode_row_key,
    encode_row_map, enforce_fk_on_delete, enforce_fk_on_update, put_raw_key, referencing_fks,
    remove_row_from_table_indexes, scan_table_maps, update_row_in_table_indexes,
    validate_row_constraints,
};
use super::super::relational::ast::ScalarExpr;
use super::super::relational::eval::{eval_expr, eval_predicate, ColInfo, EvalCtx};
use super::parser::{DeleteStmt, ReturningItem, UpdateStmt};
use crate::core::common::OxidbError;
use crate::core::query::executor::{ExecutionResult, QueryExecutor};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::{DataType, Schema};
use std::collections::HashMap;

pub(super) fn exec_update<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    stmt: UpdateStmt,
    params: &[DataType],
) -> Result<ExecutionResult, OxidbError> {
    let schema = executor
        .get_table_schema(&stmt.table)?
        .ok_or_else(|| OxidbError::TableNotFound(stmt.table.clone()))?;
    let qualifier = stmt.alias.as_deref().unwrap_or(&stmt.table);
    let layout: Vec<ColInfo> = schema
        .columns
        .iter()
        .map(|c| ColInfo::new(Some(qualifier.to_owned()), c.name.clone()))
        .collect();
    let rows = scan_table_maps(executor, &stmt.table)?;
    let mut returned = Vec::new();
    let mut updated_count = 0usize;

    for (old_key, old_row) in rows {
        let cells: Vec<DataType> = schema
            .columns
            .iter()
            .map(|c| old_row.get(c.name.as_bytes()).cloned().unwrap_or(DataType::Null))
            .collect();
        let ctx = EvalCtx::new(&layout, &cells, params);
        if let Some(cond) = &stmt.where_clause {
            if !eval_predicate(cond, &ctx)? {
                continue;
            }
        }
        let mut new_row = old_row.clone();
        for (col_name, expr) in &stmt.assignments {
            if !schema.columns.iter().any(|c| c.name.eq_ignore_ascii_case(col_name)) {
                return Err(OxidbError::InvalidInput {
                    message: format!("Unknown column '{col_name}' in '{}'", stmt.table),
                });
            }
            let mut c = 0;
            let val = eval_expr(expr, &ctx, &mut c)?;
            new_row.insert(col_name.as_bytes().to_vec(), val);
        }
        enforce_fk_on_update(executor, &stmt.table, &old_row, &new_row, 0)?;
        validate_row_constraints(executor, &stmt.table, &schema, &mut new_row, Some(&old_key))?;
        check_unique_secondary_indexes(executor, &stmt.table, &new_row, Some(&old_key))?;
        let new_key = encode_row_key(&stmt.table, &schema, &new_row)?;
        if new_key != old_key {
            if executor.get(&new_key)?.is_some() {
                return Err(OxidbError::ConstraintViolation("Duplicate primary key".into()));
            }
            delete_raw_key(executor, &old_key)?;
        }
        put_raw_key(executor, new_key.clone(), encode_row_map(new_row.clone())?)?;
        update_row_in_table_indexes(executor, &stmt.table, &old_key, &old_row, &new_key, &new_row)?;
        updated_count += 1;
        if !stmt.returning.is_empty() {
            returned.push(new_row);
        }
    }
    if stmt.returning.is_empty() {
        Ok(ExecutionResult::Updated { count: updated_count })
    } else {
        project_returning(&stmt.table, &schema, &returned, &stmt.returning, params)
    }
}

pub(super) fn exec_delete<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    stmt: DeleteStmt,
    params: &[DataType],
) -> Result<ExecutionResult, OxidbError> {
    let schema = executor
        .get_table_schema(&stmt.table)?
        .ok_or_else(|| OxidbError::TableNotFound(stmt.table.clone()))?;
    let qualifier = stmt.alias.as_deref().unwrap_or(&stmt.table);
    let layout: Vec<ColInfo> = schema
        .columns
        .iter()
        .map(|c| ColInfo::new(Some(qualifier.to_owned()), c.name.clone()))
        .collect();
    let rows = scan_table_maps(executor, &stmt.table)?;
    let mut returned = Vec::new();
    let mut deleted = 0usize;

    for (key, row) in rows {
        let cells: Vec<DataType> = schema
            .columns
            .iter()
            .map(|c| row.get(c.name.as_bytes()).cloned().unwrap_or(DataType::Null))
            .collect();
        let ctx = EvalCtx::new(&layout, &cells, params);
        if let Some(cond) = &stmt.where_clause {
            if !eval_predicate(cond, &ctx)? {
                continue;
            }
        }
        enforce_fk_on_delete(executor, &stmt.table, &row, 0)?;
        delete_raw_key(executor, &key)?;
        remove_row_from_table_indexes(executor, &stmt.table, &key, &row)?;
        deleted += 1;
        if !stmt.returning.is_empty() {
            returned.push(row);
        }
    }
    if stmt.returning.is_empty() {
        Ok(ExecutionResult::Updated { count: deleted })
    } else {
        project_returning(&stmt.table, &schema, &returned, &stmt.returning, params)
    }
}

pub(super) fn exec_truncate<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    table: &str,
    restart_identity: bool,
) -> Result<ExecutionResult, OxidbError> {
    if executor.get_table_schema(table)?.is_none() {
        return Err(OxidbError::TableNotFound(table.to_owned()));
    }
    let refs = referencing_fks(executor, table)?;
    for (child, _) in refs {
        if !scan_table_maps(executor, &child)?.is_empty() {
            return Err(OxidbError::ConstraintViolation(format!(
                "Cannot TRUNCATE '{table}': referenced by non-empty table '{child}'"
            )));
        }
    }
    let rows = scan_table_maps(executor, table)?;
    for (k, r) in &rows {
        delete_raw_key(executor, k)?;
        remove_row_from_table_indexes(executor, table, k, r)?;
    }
    if restart_identity {
        drop_table_seqs(executor, table)?;
    }
    Ok(ExecutionResult::Success)
}

pub(super) fn project_returning(
    table: &str,
    schema: &Schema,
    rows: &[HashMap<Vec<u8>, DataType>],
    items: &[ReturningItem],
    params: &[DataType],
) -> Result<ExecutionResult, OxidbError> {
    let layout: Vec<ColInfo> = schema
        .columns
        .iter()
        .map(|c| ColInfo::new(Some(table.to_owned()), c.name.clone()))
        .collect();
    let mut columns = Vec::new();
    for item in items {
        match item {
            ReturningItem::Wildcard => {
                columns.extend(schema.columns.iter().map(|c| c.name.clone()));
            }
            ReturningItem::Expr { expr, alias } => {
                let name = alias.clone().unwrap_or_else(|| match expr {
                    ScalarExpr::Column { name, .. } => name.clone(),
                    _ => "?column?".into(),
                });
                columns.push(name);
            }
        }
    }
    let mut out_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let row_cells: Vec<DataType> = schema
            .columns
            .iter()
            .map(|c| row.get(c.name.as_bytes()).cloned().unwrap_or(DataType::Null))
            .collect();
        let ctx = EvalCtx::new(&layout, &row_cells, params);
        let mut projected = Vec::with_capacity(columns.len());
        for item in items {
            match item {
                ReturningItem::Wildcard => projected.extend_from_slice(&row_cells),
                ReturningItem::Expr { expr, .. } => {
                    let mut c = 0;
                    projected.push(eval_expr(expr, &ctx, &mut c)?);
                }
            }
        }
        out_rows.push(projected.into_boxed_slice());
    }
    Ok(ExecutionResult::Query { columns, rows: out_rows })
}
