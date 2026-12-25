//! Savepoints (`SAVEPOINT`, `RELEASE`, `ROLLBACK TO`) and PostgreSQL `25P02`
//! aborted-transaction state using compensating writes under the active tx ID
//! (zero WAL format changes).

use super::relational::lexer::{tokenize, Tok};
use super::{ExecutionResult, QueryExecutor};
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::transaction::Transaction;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Captured uncommitted visible snapshot for one savepoint.
#[derive(Debug, Clone)]
pub(crate) struct SavepointState {
    pub(super) name: String,
    pub(super) snapshot: BTreeMap<Vec<u8>, Vec<u8>>,
    pub(super) auto_increment: HashMap<String, i64>,
}

/// Construct the canonical PostgreSQL `25P02` error.
pub(crate) fn aborted_tx_error() -> OxidbError {
    OxidbError::TransactionAborted {
        sqlstate: "25P02",
        message: "current transaction is aborted, commands ignored until end of transaction block"
            .into(),
    }
}

/// Mark the active explicit transaction aborted if `aborted_tx_mode` is enabled.
pub(crate) fn mark_aborted_on_error<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
    T,
>(
    executor: &mut QueryExecutor<S>,
    result: &Result<T, OxidbError>,
) {
    if result.is_err()
        && executor.aborted_tx_mode
        && executor.transaction_manager.current_active_transaction_id().is_some_and(|id| id.0 != 0)
    {
        executor.tx_aborted = true;
    }
}

enum TxControl {
    Savepoint(String),
    Release(String),
    RollbackTo(String),
    PlainRollback,
}

fn parse_tx_control(sql: &str) -> Result<Option<TxControl>, OxidbError> {
    let Ok(tokens) = tokenize(sql) else {
        return Ok(None);
    };
    if tokens.is_empty() {
        return Ok(None);
    }
    let ident = |idx: usize| -> Result<String, OxidbError> {
        match tokens.get(idx).map(|l| &l.tok) {
            Some(Tok::Word(s) | Tok::QuotedIdent(s)) => Ok(s.clone()),
            _ => Err(OxidbError::SqlParsing("Expected savepoint name".into())),
        }
    };
    if tokens[0].is_kw("SAVEPOINT") {
        let name = ident(1)?;
        return Ok(Some(TxControl::Savepoint(name)));
    }
    if tokens[0].is_kw("RELEASE") {
        let idx = if tokens.get(1).is_some_and(|l| l.is_kw("SAVEPOINT")) { 2 } else { 1 };
        let name = ident(idx)?;
        return Ok(Some(TxControl::Release(name)));
    }
    if tokens[0].is_kw("ROLLBACK") || tokens[0].is_kw("ABORT") {
        let mut idx = 1usize;
        if tokens.get(idx).is_some_and(|l| l.is_kw("WORK") || l.is_kw("TRANSACTION")) {
            idx += 1;
        }
        if tokens.get(idx).is_some_and(|l| l.is_kw("TO")) {
            idx += 1;
            if tokens.get(idx).is_some_and(|l| l.is_kw("SAVEPOINT")) {
                idx += 1;
            }
            let name = ident(idx)?;
            return Ok(Some(TxControl::RollbackTo(name)));
        }
        return Ok(Some(TxControl::PlainRollback));
    }
    Ok(None)
}

