//! Entrypoint dispatching DDL (`CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`,
//! `CREATE/DROP INDEX`) and constrained `INSERT` for `v4` and legacy profiles.

use super::alter_table::exec_alter_table;
use super::ddl_ops::{exec_create_table, exec_drop_table};
use super::ddl_parser::{parse_ddl, DdlStmt};
use super::dml_hooks::try_parity_insert;
use super::indexes::{create_secondary_index, drop_secondary_index};
use crate::core::common::types::{TransactionId, Value};
use crate::core::common::OxidbError;
use crate::core::query::executor::{ExecutionResult, QueryExecutor};
use crate::core::storage::engine::traits::KeyValueStore;

/// Attempt to execute DDL or constraint-aware INSERT for `v4` or legacy connections.
///
/// Returns `Ok(None)` for `v1`/`v2`/`v3` profiles or statements handled by existing paths.
pub(crate) fn try_execute_ddl_or_constrained<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
>(
    executor: &mut QueryExecutor<S>,
    sql: &str,
    params: &[Value],
) -> Result<Option<ExecutionResult>, OxidbError> {
    if !executor.sql_parity_profile {
        return Ok(None);
    }
    let upper = sql.trim_start().to_ascii_uppercase();
    if upper.starts_with("INSERT") {
        return run_with_auto_tx(executor, |exec| try_parity_insert(exec, sql, params));
    }
    if !(upper.starts_with("CREATE") || upper.starts_with("DROP") || upper.starts_with("ALTER")) {
        return Ok(None);
    }
    let Some(stmt) = parse_ddl(sql)? else {
        return Ok(None);
    };
    if !executor.decimal_profile {
        if let DdlStmt::CreateTable { ref columns, .. } = stmt {
            if columns
                .iter()
                .any(|c| matches!(c.data_type, crate::core::common::types::ColumnType::Decimal(_)))
            {
                return Err(OxidbError::NotImplemented {
                    feature: "DECIMAL(p,s) requires explicit leased v2/v4 profile".into(),
                });
            }
        }
    }
    run_with_auto_tx(executor, |exec| {
        match stmt {
            DdlStmt::CreateTable { name, if_not_exists, columns, constraints } => {
                exec_create_table(exec, name, if_not_exists, columns, constraints)?;
            }
            DdlStmt::DropTable { name, if_exists, cascade } => {
                exec_drop_table(exec, &name, if_exists, cascade)?;
            }
            DdlStmt::AlterTable { name, action } => {
                exec_alter_table(exec, &name, action)?;
            }
            DdlStmt::CreateIndex { meta, if_not_exists } => {
                create_secondary_index(exec, meta, if_not_exists)?;
            }
            DdlStmt::DropIndex { name, if_exists } => {
                drop_secondary_index(exec, &name, if_exists)?;
            }
        }
        Ok(Some(ExecutionResult::Success))
    })
}

fn run_with_auto_tx<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static, T>(
    executor: &mut QueryExecutor<S>,
    f: impl FnOnce(&mut QueryExecutor<S>) -> Result<Option<T>, OxidbError>,
) -> Result<Option<T>, OxidbError> {
    let needs_tx = executor.transaction_manager.current_active_transaction_id().is_none();
    if needs_tx {
        if executor.physical_authority {
            executor.transaction_manager.begin_physical()?;
        } else {
            executor.transaction_manager.begin_transaction_with_id(TransactionId(0))?;
        }
    }
    let res = f(executor);
    if needs_tx {
        match &res {
            Ok(Some(_)) => {
                let _ = executor.handle_commit_transaction()?;
            }
            _ => {
                let _ = executor.handle_rollback_transaction()?;
            }
        }
    }
    res
}
