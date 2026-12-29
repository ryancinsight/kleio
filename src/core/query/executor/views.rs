//! Durable SQL views (`CREATE [OR REPLACE] VIEW`, `DROP VIEW`) under `sys:view:`
//! and read-only `INFORMATION_SCHEMA` virtual tables (`TABLES`, `COLUMNS`, `VIEWS`).

use super::constraints::{delete_raw_key, put_raw_key};
use super::relational::ast::{EvalRow, ExtQuery};
use super::relational::eval::ColInfo;
use super::relational::expr_parser::Cursor;
use super::relational::lexer::{tokenize, Lexeme, Tok};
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) materialized: Option<Vec<Box<[DataType]>>>,
}

fn view_key(name: &str) -> Vec<u8> {
    format!("sys:view:{}", name.to_ascii_lowercase()).into_bytes()
}

/// Execute `CREATE [OR REPLACE] VIEW` or `DROP VIEW` for legacy and `v4` profiles.
/// Leaves `v1`/`v2`/`v3` strictly isolated.
pub(crate) fn try_execute_view_ddl<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    tokens: &[Lexeme],
) -> Result<Option<ExecutionResult>, OxidbError> {
    let mut cursor = Cursor::new(tokens);
    let create = cursor.eat_kw("CREATE");
    let drop_view = !create && cursor.eat_kw("DROP");
    let refresh = !create && !drop_view && cursor.eat_kw("REFRESH");
    if !create && !drop_view && !refresh {
        return Ok(None);
    }
    let replace = create && cursor.eat_kw("OR");
    if replace {
        cursor.expect_kw("REPLACE")?;
    }
    let materialized = cursor.eat_kw("MATERIALIZED");
    if !cursor.eat_kw("VIEW") {
        return Ok(None);
    }
    if (refresh && !materialized) || (materialized && replace) {
        return Err(OxidbError::SqlParsing("Invalid materialized view operation".into()));
    }
    let optional = !refresh && cursor.eat_kw("IF");
    if optional {
        if create {
            cursor.expect_kw("NOT")?;
        }
        cursor.expect_kw("EXISTS")?;
    }
    let name = cursor.expect_ident()?;
    if executor.temporary.contains(&name) {
        return Err(OxidbError::AlreadyExists { name });
    }
    let key = view_key(&name);
    let existing = executor.get(&key)?;
    if let Some(bytes) = &existing {
        let old: ViewMeta = serde_json::from_slice(bytes).map_err(OxidbError::Json)?;
        if old.materialized.is_some() != materialized {
            return Err(OxidbError::SqlParsing("Wrong view kind".into()));
        }
    }
    if !create {
        cursor.finish()?;
        let Some(bytes) = existing else {
            if optional {
                return Ok(Some(ExecutionResult::Success));
            }
            return Err(OxidbError::TableNotFound(name));
        };
        if drop_view {
            run_catalog_write(executor, |exec| delete_raw_key(exec, &key))?;
        } else {
            let meta: ViewMeta = serde_json::from_slice(&bytes).map_err(OxidbError::Json)?;
            let sql = tokenize(&meta.query_sql)?;
            let mut parser = Cursor::new(&sql);
            let query = parser.parse_query()?;
            parser.finish()?;
            store_view(executor, key, meta, &query, true)?;
        }
        return Ok(Some(ExecutionResult::Success));
    }
    let mut columns = Vec::new();
    if cursor.eat_tok(&Tok::LParen) {
        loop {
            columns.push(cursor.expect_ident()?);
            if !cursor.eat_tok(&Tok::Comma) {
                break;
            }
        }
        cursor.expect_tok(&Tok::RParen, "')'")?;
    }
    cursor.expect_kw("AS")?;
    let start = cursor.pos;
    let query = cursor.parse_query()?;
    let end = cursor.pos;
    cursor.finish()?;
    if cursor.saw_question || cursor.saw_dollar {
        return Err(OxidbError::SqlParsing("Views cannot contain parameters".into()));
    }
    if executor.get_table_schema(&name)?.is_some() || (existing.is_some() && !replace) {
        if optional {
            return Ok(Some(ExecutionResult::Success));
        }
        return Err(OxidbError::AlreadyExists { name });
    }
    let query_sql = tokens[start..end]
        .iter()
        .map(|l| super::constraints::tok_to_sql(&l.tok))
        .collect::<Vec<_>>()
        .join(" ");
    let meta = ViewMeta { name, columns, query_sql, materialized: None };
    store_view(executor, key, meta, &query, materialized)?;
    Ok(Some(ExecutionResult::Success))
}

