//! Read-only SQL SELECT execution over a frozen committed KV snapshot
//! (powering concurrent multi-threaded `SnapshotReader`s).

use super::ast::{EvalRow, ExtQuery};
use super::engine::execute_query_on_source;
use super::expr_parser::Cursor;
use super::lexer::{tokenize, Tok};
use super::scan::RowSource;
use crate::core::common::types::Value;
use crate::core::common::OxidbError;
use crate::core::query::executor::{ExecutionResult, ValueConverter};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;
use std::collections::{HashMap, HashSet};

/// Execute a read-only `SELECT` or `WITH` SQL query against a frozen committed
/// transaction ID snapshot without requiring `&QueryExecutor`.
pub(crate) fn execute_select_on_snapshot<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    store: &S,
    committed: &HashSet<u64>,
    sql_parity_profile: bool,
    sql: &str,
    params: &[Value],
) -> Result<ExecutionResult, OxidbError> {
    let tokens = tokenize(sql.trim())?;
    let Some(first) = tokens.first() else {
        return Err(OxidbError::SqlParsing("Empty SQL query".into()));
    };
    if !first.is_kw("SELECT") && !first.is_kw("WITH") {
        return Err(OxidbError::Transaction(
            "SnapshotReader only permits read-only SELECT/WITH queries".into(),
        ));
    }
    let mut cursor = Cursor::new(&tokens);
    let query: ExtQuery = cursor.parse_query()?;
    let _ = cursor.eat_tok(&Tok::Semicolon);
    if cursor.pos != tokens.len() {
        return Err(OxidbError::SqlParsing("Unexpected trailing tokens in SELECT query".into()));
    }
    let source = RowSource {
        store,
        snapshot_id: 0,
        committed,
        index_manager: None,
        sql_parity_profile,
        index_cache_valid: false,
    };
    let dt_params: Vec<DataType> =
        params.iter().map(ValueConverter::convert_value_to_datatype).collect();
    let table = execute_query_on_source(&source, &query, &dt_params, &HashMap::new())?;
    Ok(ExecutionResult::Query {
        columns: table.column_names(),
        rows: table.rows.into_iter().map(EvalRow::into_boxed).collect(),
    })
}
