//! Extended `INSERT` execution: `INSERT ... SELECT`, `ON CONFLICT`,
//! `ON DUPLICATE KEY UPDATE`, `RETURNING`, sequences, defaults, and constraints.

use super::super::constraints::indexes::{
    check_unique_with_indexes, insert_with_indexes, table_indexes,
};
use super::super::constraints::{
    check_unique_secondary_indexes, delete_raw_key, encode_row_key, encode_row_map,
    enforce_fk_on_update, eval_default_expr, next_seq, observe_seq, put_raw_key, scan_table_maps,
    update_row_in_table_indexes, validate_row_constraints,
};
use super::super::relational::ast::ScalarExpr;
use super::super::relational::eval::{eval_expr, eval_predicate, ColInfo, EvalCtx};
use super::super::relational::execute_query;
use super::mutate::project_returning;
use super::parser::{ConflictAction, InsertSource, InsertStmt, ValueSlot};
use crate::core::common::OxidbError;
use crate::core::query::executor::{ExecutionResult, QueryExecutor};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::constraints::{SequenceSpec, TableConstraint};
use crate::core::types::{DataType, Schema};
use std::collections::HashMap;

pub(super) fn exec_insert<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    stmt: InsertStmt,
    params: &[DataType],
) -> Result<ExecutionResult, OxidbError> {
    let projection = if executor.sql_parity_profile {
        super::trigger::load(executor, &stmt.table)?
    } else {
        None
    };
    let rows = materialize_source(executor, &stmt.source, params)?;
    let (result, projected) = insert_rows(executor, &stmt, params, rows, projection.as_ref())?;
    if let Some(mapping) = projection {
        if !projected.is_empty() {
            insert_rows(executor, &mapping.statement(), &[], projected, None)?;
        }
    }
    Ok(result)
}

type InsertResult = (ExecutionResult, Vec<Vec<DataType>>);
fn insert_rows<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    stmt: &InsertStmt,
    params: &[DataType],
    rows_in: Vec<Vec<DataType>>,
    projection: Option<&super::trigger::Projection>,
) -> Result<InsertResult, OxidbError> {
    let schema = executor
        .get_table_schema(&stmt.table)?
        .ok_or_else(|| OxidbError::TableNotFound(stmt.table.clone()))?;
    let indexes = table_indexes(executor, &stmt.table)?;
    let mut projected = Vec::new();
    let mut returned = Vec::new();
    let mut affected = 0usize;

    for (i, row_vals) in rows_in.into_iter().enumerate() {
        let defaults = match &stmt.source {
            InsertSource::Values(batch) => batch.get(i).map_or(&[][..], Vec::as_slice),
            InsertSource::Select(_) => &[],
        };
        let mut candidate = build_candidate_row(
            executor,
            &stmt.table,
            &schema,
            stmt.columns.as_deref(),
            row_vals,
            defaults,
            stmt.overriding_system,
        )?;
        // Check conflict if ON CONFLICT / ON DUPLICATE KEY specified.
        if let Some(conflict) = &stmt.conflict {
            let conflict_hit =
                find_conflict_row(executor, &stmt.table, &schema, &candidate, conflict)?;
            if let Some((old_key, old_row)) = conflict_hit {
                match conflict {
                    ConflictAction::DoNothing { .. } => continue,
                    ConflictAction::DoUpdate {
                        assignments,
                        where_clause,
                        is_mysql_dup_key,
                        ..
                    } => {
                        if let Some(updated) = apply_conflict_update(
                            executor,
                            &stmt.table,
                            &schema,
                            &old_key,
                            &old_row,
                            &candidate,
                            assignments,
                            where_clause.as_ref(),
                            *is_mysql_dup_key,
                            params,
                        )? {
                            affected += 1;
                            if !stmt.returning.is_empty() {
                                returned.push(updated);
                            }
                        }
                        continue;
                    }
                }
            }
        }
        validate_row_constraints(executor, &stmt.table, &schema, &mut candidate, None)?;
        check_unique_with_indexes(executor, &stmt.table, &candidate, None, &indexes)?;
        let key = encode_row_key(&stmt.table, &schema, &candidate)?;
        if executor.get(&key)?.is_some() {
            return Err(OxidbError::ConstraintViolation(format!(
                "Duplicate PRIMARY KEY in '{}'",
                stmt.table
            )));
        }
        put_raw_key(executor, key.clone(), encode_row_map(candidate.clone())?)?;
        insert_with_indexes(executor, &stmt.table, &schema, &key, &candidate, &indexes)?;
        if let Some(mapping) = projection {
            projected.push(mapping.project(&candidate)?);
        }
        affected += 1;
        if !stmt.returning.is_empty() {
            returned.push(candidate);
        }
    }
    let result = if stmt.returning.is_empty() {
        ExecutionResult::Updated { count: affected }
    } else {
        project_returning(&stmt.table, &schema, &returned, &stmt.returning, params)?
    };
    Ok((result, projected))
}