/// Intercept savepoint statements and enforce `25P02` aborted-transaction blocking.
///
/// Returns `Ok(None)` when the SQL should proceed to the normal execution path.
pub(crate) fn try_execute_tx_control<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    sql: &str,
) -> Result<Option<ExecutionResult>, OxidbError> {
    let ctrl = parse_tx_control(sql)?;
    if executor.tx_aborted {
        match ctrl {
            Some(TxControl::PlainRollback) => return Ok(None),
            Some(TxControl::RollbackTo(name)) => {
                rollback_to_savepoint(executor, &name)?;
                return Ok(Some(ExecutionResult::Success));
            }
            _ => return Err(aborted_tx_error()),
        }
    }
    let Some(ctrl) = ctrl else {
        return Ok(None);
    };
    match ctrl {
        TxControl::PlainRollback => Ok(None),
        TxControl::Savepoint(name) => {
            create_savepoint(executor, name)?;
            Ok(Some(ExecutionResult::Success))
        }
        TxControl::Release(name) => {
            release_savepoint(executor, &name)?;
            Ok(Some(ExecutionResult::Success))
        }
        TxControl::RollbackTo(name) => {
            rollback_to_savepoint(executor, &name)?;
            Ok(Some(ExecutionResult::Success))
        }
    }
}

fn active_explicit_tx<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &QueryExecutor<S>,
) -> Result<(Transaction, HashSet<u64>), OxidbError> {
    let tx = executor
        .transaction_manager
        .get_active_transaction()
        .filter(|t| t.id.0 != 0)
        .map(Transaction::clone_for_store)
        .ok_or_else(|| {
            OxidbError::Transaction(
                "SAVEPOINT commands can only be used in an active transaction block".into(),
            )
        })?;
    let committed: HashSet<u64> = executor
        .transaction_manager
        .get_committed_tx_ids_snapshot()
        .into_iter()
        .map(|id| id.0)
        .collect();
    Ok((tx, committed))
}

fn create_savepoint<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    name: String,
) -> Result<(), OxidbError> {
    let (tx, committed) = active_explicit_tx(executor)?;
    let raw = executor
        .store
        .read()
        .map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?
        .scan_visible(tx.id.0, &committed)?;
    let snapshot: BTreeMap<Vec<u8>, Vec<u8>> = raw.into_iter().collect();
    let auto_increment = executor.auto_increment_state.clone();
    executor.savepoints.push(SavepointState { name, snapshot, auto_increment });
    Ok(())
}

fn release_savepoint<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    name: &str,
) -> Result<(), OxidbError> {
    let _ = active_explicit_tx(executor)?;
    let Some(pos) = executor.savepoints.iter().rposition(|sp| sp.name.eq_ignore_ascii_case(name))
    else {
        return Err(OxidbError::Transaction(format!("Savepoint '{name}' does not exist")));
    };
    executor.savepoints.truncate(pos);
    Ok(())
}

fn rollback_to_savepoint<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    name: &str,
) -> Result<(), OxidbError> {
    let (tx, committed) = active_explicit_tx(executor)?;
    let Some(pos) = executor.savepoints.iter().rposition(|sp| sp.name.eq_ignore_ascii_case(name))
    else {
        return Err(OxidbError::Transaction(format!("Savepoint '{name}' does not exist")));
    };
    let target = executor.savepoints[pos].clone();
    let current: BTreeMap<Vec<u8>, Vec<u8>> = executor
        .store
        .read()
        .map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?
        .scan_visible(tx.id.0, &committed)?
        .into_iter()
        .collect();
    // Compensating puts/deletes under the same active tx ID keep physical WAL
    // recovery 100% consistent without altering WAL record formats.
    for key in current.keys() {
        if !target.snapshot.contains_key(key) {
            let lsn = executor.log_manager.allocate_physical::<false>()?;
            executor
                .store
                .write()
                .map_err(|e| OxidbError::LockTimeout(format!("store write: {e}")))?
                .delete(key, &tx, lsn, &committed)?;
        }
    }
    for (key, val) in &target.snapshot {
        if current.get(key) != Some(val) {
            let lsn = executor.log_manager.allocate_physical::<false>()?;
            executor
                .store
                .write()
                .map_err(|e| OxidbError::LockTimeout(format!("store write: {e}")))?
                .put(key.clone(), val.clone(), &tx, lsn)?;
        }
    }
    executor.auto_increment_state = target.auto_increment;
    executor.savepoints.truncate(pos + 1); // Keep target savepoint per SQL standard
    executor.tx_aborted = false;
    Ok(())
}
