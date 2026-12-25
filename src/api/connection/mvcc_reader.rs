//! Thread-safe concurrent MVCC snapshot reader over a frozen committed view.

use super::Connection;
use crate::api::types::QueryResult;
use crate::core::common::types::Value;
use crate::core::common::OxidbError;
use crate::core::storage::engine::SimpleFileKvStore;
use std::collections::HashSet;
use std::sync::{Arc, RwLock};

/// Read-only MVCC snapshot handle allowing concurrent multi-threaded SQL reads
/// while a writer connection continues executing transactions.
///
/// Holding a `SnapshotReader` defers `VACUUM` reclamation and causes
/// `Connection::checkpoint()` to return `OxidbError::LockConflict` until all
/// cloned handles are dropped.
#[derive(Clone, Debug)]
pub struct SnapshotReader {
    store: Arc<RwLock<SimpleFileKvStore>>,
    committed_tx_ids: Arc<HashSet<u64>>,
    sql_parity_profile: bool,
}

impl Connection {
    /// Capture a frozen committed MVCC snapshot suitable for concurrent reads
    /// across threads (`SnapshotReader: Send + Sync + Clone`).
    pub fn snapshot_reader(&self) -> Result<SnapshotReader, OxidbError> {
        if self.executor.poisoned {
            return Err(OxidbError::Storage("authority outcome uncertain; reopen".into()));
        }
        let committed: HashSet<u64> = self
            .executor
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        Ok(SnapshotReader {
            store: Arc::clone(&self.executor.store),
            committed_tx_ids: Arc::new(committed),
            sql_parity_profile: self.executor.sql_parity_profile,
        })
    }

    /// Enable or disable PostgreSQL `25P02` aborted-transaction mode on this connection.
    ///
    /// Enabled by default for `Connection::open_sql_transactional` (`v4`).
    pub fn set_aborted_tx_mode(&mut self, enabled: bool) {
        self.executor.aborted_tx_mode = enabled;
    }
}

impl SnapshotReader {
    /// Execute a read-only `SELECT` or `WITH` query against the frozen snapshot.
    pub fn query(&self, sql: &str) -> Result<QueryResult, OxidbError> {
        self.query_with_params(sql, &[])
    }

    /// Execute a parameterized read-only `SELECT` or `WITH` query against the frozen snapshot.
    pub fn query_with_params(
        &self,
        sql: &str,
        params: &[Value],
    ) -> Result<QueryResult, OxidbError> {
        let store = self
            .store
            .read()
            .map_err(|_| OxidbError::Lock("SnapshotReader store lock poisoned".into()))?;
        let exec = crate::core::query::executor::relational::execute_select_on_snapshot(
            &*store,
            &self.committed_tx_ids,
            self.sql_parity_profile,
            sql,
            params,
        )?;
        Ok(Connection::execution_result_to_query_result(exec))
    }
}