pub(super) fn materialize_source<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &QueryExecutor<S>,
    source: &InsertSource,
    params: &[DataType],
) -> Result<Vec<Vec<DataType>>, OxidbError> {
    match source {
        InsertSource::Values(batch) => {
            let empty = EvalCtx::new(&[], &[], params);
            let mut out = Vec::with_capacity(batch.len());
            for slots in batch {
                let mut row = Vec::with_capacity(slots.len());
                for slot in slots {
                    match slot {
                        ValueSlot::Default => row.push(DataType::Null),
                        ValueSlot::Expr(expr) => {
                            let mut c = 0;
                            row.push(eval_expr(expr, &empty, &mut c)?);
                        }
                    }
                }
                out.push(row);
            }
            Ok(out)
        }
        InsertSource::Select(query) => {
            let table = execute_query(executor, query, params, &HashMap::new())?;
            Ok(table.rows.into_iter().map(|r| r.into_boxed().into_vec()).collect())
        }
    }
}

pub(super) fn build_candidate_row<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    table: &str,
    schema: &Schema,
    col_names: Option<&[String]>,
    vals: Vec<DataType>,
    defaults: &[ValueSlot],
    overriding_system: bool,
) -> Result<HashMap<Vec<u8>, DataType>, OxidbError> {
    let mut row_map = HashMap::with_capacity(schema.columns.len());
    if col_names.map_or(schema.columns.len(), <[String]>::len) != vals.len() {
        return Err(OxidbError::Execution("INSERT column/value count mismatch".into()));
    }
    for (i, v) in vals.into_iter().enumerate() {
        let col = if let Some(names) = col_names {
            let name = &names[i];
            if names[..i].iter().any(|s| s.eq_ignore_ascii_case(name)) {
                return Err(OxidbError::SqlParsing(format!("Repeated column '{name}'")));
            }
            schema.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name)).ok_or_else(|| {
                OxidbError::InvalidInput {
                    message: format!("Unknown column '{name}' in '{table}'"),
                }
            })?
        } else {
            &schema.columns[i]
        };
        if !matches!(defaults.get(i), Some(ValueSlot::Default)) {
            row_map.insert(col.name.as_bytes().to_vec(), v);
        }
    }
    for col in &schema.columns {
        let supplied = row_map.contains_key(col.name.as_bytes());
        let cur = row_map.get(col.name.as_bytes()).cloned().unwrap_or(DataType::Null);
        if let Some(seq) = col.sequence {
            if supplied && !matches!(cur, DataType::Null) {
                if matches!(seq, SequenceSpec::Identity { always: true }) && !overriding_system {
                    return Err(OxidbError::ConstraintViolation(format!(
                        "Cannot insert explicit value into GENERATED ALWAYS column '{table}.{}'",
                        col.name
                    )));
                }
                if let DataType::Integer(v) = cur {
                    observe_seq(executor, table, &col.name, v)?;
                }
            } else {
                let next = next_seq(executor, table, &col.name)?;
                row_map.insert(col.name.as_bytes().to_vec(), DataType::Integer(next));
            }
        } else if col.is_auto_increment && matches!(cur, DataType::Null) {
            let next = next_seq(executor, table, &col.name)?;
            row_map.insert(col.name.as_bytes().to_vec(), DataType::Integer(next));
        } else if !supplied {
            if let Some(def_sql) = &col.default_expr {
                row_map.insert(col.name.as_bytes().to_vec(), eval_default_expr(def_sql)?);
            }
        }
        let raw = row_map.get(col.name.as_bytes()).cloned().unwrap_or(DataType::Null);
        let coerced =
            super::super::parity_types::coerce_and_validate(&col.data_type, raw, table, &col.name)?;
        row_map.insert(col.name.as_bytes().to_vec(), coerced);
    }
    Ok(row_map)
}

type ExistingRow = (Vec<u8>, HashMap<Vec<u8>, DataType>);

