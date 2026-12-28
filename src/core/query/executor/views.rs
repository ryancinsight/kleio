//! Durable SQL views (`CREATE [OR REPLACE] VIEW`, `DROP VIEW`) under `sys:view:`
//! and read-only `INFORMATION_SCHEMA` virtual tables (`TABLES`, `COLUMNS`, `VIEWS`).

use super::constraints::{delete_raw_key, put_raw_key};
use super::relational::ast::{EvalRow, ExtQuery};
use super::relational::eval::ColInfo;
use super::relational::expr_parser::Cursor;
use super::relational::lexer::{tokenize, Tok};
use super::relational::TableData;
use super::{ExecutionResult, QueryExecutor};
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::{DataType, Schema};
use serde::{Deserialize, Serialize};

pub(crate) const VIEW_PREFIX: &[u8] = b"sys:view:";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ViewMeta {
    pub(crate) name: String,
    pub(crate) columns: Vec<String>,
    pub(crate) query_sql: String,
}

fn view_key(name: &str) -> Vec<u8> {
    format!("sys:view:{}", name.to_ascii_lowercase()).into_bytes()
}

/// Execute `CREATE [OR REPLACE] VIEW` or `DROP VIEW` for legacy and `v4` profiles.
/// Leaves `v1`/`v2`/`v3` strictly isolated.
pub(crate) fn try_execute_view_ddl<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    sql: &str,
) -> Result<Option<ExecutionResult>, OxidbError> {
    if executor.physical_authority && !executor.sql_parity_profile {
        return Ok(None);
    }
    let trimmed = sql.trim().trim_end_matches(';').trim();
    let Ok(tokens) = tokenize(trimmed) else {
        return Ok(None);
    };
    if tokens.is_empty() {
        return Ok(None);
    }
    if tokens[0].is_kw("CREATE") {
        let mut i = 1usize;
        let or_replace = if tokens.get(i).is_some_and(|t| t.is_kw("OR"))
            && tokens.get(i + 1).is_some_and(|t| t.is_kw("REPLACE"))
        {
            i += 2;
            true
        } else {
            false
        };
        if !tokens.get(i).is_some_and(|t| t.is_kw("VIEW")) {
            return Ok(None);
        }
        i += 1;
        let if_not_exists = if tokens.get(i).is_some_and(|t| t.is_kw("IF"))
            && tokens.get(i + 1).is_some_and(|t| t.is_kw("NOT"))
            && tokens.get(i + 2).is_some_and(|t| t.is_kw("EXISTS"))
        {
            i += 3;
            true
        } else {
            false
        };
        let name = match tokens.get(i).map(|t| &t.tok) {
            Some(Tok::Word(s) | Tok::QuotedIdent(s)) => s.clone(),
            _ => return Err(OxidbError::SqlParsing("Expected view name".into())),
        };
        i += 1;
        let mut columns = Vec::new();
        if tokens.get(i).is_some_and(|t| t.tok == Tok::LParen) {
            i += 1;
            loop {
                match tokens.get(i).map(|t| &t.tok) {
                    Some(Tok::Word(s) | Tok::QuotedIdent(s)) => {
                        columns.push(s.clone());
                        i += 1;
                    }
                    _ => return Err(OxidbError::SqlParsing("Expected view column name".into())),
                }
                if tokens.get(i).is_some_and(|t| t.tok == Tok::Comma) {
                    i += 1;
                } else {
                    break;
                }
            }
            if !tokens.get(i).is_some_and(|t| t.tok == Tok::RParen) {
                return Err(OxidbError::SqlParsing("Expected ')' after view column list".into()));
            }
            i += 1;
        }
        if !tokens.get(i).is_some_and(|t| t.is_kw("AS")) {
            return Err(OxidbError::SqlParsing("Expected AS in CREATE VIEW".into()));
        }
        let query_sql = slice_after_as_kw(trimmed)?;
        let query_tokens = tokenize(&query_sql)?;
        let mut cursor = Cursor::new(&query_tokens);
        let _parsed: ExtQuery = cursor.parse_query()?;
        let _ = cursor.eat_tok(&Tok::Semicolon);
        if cursor.pos != query_tokens.len() {
            return Err(OxidbError::SqlParsing("Unexpected trailing tokens in view query".into()));
        }

        let key = view_key(&name);
        if executor.get(&key)?.is_some() && !or_replace {
            if if_not_exists {
                return Ok(Some(ExecutionResult::Success));
            }
            return Err(OxidbError::AlreadyExists { name: format!("View '{name}'") });
        }
        let meta = ViewMeta { name, columns, query_sql };
        let bytes = serde_json::to_vec(&meta).map_err(OxidbError::Json)?;
        run_view_write(executor, |exec| put_raw_key(exec, key, bytes))?;
        return Ok(Some(ExecutionResult::Success));
    }

    if tokens[0].is_kw("DROP") && tokens.get(1).is_some_and(|t| t.is_kw("VIEW")) {
        let mut i = 2usize;
        let if_exists = if tokens.get(i).is_some_and(|t| t.is_kw("IF"))
            && tokens.get(i + 1).is_some_and(|t| t.is_kw("EXISTS"))
        {
            i += 2;
            true
        } else {
            false
        };
        let name = match tokens.get(i).map(|t| &t.tok) {
            Some(Tok::Word(s) | Tok::QuotedIdent(s)) => s.clone(),
            _ => return Err(OxidbError::SqlParsing("Expected view name".into())),
        };
        let key = view_key(&name);
        if executor.get(&key)?.is_none() {
            if if_exists {
                return Ok(Some(ExecutionResult::Success));
            }
            return Err(OxidbError::TableNotFound(format!("View '{name}'")));
        }
        run_view_write(executor, |exec| delete_raw_key(exec, &key))?;
        return Ok(Some(ExecutionResult::Success));
    }
    Ok(None)
}

