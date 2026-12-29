//! Entrypoint dispatching DDL (`CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`,
//! `CREATE/DROP INDEX`) for `v4` and legacy profiles.

use super::super::relational::lexer::Lexeme;
use super::alter_table::exec_alter_table;
use super::ddl_ops::{exec_create_table, exec_drop_table};
use super::ddl_parser::{parse_ddl, DdlStmt};
use super::indexes::{create_secondary_index, drop_secondary_index};
use crate::core::common::types::TransactionId;
use crate::core::common::OxidbError;
use crate::core::query::executor::{ExecutionResult, QueryExecutor};
use crate::core::storage::engine::traits::KeyValueStore;

/// Attempt to execute DDL for `v4` or legacy connections.
///
/// Returns `Ok(None)` for `v1`/`v2`/`v3` profiles or statements handled by existing paths.
pub(crate) fn try_execute_ddl<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    tokens: &[Lexeme],
) -> Result<Option<ExecutionResult>, OxidbError> {
    if !executor.sql_parity_profile {
        return Ok(None);
    }
    let Some(stmt) = parse_ddl(tokens)? else {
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
    let stmt = match stmt {
        DdlStmt::CreateAs { temporary: true, name, if_not_exists, query } => {
            let data = super::super::relational::execute_query(
                executor,
                &query,
                &[],
                &Default::default(),
            )?;
            let columns = data
                .column_names()
                .into_iter()
                .enumerate()
                .map(|(i, col)| {
                    Ok(crate::core::types::schema::ColumnDef::new(
                        col,
                        super::create_as::infer(&data, i)?,
                        true,
                    ))
                })
                .collect::<Result<Vec<_>, OxidbError>>()?;
            super::super::temporary::create(executor, name, if_not_exists, columns, data.rows)?;
            return Ok(Some(ExecutionResult::Success));
        }
        DdlStmt::CreateTable { temporary: true, name, if_not_exists, columns, constraints } => {
            if !constraints.is_empty() {
                return Err(OxidbError::NotImplemented {
                    feature: "Temporary table constraints".into(),
                });
            }
            super::super::temporary::create(executor, name, if_not_exists, columns, Vec::new())?;
            return Ok(Some(ExecutionResult::Success));
        }
        DdlStmt::DropTable { ref name, .. } if executor.temporary.contains(name) => {
            let depth = super::super::temporary::depth(executor);
            executor.temporary.remove(name, depth);
            return Ok(Some(ExecutionResult::Success));
        }
        stmt => stmt,
    };
    run_with_auto_tx(executor, |exec| {
        match stmt {
            DdlStmt::CreateSchema { name, optional } => {
                if !name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                    || !name.bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    return Err(OxidbError::SqlParsing("Invalid schema identifier".into()));
                }
                let key = format!("sys:namespace:{name}").into_bytes();
                if name.eq_ignore_ascii_case("public") || exec.get(&key)?.is_some() {
                    if !optional {
                        return Err(OxidbError::AlreadyExists { name });
                    }
                } else {
                    super::put_raw_key(exec, key, name.into_bytes())?;
                }
            }
            DdlStmt::CreateAs { name, if_not_exists, query, .. } => {
                super::create_as::create_as(exec, name, if_not_exists, &query)?;
            }
            DdlStmt::CreateTable { name, if_not_exists, columns, constraints, .. } => {
                exec_create_table(exec, name, if_not_exists, columns, constraints)?;
            }
            DdlStmt::DropTable { name, if_exists, cascade } => {
                super::super::dml::trigger::ensure_unbound(exec, &name)?;
                exec_drop_table(exec, &name, if_exists, cascade)?;
            }
            DdlStmt::AlterTable { name, action } => {
                super::super::dml::trigger::ensure_unbound(exec, &name)?;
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
