//! Parity INSERT/UPDATE/DELETE hooks enforcing `DEFAULT`, `SERIAL`/`IDENTITY`,
//! composite/non-integer PKs, `UNIQUE`, `CHECK`, `FOREIGN KEY`, and secondary indexes.

use super::super::relational::eval::{eval_expr, EvalCtx};
use super::super::relational::expr_parser::Cursor;
use super::super::relational::lexer::{tokenize, Tok};
use super::foreign_key::put_raw_key;
use super::indexes::{check_unique_secondary_indexes, insert_row_into_table_indexes};
use super::row_codec::{encode_row_key, encode_row_map};
use super::sequences::{next_seq, observe_seq};
use super::validate::{eval_default_expr, validate_row_constraints};
use crate::core::common::types::Value;
use crate::core::common::OxidbError;
use crate::core::query::executor::{ExecutionResult, ValueConverter};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::constraints::SequenceSpec;
use crate::core::types::{DataType, Schema};
use std::collections::{HashMap, HashSet};

pub(super) fn schema_needs_parity_insert(schema: &Schema, has_secondary_idx: bool) -> bool {
    has_secondary_idx
        || !schema.constraints.is_empty()
        || schema.columns.iter().any(|c| {
            c.default_expr.is_some()
                || c.check_expr.is_some()
                || c.sequence.is_some()
                || c.is_auto_increment
                || (c.is_unique && !c.is_primary_key)
                || (c.is_primary_key
                    && c.data_type != crate::core::common::types::ColumnType::Integer)
        })
        || schema.columns.iter().filter(|c| c.is_primary_key).count() != 1
}

/// Intercept `INSERT INTO <table> [(cols)] [OVERRIDING SYSTEM VALUE] VALUES (...), ...`
/// when the target table uses parity constraints, sequences, defaults, or composite PKs.
pub(super) fn try_parity_insert<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    sql: &str,
    params: &[Value],
) -> Result<Option<ExecutionResult>, OxidbError> {
    let Ok(tokens) = tokenize(sql) else {
        return Ok(None);
    };
    if tokens.len() < 5 || !tokens[0].is_kw("INSERT") || !tokens[1].is_kw("INTO") {
        return Ok(None);
    }
    let mut pos = 2usize;
    let table = match &tokens[pos].tok {
        Tok::Word(s) | Tok::QuotedIdent(s) => s.clone(),
        _ => return Ok(None),
    };
    pos += 1;
    let Some(schema_arc) = executor.get_table_schema(&table)? else {
        return Ok(None);
    };
    let has_idx = super::indexes::list_indexes(executor)?
        .iter()
        .any(|m| m.table.eq_ignore_ascii_case(&table));
    if !schema_needs_parity_insert(&schema_arc, has_idx) {
        return Ok(None);
    }
    let mut col_names: Option<Vec<String>> = None;
    if tokens.get(pos).is_some_and(|l| l.tok == Tok::LParen) {
        pos += 1;
        let mut names = Vec::new();
        loop {
            match tokens.get(pos).map(|l| &l.tok) {
                Some(Tok::Word(s) | Tok::QuotedIdent(s)) => names.push(s.clone()),
                _ => return Ok(None),
            }
            pos += 1;
            if tokens.get(pos).is_some_and(|l| l.tok == Tok::Comma) {
                pos += 1;
            } else {
                break;
            }
        }
        if !tokens.get(pos).is_some_and(|l| l.tok == Tok::RParen) {
            return Ok(None);
        }
        pos += 1;
        col_names = Some(names);
    }
    let mut overriding_system = false;
    if tokens.get(pos).is_some_and(|l| l.is_kw("OVERRIDING")) {
        overriding_system = true;
        pos += 3; // OVERRIDING SYSTEM VALUE
    }
    if !tokens.get(pos).is_some_and(|l| l.is_kw("VALUES")) {
        return Ok(None);
    }
    pos += 1;
    // Defer ON CONFLICT / ON DUPLICATE KEY / RETURNING to PR 6 DML engine.
    let dt_params: Vec<DataType> =
        params.iter().map(ValueConverter::convert_value_to_datatype).collect();
    let mut cursor = Cursor::new(&tokens[pos..]);
    let mut batch: Vec<Vec<DataType>> = Vec::new();
    loop {
        if !cursor.eat_tok(&Tok::LParen) {
            return Ok(None);
        }
        let mut row_vals = Vec::new();
        let mut empty_defaults = Vec::new();
        loop {
            if cursor.eat_kw("DEFAULT") {
                empty_defaults.push(row_vals.len());
                row_vals.push(DataType::Null);
            } else {
                let expr = cursor.parse_expr()?;
                let ctx = EvalCtx { layout: &[], row: &[], params: &dt_params, agg_values: None };
                let mut c = 0;
                row_vals.push(eval_expr(&expr, &ctx, &mut c)?);
            }
            if !cursor.eat_tok(&Tok::Comma) {
                break;
            }
        }
        cursor.expect_tok(&Tok::RParen, "')'")?;
        let _ = empty_defaults;
        batch.push(row_vals);
        if !cursor.eat_tok(&Tok::Comma) {
            break;
        }
    }
    let _ = cursor.eat_tok(&Tok::Semicolon);
    if cursor.pos != tokens[pos..].len() {
        return Ok(None);
    }
    let count = insert_batch_with_constraints(
        executor,
        &table,
        &schema_arc,
        col_names.as_deref(),
        batch,
        overriding_system,
    )?;
    Ok(Some(ExecutionResult::Updated { count }))
}