fn find_conflict_row<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &QueryExecutor<S>,
    table: &str,
    schema: &Schema,
    candidate: &HashMap<Vec<u8>, DataType>,
    conflict: &ConflictAction,
) -> Result<Option<ExistingRow>, OxidbError> {
    let target_cols = match conflict {
        ConflictAction::DoNothing { target_cols }
        | ConflictAction::DoUpdate { target_cols, .. } => target_cols,
    };
    let existing = scan_table_maps(executor, table)?;
    let matches_cols = |cols: &[String], r: &HashMap<Vec<u8>, DataType>| {
        let cvals: Vec<_> = cols
            .iter()
            .map(|c| candidate.get(c.as_bytes()).cloned().unwrap_or(DataType::Null))
            .collect();
        if cvals.iter().any(|v| matches!(v, DataType::Null)) {
            return false;
        }
        cols.iter().zip(&cvals).all(|(c, v)| r.get(c.as_bytes()) == Some(v))
    };
    if !target_cols.is_empty() {
        return Ok(existing.into_iter().find(|(_, r)| matches_cols(target_cols, r)));
    }
    // Check PK first, then single-column UNIQUE, then table UNIQUE constraints.
    let pk_cols: Vec<String> =
        schema.primary_key_columns().into_iter().map(str::to_owned).collect();
    for (k, r) in &existing {
        if !pk_cols.is_empty() && matches_cols(&pk_cols, r) {
            return Ok(Some((k.clone(), r.clone())));
        }
        for col in schema.columns.iter().filter(|c| c.is_unique) {
            if matches_cols(std::slice::from_ref(&col.name), r) {
                return Ok(Some((k.clone(), r.clone())));
            }
        }
        for c in &schema.constraints {
            if let TableConstraint::Unique { columns, .. } = c {
                if matches_cols(columns, r) {
                    return Ok(Some((k.clone(), r.clone())));
                }
            }
        }
    }
    Ok(None)
}

#[expect(clippy::too_many_arguments)]
fn apply_conflict_update<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    table: &str,
    schema: &Schema,
    old_key: &[u8],
    old_row: &HashMap<Vec<u8>, DataType>,
    excluded: &HashMap<Vec<u8>, DataType>,
    assignments: &[(String, ScalarExpr)],
    where_clause: Option<&ScalarExpr>,
    is_mysql_dup_key: bool,
    params: &[DataType],
) -> Result<Option<HashMap<Vec<u8>, DataType>>, OxidbError> {
    // Expose both current row columns (qualified by table) and EXCLUDED.* columns.
    let mut layout = Vec::with_capacity(schema.columns.len() * 2);
    let mut row_cells = Vec::with_capacity(schema.columns.len() * 2);
    for col in &schema.columns {
        layout.push(ColInfo::new(Some(table.to_owned()), col.name.clone()));
        row_cells.push(old_row.get(col.name.as_bytes()).cloned().unwrap_or(DataType::Null));
    }
    for col in &schema.columns {
        layout.push(ColInfo::new(Some("EXCLUDED".into()), col.name.clone()));
        row_cells.push(excluded.get(col.name.as_bytes()).cloned().unwrap_or(DataType::Null));
    }
    let ctx = EvalCtx::new(&layout, &row_cells, params);
    if let Some(cond) = where_clause {
        if !eval_predicate(cond, &ctx)? {
            return Ok(None);
        }
    }
    let mut updated = old_row.clone();
    for (col_name, expr) in assignments {
        let rewritten = if is_mysql_dup_key { rewrite_mysql_values(expr) } else { expr.clone() };
        let mut c = 0;
        let val = eval_expr(&rewritten, &ctx, &mut c)?;
        updated.insert(col_name.as_bytes().to_vec(), val);
    }
    enforce_fk_on_update(executor, table, old_row, &updated, 0)?;
    validate_row_constraints(executor, table, schema, &mut updated, Some(old_key))?;
    check_unique_secondary_indexes(executor, table, &updated, Some(old_key))?;
    let new_key = encode_row_key(table, schema, &updated)?;
    if new_key != old_key {
        delete_raw_key(executor, old_key)?;
    }
    put_raw_key(executor, new_key.clone(), encode_row_map(updated.clone())?)?;
    update_row_in_table_indexes(executor, table, old_key, old_row, &new_key, &updated)?;
    Ok(Some(updated))
}

fn rewrite_mysql_values(expr: &ScalarExpr) -> ScalarExpr {
    match expr {
        ScalarExpr::Func { name, args } if name == "VALUES" && args.len() == 1 => {
            if let ScalarExpr::Column { name: col, .. } = &args[0] {
                return ScalarExpr::Column { table: Some("EXCLUDED".into()), name: col.clone() };
            }
            expr.clone()
        }
        other => other.clone(),
    }
}
