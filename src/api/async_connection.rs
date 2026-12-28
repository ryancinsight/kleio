//! Zero-Tokio async facade over [`Connection`] powered by `moirai-async`.

use super::{CheckpointReceipt, Connection, SnapshotReader};
use crate::api::types::QueryResult;
use crate::core::common::types::Value;
use crate::core::common::OxidbError;
use moirai_async::sync::Mutex as AsyncMutex;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

/// Async-friendly, cloneable handle to a [`Connection`] serialized with `moirai-async`.
///
/// Works directly with `moirai_executor::block_on` and `moirai-async` without pulling
/// Tokio or any other foreign async runtime into the embedded engine.
#[derive(Clone)]
pub struct AsyncConnection {
    inner: Arc<AsyncMutex<StdMutex<Connection>>>,
}

impl std::fmt::Debug for AsyncConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncConnection").finish_non_exhaustive()
    }
}

impl AsyncConnection {
    /// Wrap an existing [`Connection`] in a Moirai async handle.
    #[must_use]
    pub fn from_connection(conn: Connection) -> Self {
        Self { inner: Arc::new(AsyncMutex::new(StdMutex::new(conn))) }
    }

    /// Open a leased `v1` transactional profile connection.
    pub fn open_transactional(path: impl AsRef<Path>) -> Result<Self, OxidbError> {
        Ok(Self::from_connection(Connection::open_transactional(path)?))
    }

    /// Open a leased `v4` SQL transactional profile connection.
    pub fn open_sql_transactional(path: impl AsRef<Path>) -> Result<Self, OxidbError> {
        Ok(Self::from_connection(Connection::open_sql_transactional(path)?))
    }

    async fn with_conn<R>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<R, OxidbError>,
    ) -> Result<R, OxidbError> {
        let guard = self.inner.lock().await;
        let mut conn =
            guard.lock().map_err(|_| OxidbError::Lock("AsyncConnection mutex poisoned".into()))?;
        f(&mut conn)
    }

    /// Execute a SQL statement asynchronously on the serialized connection.
    pub async fn execute(&self, sql: &str) -> Result<QueryResult, OxidbError> {
        self.with_conn(|conn| conn.execute(sql)).await
    }

    /// Execute a parameterized SQL statement asynchronously on the serialized connection.
    pub async fn execute_with_params(
        &self,
        sql: &str,
        params: &[Value],
    ) -> Result<QueryResult, OxidbError> {
        self.with_conn(|conn| conn.execute_with_params(sql, params)).await
    }

    /// Execute a read SQL query asynchronously on the serialized connection.
    pub async fn query(&self, sql: &str) -> Result<QueryResult, OxidbError> {
        self.with_conn(|conn| conn.query(sql)).await
    }

    /// Begin an explicit transaction.
    pub async fn begin_transaction(&self) -> Result<(), OxidbError> {
        self.with_conn(Connection::begin_transaction).await
    }

    /// Commit the active transaction.
    pub async fn commit(&self) -> Result<(), OxidbError> {
        self.with_conn(Connection::commit).await
    }

    /// Roll back the active transaction.
    pub async fn rollback(&self) -> Result<(), OxidbError> {
        self.with_conn(Connection::rollback).await
    }

    /// Write a crash-safe checkpoint for a leased profile connection.
    pub async fn checkpoint(&self) -> Result<CheckpointReceipt, OxidbError> {
        self.with_conn(Connection::checkpoint).await
    }

    /// Capture a thread-safe concurrent MVCC [`SnapshotReader`].
    pub async fn snapshot_reader(&self) -> Result<SnapshotReader, OxidbError> {
        let guard = self.inner.lock().await;
        let conn =
            guard.lock().map_err(|_| OxidbError::Lock("AsyncConnection mutex poisoned".into()))?;
        conn.snapshot_reader()
    }

    /// Capture an async MVCC [`AsyncSnapshotReader`] powered by Moirai.
    pub async fn async_snapshot_reader(&self) -> Result<AsyncSnapshotReader, OxidbError> {
        Ok(AsyncSnapshotReader { inner: self.snapshot_reader().await? })
    }
}

/// Cloneable async read-only MVCC snapshot handle executed via Moirai's runtime
/// without requiring Tokio.
#[derive(Clone, Debug)]
pub struct AsyncSnapshotReader {
    inner: SnapshotReader,
}

impl AsyncSnapshotReader {
    /// Execute a read-only `SELECT` or `WITH` query against the frozen snapshot on Moirai.
    pub async fn query(&self, sql: &str) -> Result<QueryResult, OxidbError> {
        self.query_with_params(sql, &[]).await
    }

    /// Execute a parameterized read-only `SELECT` or `WITH` query against the frozen snapshot on Moirai.
    pub async fn query_with_params(
        &self,
        sql: &str,
        params: &[Value],
    ) -> Result<QueryResult, OxidbError> {
        let reader = &self.inner;
        let slot = StdMutex::new(None);
        moirai_parallel::scope(|s| {
            s.spawn(|| {
                let res = reader.query_with_params(sql, params);
                let mut guard = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard = Some(res);
            });
        });
        slot.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner).unwrap_or_else(|| {
            Err(OxidbError::Internal("AsyncSnapshotReader Moirai task produced no result".into()))
        })
    }
}