fn run_view_write<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    op: impl FnOnce(&mut QueryExecutor<S>) -> Result<(), OxidbError>,
) -> Result<(), OxidbError> {
    let needs_tx = executor.physical_authority
        && executor.transaction_manager.current_active_transaction_id().is_none();
    if needs_tx {
        executor.handle_begin_transaction()?;
    }
    match op(executor) {
        Ok(()) => {
            if needs_tx {
                let _ = executor.handle_commit_transaction()?;
            }
            Ok(())
        }
        Err(err) => {
            if needs_tx {
                let _ = executor.handle_rollback_transaction();
            }
            Err(err)
        }
    }
}

fn slice_after_as_kw(sql: &str) -> Result<String, OxidbError> {
    let bytes = sql.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = true;
            i += 1;
            continue;
        }
        if i + 2 <= bytes.len()
            && sql.get(i..i + 2).is_some_and(|s| s.eq_ignore_ascii_case("AS"))
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && (i + 2 == bytes.len() || !bytes[i + 2].is_ascii_alphanumeric())
        {
            return Ok(sql[i + 2..].trim().to_owned());
        }
        i += 1;
    }
    Err(OxidbError::SqlParsing("Expected AS keyword in CREATE VIEW".into()))
}

pub(crate) fn materialize_information_schema(
    table_name: &str,
    schemas: &[(String, Schema)],
    views: &[ViewMeta],
) -> Option<TableData> {
    let lower = table_name.to_ascii_lowercase();
    match lower.as_str() {
        "information_schema.tables" => {
            let layout = vec![
                ColInfo::new(Some(table_name.into()), "table_schema".into()),
                ColInfo::new(Some(table_name.into()), "table_name".into()),
                ColInfo::new(Some(table_name.into()), "table_type".into()),
            ];
            let mut rows = Vec::new();
            for (name, _) in schemas {
                rows.push(EvalRow::new(vec![
                    DataType::String("public".into()),
                    DataType::String(name.clone()),
                    DataType::String("BASE TABLE".into()),
                ]));
            }
            for v in views {
                rows.push(EvalRow::new(vec![
                    DataType::String("public".into()),
                    DataType::String(v.name.clone()),
                    DataType::String("VIEW".into()),
                ]));
            }
            Some(TableData { layout, rows })
        }
        "information_schema.columns" => {
            let layout = vec![
                ColInfo::new(Some(table_name.into()), "table_name".into()),
                ColInfo::new(Some(table_name.into()), "column_name".into()),
                ColInfo::new(Some(table_name.into()), "ordinal_position".into()),
                ColInfo::new(Some(table_name.into()), "data_type".into()),
                ColInfo::new(Some(table_name.into()), "is_nullable".into()),
            ];
            let mut rows = Vec::new();
            for (name, schema) in schemas {
                for (pos, col) in schema.columns.iter().enumerate() {
                    rows.push(EvalRow::new(vec![
                        DataType::String(name.clone()),
                        DataType::String(col.name.clone()),
                        DataType::Integer(pos as i64 + 1),
                        DataType::String(format!("{:?}", col.data_type).to_ascii_uppercase()),
                        DataType::String(if col.is_nullable { "YES" } else { "NO" }.into()),
                    ]));
                }
            }
            Some(TableData { layout, rows })
        }
        "information_schema.views" => {
            let layout = vec![
                ColInfo::new(Some(table_name.into()), "table_schema".into()),
                ColInfo::new(Some(table_name.into()), "table_name".into()),
                ColInfo::new(Some(table_name.into()), "view_definition".into()),
            ];
            let rows = views
                .iter()
                .map(|v| {
                    EvalRow::new(vec![
                        DataType::String("public".into()),
                        DataType::String(v.name.clone()),
                        DataType::String(v.query_sql.clone()),
                    ])
                })
                .collect();
            Some(TableData { layout, rows })
        }
        _ => None,
    }
}
