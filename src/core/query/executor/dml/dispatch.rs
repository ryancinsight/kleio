//! Entrypoint dispatching extended DML statements (`INSERT ... SELECT`,
//! `ON CONFLICT`, `ON DUPLICATE KEY`, `RETURNING`, `TRUNCATE`, general
//! `UPDATE`/`DELETE`, and `$n` parameters) while isolating `v1`/`v2`/`v3`.

use super::insert::exec_insert;
use super::mutate::{exec_delete, exec_truncate, exec_update};
use super::parser::{has_extended_dml_features, parse_dml, DmlStmt};
use crate::core::common::types::{TransactionId, Value};
use crate::core::common::OxidbError;
use crate::core::query::executor::{ExecutionResult, QueryExecutor, ValueConverter};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;

/// Attempt to execute an extended DML statement on `v4` or legacy connections.
///
/// Returns `Ok(None)` for `v1`/`v2`/`v3` profiles or statements handled by
/// existing narrow executors.
pub(crate) fn try_execute_extended_dml<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
>(
    executor: &mut QueryExecutor<S>,
    sql: &str,
    params: &[Value],
) -> Result<Option<ExecutionResult>, OxidbError> {
    if executor.physical_authority && !executor.sql_parity_profile {
        return Ok(None);
    }
    let trimmed = sql.trim_start();
    let upper_prefix = trimmed.get(..8).unwrap_or(trimmed).to_ascii_uppercase();
    let is_dml = upper_prefix.starts_with("INSERT")
        || upper_prefix.starts_with("UPDATE")
        || upper_prefix.starts_with("DELETE")
        || upper_prefix.starts_with("TRUNCATE");
    if !is_dml {
        return Ok(None);
    }
    // On legacy, preserve existing witness tests for plain INSERT/UPDATE/DELETE.
    // On v4, handle all UPDATE/DELETE/TRUNCATE plus extended INSERTs.
    let force_v4 = executor.sql_parity_profile
        && (upper_prefix.starts_with("UPDATE")
            || upper_prefix.starts_with("DELETE")
            || upper_prefix.starts_with("TRUNCATE"));
    if !force_v4 && !has_extended_dml_features(sql) {
        return Ok(None);
    }
    let Some(stmt) = parse_dml(sql)? else {
        return Ok(None);
    };
    let dt_params: Vec<DataType> =
        params.iter().map(ValueConverter::convert_value_to_datatype).collect();
    let needs_tx = executor.transaction_manager.current_active_transaction_id().is_none();
    if needs_tx {
        if executor.physical_authority {
            executor.transaction_manager.begin_physical()?;
        } else {
            executor.transaction_manager.begin_transaction_with_id(TransactionId(0))?;
        }
    }
    let res = match stmt {
        DmlStmt::Insert(ins) => exec_insert(executor, ins, &dt_params),
        DmlStmt::Update(upd) => exec_update(executor, upd, &dt_params),
        DmlStmt::Delete(del) => exec_delete(executor, del, &dt_params),
        DmlStmt::Truncate { table, restart_identity } => {
            exec_truncate(executor, &table, restart_identity)
        }
    };
    if needs_tx {
        if res.is_ok() {
            let _ = executor.handle_commit_transaction()?;
        } else {
            let _ = executor.handle_rollback_transaction()?;
        }
    }
    res.map(Some)
}