fn insert_batch_with_constraints<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
    schema: &Schema,
    col_names: Option<&[String]>,
    batch: Vec<Vec<DataType>>,
    overriding_system: bool,
) -> Result<usize, OxidbError> {
    let mut inserted = 0usize;
    let mut batch_keys: HashSet<Vec<u8>> = HashSet::new();
    for vals in batch {
        let mut row_map: HashMap<Vec<u8>, DataType> = HashMap::new();
        let mut explicit_cols: HashSet<String> = HashSet::new();
        if let Some(names) = col_names {
            if names.len() != vals.len() {
                return Err(OxidbError::Execution("INSERT column/value count mismatch".into()));
            }
            for (n, v) in names.iter().zip(vals) {
                if !schema.columns.iter().any(|c| c.name.eq_ignore_ascii_case(n)) {
                    return Err(OxidbError::InvalidInput {
                        message: format!("Unknown column '{n}' in '{table}'"),
                    });
                }
                explicit_cols.insert(n.to_ascii_lowercase());
                row_map.insert(n.as_bytes().to_vec(), v);
            }
        } else {
            if vals.len() != schema.columns.len() {
                return Err(OxidbError::Execution("INSERT column/value count mismatch".into()));
            }
            for (c, v) in schema.columns.iter().zip(vals) {
                explicit_cols.insert(c.name.to_ascii_lowercase());
                row_map.insert(c.name.as_bytes().to_vec(), v);
            }
        }
        // Apply sequences & defaults
        for col in &schema.columns {
            let supplied = explicit_cols.contains(&col.name.to_ascii_lowercase());
            let cur = row_map.get(col.name.as_bytes()).cloned().unwrap_or(DataType::Null);
            if let Some(seq) = col.sequence {
                if supplied && !matches!(cur, DataType::Null) {
                    if matches!(seq, SequenceSpec::Identity { always: true }) && !overriding_system
                    {
                        return Err(OxidbError::ConstraintViolation(format!(
                            "Cannot insert explicit value into GENERATED ALWAYS AS IDENTITY column '{table}.{}'",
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
            } else if (!supplied || matches!(cur, DataType::Null)) && col.default_expr.is_some() {
                if let Some(def_sql) = &col.default_expr {
                    let val = eval_default_expr(def_sql)?;
                    row_map.insert(col.name.as_bytes().to_vec(), val);
                }
            }
        }
        validate_row_constraints(executor, table, schema, &mut row_map, None)?;
        check_unique_secondary_indexes(executor, table, &row_map, None)?;
        let key = encode_row_key(table, schema, &row_map)?;
        if !batch_keys.insert(key.clone()) || executor.get(&key)?.is_some() {
            return Err(OxidbError::ConstraintViolation(format!(
                "Duplicate PRIMARY KEY in '{table}'"
            )));
        }
        put_raw_key(executor, key.clone(), encode_row_map(row_map.clone())?)?;
        insert_row_into_table_indexes(executor, table, schema, &key, &row_map)?;
        inserted += 1;
    }
    Ok(inserted)
}