fn store_view<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    key: Vec<u8>,
    mut meta: ViewMeta,
    query: &ExtQuery,
    materialized: bool,
) -> Result<(), OxidbError> {
    run_catalog_write(executor, |exec| {
        if materialized {
            let data = super::relational::execute_query(
                exec,
                query,
                &[],
                &std::collections::HashMap::new(),
            )?;
            if meta.columns.is_empty() {
                meta.columns = data.column_names();
            }
            if meta.columns.len() != data.layout.len() {
                return Err(OxidbError::SqlParsing("View column count mismatch".into()));
            }
            meta.materialized = Some(data.rows.into_iter().map(EvalRow::into_boxed).collect());
        }
        let bytes = serde_json::to_vec(&meta).map_err(OxidbError::Json)?;
        put_raw_key(exec, key, bytes)
    })
}

pub(super) fn run_catalog_write<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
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

fn namespace(name: &str) -> (&str, &str) {
    name.split_once('.').unwrap_or(("public", name))
}

/// Read-only catalog relations backed by the current transaction snapshot.
pub(crate) fn materialize_information_schema(
    table_name: &str,
    schemas: &[(String, Schema)],
    views: &[ViewMeta],
) -> Option<TableData> {
    let lower = table_name.to_ascii_lowercase();
    match lower.as_str() {
        "pg_catalog.pg_tables" => {
            let layout = ["schemaname", "tablename"]
                .map(|n| ColInfo::new(Some(table_name.into()), n.into()))
                .to_vec();
            let rows = schemas
                .iter()
                .map(|(name, _)| {
                    EvalRow::new(vec![
                        DataType::String(namespace(name).0.into()),
                        DataType::String(namespace(name).1.into()),
                    ])
                })
                .collect();
            Some(TableData { layout, rows })
        }
        "pg_catalog.pg_views" | "pg_catalog.pg_matviews" => {
            let mat = lower.ends_with("pg_matviews");
            let field = if mat { "matviewname" } else { "viewname" };
            let layout = ["schemaname", field, "definition"]
                .map(|n| ColInfo::new(Some(table_name.into()), n.into()))
                .to_vec();
            let rows = views
                .iter()
                .filter(|v| v.materialized.is_some() == mat)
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
        "information_schema.tables" => {
            let layout = vec![
                ColInfo::new(Some(table_name.into()), "table_schema".into()),
                ColInfo::new(Some(table_name.into()), "table_name".into()),
                ColInfo::new(Some(table_name.into()), "table_type".into()),
            ];
            let mut rows = Vec::new();
            for (name, _) in schemas {
                rows.push(EvalRow::new(vec![
                    DataType::String(namespace(name).0.into()),
                    DataType::String(namespace(name).1.into()),
                    DataType::String("BASE TABLE".into()),
                ]));
            }
            for v in views.iter().filter(|v| v.materialized.is_none()) {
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
                ColInfo::new(Some(table_name.into()), "table_schema".into()),
            ];
            let mut rows = Vec::new();
            for (name, schema) in schemas {
                for (pos, col) in schema.columns.iter().enumerate() {
                    rows.push(EvalRow::new(vec![
                        DataType::String(namespace(name).1.into()),
                        DataType::String(col.name.clone()),
                        DataType::Integer(pos as i64 + 1),
                        DataType::String(format!("{:?}", col.data_type).to_ascii_uppercase()),
                        DataType::String(if col.is_nullable { "YES" } else { "NO" }.into()),
                        DataType::String(namespace(name).0.into()),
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
                .filter(|v| v.materialized.is_none())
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
