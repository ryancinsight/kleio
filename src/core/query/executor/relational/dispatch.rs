//! Entrypoint hooking the extended relational engine into `Connection` for
//! legacy and `v4` parity profiles while leaving `v1`/`v2`/`v3` isolated.

use super::engine::execute_query;
use super::expr_parser::Cursor;
use super::lexer::{tokenize, Tok};
use super::select_parser::should_route_to_relational;
use crate::core::common::types::Value;
use crate::core::common::OxidbError;
use crate::core::query::executor::{ExecutionResult, QueryExecutor, ValueConverter};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;
use std::collections::HashMap;

/// Attempt to execute `sql` via the extended relational engine.
///
/// Returns `Ok(None)` if the profile is `v1`/`v2`/`v3` or if `sql` is a simple
/// statement handled by the existing executor path.
pub(crate) fn try_execute_extended_select<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
>(
    executor: &QueryExecutor<S>,
    sql: &str,
    params: &[Value],
) -> Result<Option<ExecutionResult>, OxidbError> {
    if executor.physical_authority && !executor.sql_parity_profile {
        return Ok(None);
    }
    let trimmed = sql.trim();
    let tokens = match tokenize(trimmed) {
        Ok(t) => t,
        Err(_) => return Ok(None),
    };
    if !executor.sql_parity_profile && !should_route_to_relational(&tokens) {
        return Ok(None);
    }
    if executor.sql_parity_profile
        && !tokens.first().is_some_and(|l| l.is_kw("SELECT") || l.is_kw("WITH"))
    {
        return Ok(None);
    }
    let mut cursor = Cursor::new(&tokens);
    let query = cursor.parse_query()?;
    // Allow optional trailing semicolon.
    let _ = cursor.eat_tok(&Tok::Semicolon);
    if cursor.pos != tokens.len() {
        return Err(OxidbError::SqlParsing("Unexpected trailing tokens in SELECT query".into()));
    }
    let dt_params: Vec<DataType> =
        params.iter().map(ValueConverter::convert_value_to_datatype).collect();
    let table = execute_query(executor, &query, &dt_params, &HashMap::new())?;
    let columns = table.column_names();
    let rows = table.rows.into_iter().map(super::ast::EvalRow::into_boxed).collect();
    Ok(Some(ExecutionResult::Query { columns, rows }))
}
