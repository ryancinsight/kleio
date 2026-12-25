mod checkpoint;
mod decimal_snapshot;
mod index_catalog;
pub use checkpoint::CheckpointReceipt;
pub use decimal_snapshot::DecimalIndexSnapshot;
mod migration;
mod vendor_import;
pub use vendor_import::VendorMigrationReceipt;
mod committed_snapshot;
mod profile_admission;
#[cfg(test)]
mod vacuum_tests;
pub use committed_snapshot::CommittedSnapshot;
pub use migration::LegacyMigrationReceipt;

use crate::api::types::DataSet;
use crate::api::types::{QueryResult, Row};
use crate::core::common::types::Value;
use crate::core::common::OxidbError;
use crate::core::config::Config;
use crate::core::performance::{PerformanceAnalyzer, PerformanceContext};
use crate::core::query::executor::QueryExecutor;
use crate::core::query::parser::{
    parse_query, parse_query_transactional, parse_query_with_params,
    parse_query_with_params_transactional,
};
use crate::core::storage::engine::lease::WriterLease;

use crate::core::storage::engine::SimpleFileKvStore;
use crate::core::wal::log_manager::LogManager;
use crate::core::wal::writer::WalWriter;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Default threshold for identifying slow queries (in milliseconds)
const DEFAULT_SLOW_QUERY_THRESHOLD_MS: u64 = 100;

/// A database connection that provides an ergonomic API for database operations.
///
/// This is the main entry point for interacting with the database, following
/// the SOLID principle of Single Responsibility by focusing solely on connection
/// management and query execution coordination.
#[derive(Debug)]
pub struct Connection {
    /// The underlying query executor
    executor: QueryExecutor<SimpleFileKvStore>,
    /// Performance monitoring context
    performance: PerformanceContext,
    // Separate from the WAL-only store lease, which changes recovery semantics.
    // The executor must finish checkpointing before the directory is released.
    _legacy_lease: Option<WriterLease>,
    // Drop after the executor has closed/checkpointed its private store.
    _temporary_directory: Option<tempfile::TempDir>,
}

// Helper function to convert DataType to Value
fn data_type_to_value(data_type: crate::core::types::DataType) -> Value {
    use crate::core::types::DataType;

    match data_type {
        DataType::Integer(i) => Value::Integer(i),
        DataType::Decimal(value) => Value::Decimal(value),
        DataType::Float(f) => Value::Float(f.0),
        DataType::String(s) => Value::Text(s),
        DataType::Boolean(b) => Value::Boolean(b),
        DataType::RawBytes(b) => Value::Blob(b),
        DataType::Vector(v) => Value::Vector(v.0.data),
        DataType::Null => Value::Null,
        DataType::Map(map) => {
            Value::Text(serde_json::to_string(&map.0).unwrap_or_else(|_| "{}".to_string()))
        }
        DataType::JsonBlob(json) => Value::Json(json.0),
        DataType::Date(d) => Value::Date(d),
        DataType::Time(t) => Value::Time(t),
        DataType::Timestamp(ts) => Value::Timestamp(ts),
        DataType::TimestampTz(ts) => Value::TimestampTz(ts),
        DataType::Interval(iv) => Value::Interval(iv),
        DataType::Uuid(u) => Value::Uuid(u),
    }
}

impl Connection {
    /// Opens a legacy SQL database. Only one cooperating connection per
    /// directory is supported, including readers and sibling filenames.
    /// Contention returns LockConflict without waiting. Use independent
    /// directories for independent databases.
    ///
    /// # Errors
    /// Returns `OxidbError` if:
    /// - The database file cannot be created or accessed
    /// - The directory structure cannot be initialized
    /// - The storage engine fails to initialize
    /// - Index directory creation fails
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, OxidbError> {
        // The legacy logical WAL and index namespace are shared by all
        // filenames in one directory. Take a nonblocking exclusive lease
        // before reading a snapshot or opening either WAL.
        let path = path.as_ref();
        let name = path
            .file_name()
            .ok_or_else(|| OxidbError::Storage("Expected database filename".into()))?;
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        profile_admission::reject_legacy_profile_directory(parent)?;
        std::fs::create_dir_all(parent)?;
        let data_dir = parent.canonicalize()?;
        let path_buf = data_dir.join(name);
        let lease = profile_admission::lock_legacy_directory(&data_dir, name)?;
        let index_dir = data_dir.join("oxidb_indexes");
        let config = Config { database_file: path_buf, data_dir, index_dir, ..Config::default() };

        Self::new_with_config(&config, lease)
    }

    /// Open a versioned, exclusive single-writer transactional profile.
    /// This profile does not reinterpret a legacy database or checkpoint.
    /// It retains its physical WAL and reconstructs indexes on each open.
    pub fn open_transactional(path: impl AsRef<Path>) -> Result<Self, OxidbError> {
        Self::open_leased_profile(path.as_ref(), false, false, false)
    }
    /// Open the explicit v2 leased DECIMAL payload profile. No v1 upgrade is implied.
    pub fn open_decimal_transactional(path: impl AsRef<Path>) -> Result<Self, OxidbError> {
        Self::open_leased_profile(path.as_ref(), true, false, false)
    }
    /// Open a new or existing v3 profile with one optional named Decimal index.
    /// This marker is distinct; no automatic upgrade of v1/v2 is performed.
    pub fn open_indexed_decimal_transactional(path: impl AsRef<Path>) -> Result<Self, OxidbError> {
        Self::open_leased_profile(path.as_ref(), true, true, false)
    }
    /// Open the v4 leased transactional SQL parity profile (`KLEIO_SQL_TX_V4_SQL`).
    /// Keeps v1/v2/v3 qualification profiles completely isolated and unchanged.
    pub fn open_sql_transactional(path: impl AsRef<Path>) -> Result<Self, OxidbError> {
        Self::open_leased_profile(path.as_ref(), true, false, true)
    }

    fn open_leased_profile(
        path: &Path,
        decimal_profile: bool,
        decimal_catalog_mode: bool,
        sql_parity_profile: bool,
    ) -> Result<Self, OxidbError> {
        use std::fs::{File, OpenOptions};
        use std::io::Write;
        let manifest_bytes: &[u8] = if sql_parity_profile {
            b"KLEIO_SQL_TX_V4_SQL\n"
        } else if decimal_catalog_mode {
            b"KLEIO_SQL_TX_V3_DECIMAL_INDEX\n"
        } else if decimal_profile {
            b"KLEIO_SQL_TX_V2_DECIMAL\n"
        } else {
            b"KLEIO_SQL_TX_V1\n"
        };
        profile_admission::reject_leased_profile_ancestor(path)?;
        if !path.exists() {
            std::fs::create_dir(path)?;
        }
        if !path.is_dir() || std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(OxidbError::Storage(
                "Transactional profile requires a real directory".into(),
            ));
        }
        // Bind the lease and all subsequent physical operations to the
        // resolved profile rather than a mutable caller working directory.
        let canonical_path = path.canonicalize()?;
        let path = canonical_path.as_path();
        // Reject unknown legacy data before creating even a lock file.
        let existing_before_lock =
            profile_admission::validate_profile_entries(path, manifest_bytes)?;
        // Open an existing v3 profile without repairing missing administrative
        // entries implicitly. Malformed admission cannot recreate these paths.
        if decimal_catalog_mode
            && existing_before_lock
            && (!path.join("writer.lock").is_file()
                || !path.join("indexes").is_dir()
                || !path.join("rows.db.wal").is_file())
        {
            return Err(OxidbError::Storage(
                "Incomplete v3 profile directory; reviewed recovery required".into(),
            ));
        }
        let manifest = path.join("manifest");
        let lock_path = path.join("writer.lock");
        let lease: File = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        let lease = WriterLease::acquire(lease)?;
        let existing = profile_admission::validate_profile_entries(path, manifest_bytes)?;
        if existing {
            if std::fs::read(&manifest)? != manifest_bytes {
                return Err(OxidbError::Storage("Unknown transactional profile version".into()));
            }
        } else {
            // Publish the marker last. An interrupted initialization with
            // a WAL but no manifest must require explicit recovery.
            let wal_path = path.join("rows.db.wal");
            OpenOptions::new().create_new(true).write(true).open(&wal_path)?.sync_all()?;
            crate::core::storage::engine::implementations::file_storage::fsync::sync_parent_dir(
                &wal_path,
            )?;
            let mut file = OpenOptions::new().create_new(true).write(true).open(&manifest)?;
            file.write_all(manifest_bytes)?;
            file.sync_all()?;
            crate::core::storage::engine::implementations::file_storage::fsync::sync_parent_dir(
                &manifest,
            )?;
        }
        let store = SimpleFileKvStore::open_wal_only(&path.join("rows.db"), lease)?;
        let log_manager = Arc::new(LogManager::with_next_lsn(store.recovered_lsn()));
        let executor = if sql_parity_profile {
            QueryExecutor::new_external_parity(store, path.join("indexes"), log_manager)?
        } else {
            QueryExecutor::new_external(
                store,
                path.join("indexes"),
                log_manager,
                decimal_profile,
                decimal_catalog_mode,
            )?
        };
        // Every row has been read and checked: only now may the log change.
        executor
            .store
            .write()
            .map_err(|_| OxidbError::Storage("Store lock poisoned while opening".into()))?
            .remove_unfinished_record()?;
        Ok(Self {
            executor,
            performance: PerformanceContext::new(),
            _legacy_lease: None,
            _temporary_directory: None,
        })
    }
    /// Opens a new ephemeral database backed by an owned temporary directory.
    ///
    /// Each connection has independent row, index and WAL paths. Despite the
    /// historical name, this is file-backed storage, not a memory-only engine.
    /// The directory is removed on normal drop (best effort; a process crash
    /// may leave temporary files but later connections never reuse them).
    ///
    /// # Errors
    /// Returns `OxidbError` if the temporary directory or storage engine
    /// cannot be initialized. A browser has no file system, so there it always
    /// returns `OxidbError::NotImplemented`.
    pub fn open_in_memory() -> Result<Self, OxidbError> {
        // Asking a browser for its temporary directory aborts the module.
        if cfg!(all(target_arch = "wasm32", target_os = "unknown")) {
            return Err(OxidbError::NotImplemented {
                feature: "a database without a file system".into(),
            });
        }
        let mut builder = tempfile::Builder::new();
        builder.prefix("kleio-ephemeral-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Use owner-only access at creation, not a later chmod.
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir()?;
        let mut connection = Self::open(directory.path().join("rows.db"))?;
        connection._temporary_directory = Some(directory);
        Ok(connection)
    }

    /// Creates a connection with a specific config (internal helper)
    fn new_with_config(config: &Config, lease: WriterLease) -> Result<Self, OxidbError> {
        // `open` already canonicalized this directory. Preserve the post-lock
        // safety recheck without repeating the lexical alias traversal.
        profile_admission::reject_canonical_legacy_profile_directory(&config.data_dir)?;
        let store_path = config.database_path();
        let store = SimpleFileKvStore::open_legacy_sql(&store_path)?;

        let wal_writer_config = crate::core::wal::writer::WalWriterConfig::default();
        let tm_wal_path = config.wal_path();
        let tm_wal_writer = WalWriter::new(tm_wal_path, wal_writer_config);

        let log_manager = Arc::new(LogManager::new());
        let executor = QueryExecutor::new(store, config.index_path(), tm_wal_writer, log_manager)?;
        let performance = PerformanceContext::new();

        Ok(Self { executor, performance, _legacy_lease: Some(lease), _temporary_directory: None })
    }

    /// Enables performance monitoring for this connection.
    ///
    /// This method configures the connection to track detailed performance metrics
    /// for all subsequent operations.
    pub fn enable_performance_monitoring(&mut self) {
        // Update monitoring configuration
        self.performance.config.enable_profiling = true;
        self.performance.config.enable_monitoring = true;
        self.performance.config.slow_query_threshold =
            Duration::from_millis(DEFAULT_SLOW_QUERY_THRESHOLD_MS);
    }

    fn parse_command(
        &self,
        sql: &str,
    ) -> Result<crate::core::query::commands::Command, OxidbError> {
        if self.executor.decimal_profile {
            crate::core::query::parser::parse_query_decimal_deferred(sql, &[])
        } else if self.executor.physical_authority {
            parse_query_transactional(sql)
        } else {
            parse_query(sql)
        }
    }
    /// Execute a SQL query and return the results.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use kleio::{Connection, QueryResult, Value};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let directory = tempfile::tempdir()?;
    /// let mut conn = Connection::open(directory.path().join("query.db"))?;
    /// conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, age INTEGER)")?;
    /// conn.execute("INSERT INTO users VALUES (1, 25), (2, 16)")?;
    /// let QueryResult::Data(result) = conn.query("SELECT id FROM users WHERE age > 18")? else {
    ///     return Err("expected query rows".into());
    /// };
    /// assert_eq!(result.rows.len(), 1);
    /// assert_eq!(result.rows[0].values, vec![Value::Integer(1)]);
    /// # Ok(())
    /// # }
    /// ```
    fn start_query_timer(&self) -> Option<std::time::Instant> {
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        if self.performance.config.enable_monitoring {
            return Some(std::time::Instant::now());
        }
        None
    }

    fn record_query_metrics(
        &self,
        sql: &str,
        start: Option<std::time::Instant>,
        result: &Result<QueryResult, OxidbError>,
    ) {
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        if let (Some(start), Ok(qr)) = (start, result) {
            let rows = match qr {
                QueryResult::Data(ds) => ds.rows.len() as u64,
                QueryResult::RowsAffected(count) => *count,
                QueryResult::Success => 0,
            };
            let _ = self.performance.record_query(sql, start.elapsed(), rows);
        }
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        let _ = (sql, start, result);
    }

    pub fn query(&mut self, sql: &str) -> Result<QueryResult, OxidbError> {
        let start = self.start_query_timer();
        let result = if let Some(ext) =
            crate::core::query::executor::relational::try_execute_extended_select(
                &self.executor,
                sql,
                &[],
            )? {
            Ok(Self::execution_result_to_query_result(ext))
        } else if let Some(ddl) =
            crate::core::query::executor::constraints::try_execute_ddl_or_constrained(
                &mut self.executor,
                sql,
                &[],
            )?
        {
            Ok(Self::execution_result_to_query_result(ddl))
        } else {
            let command = self.parse_command(sql)?;
            self.query_command(command)
        };
        self.record_query_metrics(sql, start, &result);
        result
    }

    fn execution_result_to_query_result(
        result: crate::core::query::executor::ExecutionResult,
    ) -> QueryResult {
        use crate::core::query::executor::ExecutionResult;
        match result {
            ExecutionResult::Query { columns, rows } => {
                let converted_rows = rows
                    .into_iter()
                    .map(|row_values| Row {
                        values: row_values.into_vec().into_iter().map(data_type_to_value).collect(),
                    })
                    .collect();
                QueryResult::Data(DataSet::new(columns, converted_rows))
            }
            ExecutionResult::Updated { count } => QueryResult::RowsAffected(count as u64),
            ExecutionResult::Value(Some(dt)) => QueryResult::Data(DataSet::new(
                vec!["value".to_string()],
                vec![Row { values: vec![data_type_to_value(dt)] }],
            )),
            ExecutionResult::Value(None) => {
                QueryResult::Data(DataSet::new(vec!["value".to_string()], vec![]))
            }
            ExecutionResult::Values(dts) => QueryResult::Data(DataSet::new(
                vec!["value".to_string()],
                dts.into_iter().map(|dt| Row { values: vec![data_type_to_value(dt)] }).collect(),
            )),
            ExecutionResult::Deleted(success) => QueryResult::Data(DataSet::new(
                vec!["deleted".to_string()],
                vec![Row { values: vec![Value::Boolean(success)] }],
            )),
            ExecutionResult::Success => QueryResult::Success,
            ExecutionResult::RankedResults(results) => {
                let columns = vec!["distance".to_string(), "data".to_string()];
                let converted_rows = results
                    .into_iter()
                    .map(|(distance, data_values)| Row {
                        values: vec![
                            Value::Float(f64::from(distance)),
                            Value::Text(
                                serde_json::to_string(&data_values)
                                    .unwrap_or_else(|_| "[]".to_string()),
                            ),
                        ],
                    })
                    .collect();
                QueryResult::Data(DataSet::new(columns, converted_rows))
            }
        }
    }

    fn query_command(
        &mut self,
        command: crate::core::query::commands::Command,
    ) -> Result<QueryResult, OxidbError> {
        let result = self.executor.execute_command(command)?;

        // Convert ExecutionResult to QueryResult
        use crate::core::query::executor::ExecutionResult;

        let query_result = match result {
            ExecutionResult::Query { columns, rows } => {
                // Convert query rows to Value rows
                let converted_rows = rows
                    .into_iter()
                    .map(|row_values| Row {
                        values: row_values.into_vec().into_iter().map(data_type_to_value).collect(),
                    })
                    .collect();

                QueryResult::Data(DataSet::new(columns, converted_rows))
            }
            ExecutionResult::Updated { count } => QueryResult::RowsAffected(count as u64),
            ExecutionResult::Value(Some(dt)) => QueryResult::Data(DataSet::new(
                vec!["value".to_string()],
                vec![Row { values: vec![data_type_to_value(dt)] }],
            )),
            ExecutionResult::Value(None) => {
                QueryResult::Data(DataSet::new(vec!["value".to_string()], vec![]))
            }
            ExecutionResult::Values(dts) => QueryResult::Data(DataSet::new(
                vec!["value".to_string()],
                dts.into_iter().map(|dt| Row { values: vec![data_type_to_value(dt)] }).collect(),
            )),
            ExecutionResult::Deleted(success) => QueryResult::Data(DataSet::new(
                vec!["deleted".to_string()],
                vec![Row { values: vec![Value::Boolean(success)] }],
            )),
            ExecutionResult::Success => QueryResult::Success,
            ExecutionResult::RankedResults(results) => {
                // For ranked results, include distance as a column
                let columns = vec!["distance".to_string(), "data".to_string()];
                let converted_rows = results
                    .into_iter()
                    .map(|(distance, data_values)| Row {
                        values: vec![
                            Value::Float(f64::from(distance)),
                            // Combine data values into a single JSON string
                            Value::Text(
                                serde_json::to_string(&data_values)
                                    .unwrap_or_else(|_| "[]".to_string()),
                            ),
                        ],
                    })
                    .collect();

                QueryResult::Data(DataSet::new(columns, converted_rows))
            }
        };

        Ok(query_result)
    }

    /// Execute a SQL statement that modifies the database.
    ///
    /// Returns a query result; use its `row_count` method for affected rows.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use kleio::Connection;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let directory = tempfile::tempdir()?;
    /// let mut conn = Connection::open(directory.path().join("execute.db"))?;
    /// conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")?;
    /// let result = conn.execute("INSERT INTO users VALUES (1, 'Alice')")?;
    /// assert_eq!(result.row_count(), 1);
    /// # Ok(())
    /// # }
    /// ```
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult, OxidbError> {
        let start = self.start_query_timer();
        if let Some(ext) = crate::core::query::executor::relational::try_execute_extended_select(
            &self.executor,
            sql,
            &[],
        )? {
            let result = Ok(Self::execution_result_to_query_result(ext));
            self.record_query_metrics(sql, start, &result);
            return result;
        }
        if let Some(ddl) =
            crate::core::query::executor::constraints::try_execute_ddl_or_constrained(
                &mut self.executor,
                sql,
                &[],
            )?
        {
            let result = Ok(Self::execution_result_to_query_result(ddl));
            self.record_query_metrics(sql, start, &result);
            return result;
        }
        // Parse SQL to Command
        let command = self.parse_command(sql)?;
        let result = self.executor.execute_command(command)?;

        // Convert ExecutionResult to rows affected count
        use crate::core::query::executor::ExecutionResult;

        let mapped = match result {
            ExecutionResult::Updated { count } => QueryResult::RowsAffected(count as u64),
            ExecutionResult::Deleted(success) => {
                QueryResult::RowsAffected(if success { 1 } else { 0 })
            }
            ExecutionResult::Success => QueryResult::Success,
            ExecutionResult::Query { columns, rows } => {
                let converted_rows = rows
                    .into_iter()
                    .map(|row_values| Row {
                        values: row_values.into_vec().into_iter().map(data_type_to_value).collect(),
                    })
                    .collect();
                QueryResult::Data(DataSet::new(columns, converted_rows))
            }
            ExecutionResult::Value(Some(dt)) => QueryResult::Data(DataSet::new(
                vec!["value".to_string()],
                vec![Row { values: vec![data_type_to_value(dt)] }],
            )),
            ExecutionResult::Value(None) => {
                QueryResult::Data(DataSet::new(vec!["value".to_string()], vec![]))
            }
            ExecutionResult::Values(dts) => QueryResult::Data(DataSet::new(
                vec!["value".to_string()],
                dts.into_iter().map(|dt| Row { values: vec![data_type_to_value(dt)] }).collect(),
            )),
            ExecutionResult::RankedResults(results) => {
                let columns = vec!["distance".to_string(), "data".to_string()];
                let converted_rows = results
                    .into_iter()
                    .map(|(distance, data_values)| Row {
                        values: vec![
                            Value::Float(f64::from(distance)),
                            Value::Text(
                                serde_json::to_string(&data_values)
                                    .unwrap_or_else(|_| "[]".to_string()),
                            ),
                        ],
                    })
                    .collect();
                QueryResult::Data(DataSet::new(columns, converted_rows))
            }
        };
        let result = Ok(mapped);
        self.record_query_metrics(sql, start, &result);
        result
    }

    /// Begin a new transaction.
    ///
    /// # Errors
    ///
    /// This function will return an error if:
    /// - A transaction is already active
    /// - The transaction manager fails to initialize the transaction
    /// - WAL logging fails during transaction start
    pub fn begin_transaction(&mut self) -> Result<(), OxidbError> {
        let command = parse_query("BEGIN")?;
        self.executor.execute_command(command)?;
        Ok(())
    }

    /// Commit the current transaction.
    ///
    /// # Errors
    ///
    /// This function will return an error if:
    /// - No active transaction exists
    /// - WAL flush operations fail
    /// - Lock release encounters system errors
    /// - Data persistence to disk fails
    /// - Transaction state consistency cannot be maintained
    pub fn commit(&mut self) -> Result<(), OxidbError> {
        let command = parse_query("COMMIT")?;
        self.executor.execute_command(command)?;
        Ok(())
    }

    /// Rollback the current transaction.
    ///
    /// # Errors
    ///
    /// This function will return an error if:
    /// - No active transaction exists
    /// - Undo operations fail to restore previous state
    /// - WAL recovery encounters corrupted entries
    /// - Lock release fails during rollback cleanup
    pub fn rollback(&mut self) -> Result<(), OxidbError> {
        let command = parse_query("ROLLBACK")?;
        self.executor.execute_command(command)?;
        Ok(())
    }

    /// How many bytes of an unfinished last record opening this connection removed
    /// from the write-ahead log.
    ///
    /// A process that dies while it appends leaves such a record. It was never
    /// acknowledged. After a clean shutdown, and for legacy databases, this is zero.
    #[must_use]
    pub fn removed_log_bytes(&self) -> u64 {
        let store = self.executor.store.read();
        store.unwrap_or_else(std::sync::PoisonError::into_inner).removed_bytes()
    }

    /// Persists any pending changes to disk.
    /// Legacy SQL publishes committed rows and starts an empty physical WAL before
    /// saving derived indexes. Leased profiles keep their authoritative WAL.
    ///
    /// # Errors
    /// Returns `OxidbError` if:
    /// - Disk write operations fail due to I/O errors
    /// - WAL flush encounters storage issues
    /// - File system permissions prevent write access
    /// - Insufficient disk space for persistence operations
    pub fn persist(&mut self) -> Result<(), OxidbError> {
        self.executor.persist()
    }

    /// Generates a comprehensive performance report for this connection.
    ///
    /// This method provides detailed insights into query performance, including:
    /// - Query execution statistics (count, average time, slowest/fastest queries)
    /// - Transaction performance metrics
    /// - Storage I/O analysis
    /// - Performance bottleneck identification
    /// - Optimization recommendations
    ///
    /// # Returns
    /// * `Result<String, OxidbError>` - Detailed performance analysis as a formatted string
    ///
    /// # Errors
    /// Returns `OxidbError` if report generation fails due to internal errors
    ///
    /// # Example
    /// ```rust
    /// use kleio::Connection;
    ///
    /// fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     let mut conn = Connection::open_in_memory()?;
    ///     
    ///     // Execute some queries
    ///     conn.execute("CREATE TABLE users (id INTEGER, name TEXT)")?;
    ///     conn.execute("INSERT INTO users VALUES (1, 'Alice')")?;
    ///     conn.execute("SELECT * FROM users")?;
    ///     
    ///     // Get performance report
    ///     let report = conn.get_performance_report()?;
    ///     println!("{}", report);
    ///     
    ///     Ok(())
    /// }
    /// ```
    pub fn get_performance_report(&self) -> Result<String, OxidbError> {
        let analyzer =
            PerformanceAnalyzer::with_threshold(self.performance.config.slow_query_threshold);

        // Get a read lock on the metrics
        let metrics = self
            .performance
            .metrics
            .read()
            .map_err(|_| OxidbError::Lock("Failed to acquire metrics lock".to_string()))?;

        let report = analyzer.analyze(&metrics);
        Ok(report.to_string())
    }

    /// Executes a parameterized SQL query with the given parameters.
    ///
    /// This method provides secure parameter substitution that prevents SQL injection
    /// attacks. Parameters in the SQL string are represented as `?` placeholders and
    /// are passed separately to the execution engine, never mixed with the SQL string.
    ///
    /// Bound equality predicates currently accept integers, text, booleans, and NULL
    /// in the legacy SQL API. Comparing to NULL never selects a row. The leased
    /// transactional profile retains its narrower predicate contract. Other unsupported
    /// shapes and predicate types return errors rather than changing the query.
    ///
    /// # Arguments
    /// * `sql` - The SQL query string with `?` placeholders
    /// * `params` - The parameter values to substitute
    ///
    /// # Returns
    /// * `Result<QueryResult, OxidbError>` - The query result or an error
    ///
    /// # Security
    /// This method is designed to prevent SQL injection attacks by:
    /// - Never interpolating parameter values into the SQL string
    /// - Passing parameters separately to the execution engine
    /// - Binding values to typed expressions without reparsing them
    ///
    /// # Example
    /// ```rust
    /// use kleio::{Connection, Value, QueryResult};
    ///
    /// fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     let mut conn = Connection::open_in_memory()?;
    ///     // Use a unique table name to avoid conflicts
    ///     let table_name = format!("test_users_{}", std::process::id());
    ///     conn.execute(&format!("CREATE TABLE {} (id INTEGER, name TEXT)", table_name))?;
    ///     conn.execute_with_params(
    ///         &format!("INSERT INTO {} (id, name) VALUES (?, ?)", table_name),
    ///         &[Value::Integer(1), Value::Text("Alice".to_string())]
    ///     )?;
    ///     let result = conn.execute_with_params(
    ///         &format!("SELECT * FROM {} WHERE id = ?", table_name),
    ///         &[Value::Integer(1)]
    ///     )?;
    ///     let QueryResult::Data(rows) = result else {
    ///         return Err("expected query rows".into());
    ///     };
    ///     assert_eq!(rows.rows[0].values, vec![Value::Integer(1), Value::Text("Alice".into())]);
    ///     Ok(())
    /// }
    /// ```
    /// # Errors
    /// Returns `OxidbError` if:
    /// - The SQL query cannot be parsed
    /// - Parameter count doesn't match placeholder count
    /// - Parameter types are incompatible with query requirements
    /// - Query execution fails due to storage or transaction errors
    pub fn execute_with_params(
        &mut self,
        sql: &str,
        params: &[Value],
    ) -> Result<QueryResult, OxidbError> {
        let start = self.start_query_timer();
        if let Some(ext) = crate::core::query::executor::relational::try_execute_extended_select(
            &self.executor,
            sql,
            params,
        )? {
            let result = Ok(Self::execution_result_to_query_result(ext));
            self.record_query_metrics(sql, start, &result);
            return result;
        }
        if let Some(ddl) =
            crate::core::query::executor::constraints::try_execute_ddl_or_constrained(
                &mut self.executor,
                sql,
                params,
            )?
        {
            let result = Ok(Self::execution_result_to_query_result(ddl));
            self.record_query_metrics(sql, start, &result);
            return result;
        }
        let command = if self.executor.decimal_profile {
            crate::core::query::parser::parse_query_decimal_deferred(sql, params)?
        } else if self.executor.physical_authority {
            parse_query_with_params_transactional(sql, params)?
        } else {
            parse_query_with_params(sql, params)?
        };
        let result = self.query_command(command);
        self.record_query_metrics(sql, start, &result);
        result
    }

    /// Execute a query and return only the first row, if any.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use kleio::{Connection, Value};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let directory = tempfile::tempdir()?;
    /// let mut conn = Connection::open(directory.path().join("first.db"))?;
    /// conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")?;
    /// conn.execute("INSERT INTO users VALUES (1, 'Alice')")?;
    /// let row = conn.query_first("SELECT name FROM users WHERE id = 1")?
    ///     .ok_or("expected one row")?;
    /// assert_eq!(row.values, vec![Value::Text("Alice".into())]);
    /// assert!(conn.query_first("SELECT name FROM users WHERE id = 2")?.is_none());
    /// # Ok(())
    /// # }
    /// ```
    pub fn query_first(&mut self, sql: &str) -> Result<Option<Row>, OxidbError> {
        let result = self.query(sql)?;
        match result {
            QueryResult::Data(ds) => Ok(ds.rows.into_iter().next()),
            _ => Ok(None),
        }
    }

    /// Execute a query and return all rows.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use kleio::{Connection, Value};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let directory = tempfile::tempdir()?;
    /// let mut conn = Connection::open(directory.path().join("all.db"))?;
    /// conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")?;
    /// conn.execute("INSERT INTO users VALUES (1, 'Alice'), (2, 'Bob')")?;
    /// let rows = conn.query_all("SELECT id FROM users")?;
    /// assert_eq!(rows.len(), 2);
    /// assert!(rows.iter().any(|row| row.values == vec![Value::Integer(1)]));
    /// assert!(rows.iter().any(|row| row.values == vec![Value::Integer(2)]));
    /// # Ok(())
    /// # }
    /// ```
    pub fn query_all(&mut self, sql: &str) -> Result<Vec<Row>, OxidbError> {
        let result = self.query(sql)?;
        match result {
            QueryResult::Data(ds) => Ok(ds.rows),
            _ => Ok(Vec::new()),
        }
    }

    /// Executes an UPDATE, INSERT, or DELETE statement and returns the number of affected rows.
    ///
    /// # Errors
    ///
    /// Returns `OxidbError` if:
    /// - The SQL statement cannot be parsed or executed
    /// - The statement returns data instead of a row count (e.g., SELECT statements)
    /// - Underlying database operations fail
    pub fn execute_update(&mut self, sql: &str) -> Result<u64, OxidbError> {
        let res = self.execute(sql)?;
        match res {
            QueryResult::RowsAffected(count) => Ok(count),
            QueryResult::Success => Ok(0),
            QueryResult::Data(_) => Err(OxidbError::InvalidInput {
                message: "execute_update cannot execute statements that return result sets"
                    .to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn garbage_collection_uses_actual_transaction_admission_and_preserves_indexes() {
        use crate::core::query::executor::ExecutionResult;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gc-reader.db");
        let mut conn = Connection::open(&path).unwrap();
        conn.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT UNIQUE)").unwrap();
        conn.execute("INSERT INTO records VALUES (1,'gone'),(2,'kept')").unwrap();
        conn.execute("BEGIN").unwrap();
        conn.execute("DELETE FROM records WHERE id=1").unwrap();
        conn.execute("COMMIT").unwrap();
        let cache_count = |conn: &Connection| -> usize {
            conn.executor.store.read().unwrap().get_cache_for_test().values().map(Vec::len).sum()
        };
        let before = cache_count(&conn);
        let wal_path = dir.path().join("gc-reader.db.wal");
        fn index_bytes(
            path: &std::path::Path,
        ) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
            fn visit(
                path: &std::path::Path,
                files: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
            ) {
                for entry in std::fs::read_dir(path).unwrap() {
                    let entry = entry.unwrap();
                    let kind = entry.file_type().unwrap();
                    if kind.is_dir() {
                        visit(&entry.path(), files);
                    } else if kind.is_file() {
                        files.insert(entry.path(), std::fs::read(entry.path()).unwrap());
                    }
                }
            }
            let mut files = std::collections::BTreeMap::new();
            visit(path, &mut files);
            files
        }
        let indexes = dir.path().join("oxidb_indexes");
        conn.execute("BEGIN").unwrap();
        let wal_before = std::fs::read(&wal_path).unwrap();
        let indexes_before = index_bytes(&indexes);
        assert!(matches!(conn.executor.handle_vacuum(), Err(OxidbError::Transaction(_))));
        assert_eq!(cache_count(&conn), before);
        assert_eq!(std::fs::read(&wal_path).unwrap(), wal_before);
        assert_eq!(index_bytes(&indexes), indexes_before);
        assert!(conn.query_all("SELECT id FROM records WHERE id=1").unwrap().is_empty());
        conn.execute("ROLLBACK").unwrap();
        let wal_before = std::fs::read(&wal_path).unwrap();
        let indexes_before = index_bytes(&indexes);
        let outstanding = std::sync::Arc::clone(&conn.executor.store);
        assert!(matches!(conn.executor.handle_vacuum().unwrap(), ExecutionResult::Success));
        assert_eq!(cache_count(&conn), before);
        assert_eq!(std::fs::read(&wal_path).unwrap(), wal_before);
        assert_eq!(index_bytes(&indexes), indexes_before);
        let read_guard = outstanding.read().unwrap();
        assert!(matches!(conn.executor.handle_vacuum(), Err(OxidbError::LockTimeout(_))));
        drop(read_guard);
        let weak = std::sync::Arc::downgrade(&outstanding);
        drop(outstanding);
        assert!(matches!(conn.executor.handle_vacuum().unwrap(), ExecutionResult::Success));
        assert_eq!(cache_count(&conn), before);
        drop(weak);
        assert!(matches!(conn.executor.handle_vacuum().unwrap(), ExecutionResult::Success));
        assert_eq!(cache_count(&conn), before - 2);
        assert_eq!(std::fs::read(&wal_path).unwrap(), wal_before);
        assert_eq!(index_bytes(&indexes), indexes_before);
        assert!(conn.query_all("SELECT id FROM records WHERE name='gone'").unwrap().is_empty());
        assert_eq!(
            conn.query_all("SELECT id FROM records WHERE name='kept'").unwrap()[0].values,
            [Value::Integer(2)]
        );
        conn.execute("INSERT INTO records VALUES (1,'gone')").unwrap();
        conn.persist().unwrap();
        drop(conn);
        let mut reopened = Connection::open(&path).unwrap();
        assert_eq!(
            reopened.query_all("SELECT id FROM records WHERE name='gone'").unwrap()[0].values,
            [Value::Integer(1)]
        );
        assert_eq!(
            reopened.query_all("SELECT id FROM records WHERE id=2").unwrap()[0].values,
            [Value::Integer(2)]
        );
    }

    #[test]
    fn quiescent_hot_key_vacuum_preserves_indexed_sql_and_wal_only_reopen() {
        use crate::core::query::executor::ExecutionResult;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hot-index.db");
        let wal = dir.path().join("hot-index.db.wal");
        let mut db = Connection::open(&path).unwrap();
        db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT UNIQUE)").unwrap();
        db.execute("INSERT INTO records VALUES (1,'seed'),(2,'other')").unwrap();
        let key = b"records_pk_id_1".to_vec();
        let count = |db: &Connection| {
            db.executor.store.read().unwrap().get_cache_entry_for_test(&key).unwrap().len()
        };
        for i in 1..=16 {
            db.execute("BEGIN").unwrap();
            db.execute(&format!("UPDATE records SET name='value{i}' WHERE id=1")).unwrap();
            db.execute("COMMIT").unwrap();
        }
        db.execute("BEGIN").unwrap();
        db.execute("UPDATE records SET name='aborted' WHERE id=1").unwrap();
        db.execute("UPDATE records SET name='abortedagain' WHERE id=1").unwrap();
        db.execute("ROLLBACK").unwrap();
        assert_eq!(count(&db), 17);
        let wal_before = std::fs::read(&wal).unwrap();
        let handle = std::sync::Arc::clone(&db.executor.store);
        assert!(matches!(db.executor.handle_vacuum().unwrap(), ExecutionResult::Success));
        assert_eq!(count(&db), 17);
        drop(handle);
        assert!(matches!(db.execute("VACUUM").unwrap(), QueryResult::Success));
        assert_eq!(count(&db), 1);
        assert_eq!(std::fs::read(&wal).unwrap(), wal_before);
        assert_eq!(
            db.query_all("SELECT id FROM records WHERE name='value16'").unwrap()[0].values,
            [Value::Integer(1)]
        );
        assert_eq!(
            db.query_all("SELECT name FROM records WHERE id=1").unwrap()[0].values,
            [Value::Text("value16".into())]
        );
        assert!(db.query_all("SELECT id FROM records WHERE name='value15'").unwrap().is_empty());
        assert!(db.query_all("SELECT id FROM records WHERE name='aborted'").unwrap().is_empty());
        assert!(db.execute("INSERT INTO records VALUES (3,'value16')").is_err());
        db.execute("BEGIN").unwrap();
        db.execute("DELETE FROM records WHERE id=1").unwrap();
        db.execute("ROLLBACK").unwrap();
        assert_eq!(
            db.query_all("SELECT name FROM records WHERE id=1").unwrap()[0].values,
            [Value::Text("value16".into())]
        );
        db.execute("BEGIN").unwrap();
        db.execute("DELETE FROM records WHERE id=1").unwrap();
        db.execute("COMMIT").unwrap();
        db.execute("BEGIN").unwrap();
        db.execute("INSERT INTO records VALUES (1,'reinsert'),(3,'value16')").unwrap();
        db.execute("COMMIT").unwrap();
        assert!(matches!(db.executor.handle_vacuum().unwrap(), ExecutionResult::Success));
        let crash_dir = tempfile::tempdir().unwrap();
        let crash = crash_dir.path().join("hot-index.db");
        std::fs::copy(&wal, crash_dir.path().join("hot-index.db.wal")).unwrap();
        let mut recovered = Connection::open(&crash).unwrap();
        let verify = |db: &mut Connection| {
            assert_eq!(
                db.query_all("SELECT name FROM records WHERE id=1").unwrap()[0].values,
                [Value::Text("reinsert".into())]
            );
            assert_eq!(
                db.query_all("SELECT id FROM records WHERE name='value16'").unwrap()[0].values,
                [Value::Integer(3)]
            );
            assert_eq!(
                db.query_all("SELECT id FROM records WHERE name='other'").unwrap()[0].values,
                [Value::Integer(2)]
            );
            assert!(db.execute("INSERT INTO records VALUES (4,'reinsert')").is_err());
        };
        verify(&mut recovered);
        db.persist().unwrap();
        drop(db);
        let mut reopened = Connection::open(&path).unwrap();
        verify(&mut reopened);
    }

    #[test]
    fn test_connection_open_in_memory() -> Result<(), OxidbError> {
        let _conn = Connection::open_in_memory()?;
        Ok(())
    }

    #[test]
    fn test_connection_open_file() -> Result<(), OxidbError> {
        let temp_file = NamedTempFile::new().unwrap();
        let _conn = Connection::open(temp_file.path())?;
        Ok(())
    }

    #[test]
    fn test_basic_operations() -> Result<(), OxidbError> {
        let mut conn = Connection::open_in_memory()?;

        // Create table with unique name
        let table_name = format!("test_users_{}", std::process::id());
        let create_sql = format!("CREATE TABLE {table_name} (id INTEGER PRIMARY KEY, name TEXT)");
        let result = conn.execute(&create_sql)?;
        assert_eq!(result.row_count(), 0); // Changed from assert_eq!(result, 0)

        // Insert data
        let insert_sql = format!("INSERT INTO {table_name} (id, name) VALUES (1, 'Alice')");
        let result = conn.execute(&insert_sql)?;
        assert_eq!(result.row_count(), 1); // Changed from assert_eq!(result, 1)

        // Query data
        let select_sql = format!("SELECT * FROM {table_name}");
        let result = conn.query(&select_sql)?;
        match result {
            QueryResult::Data(ds) => {
                assert!(!ds.rows.is_empty());
                assert_eq!(ds.columns.len(), 2);
                assert_eq!(ds.rows.len(), 1);
            }
            other => return Err(OxidbError::Execution(format!("Unexpected result: {:?}", other))),
        }

        Ok(())
    }

    #[test]
    fn test_parameterized_queries() -> Result<(), OxidbError> {
        let mut conn = Connection::open_in_memory()?;

        let table_name = format!("param_test_{}", std::process::id());
        let create_sql =
            format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)", table_name);
        conn.execute(&create_sql)?;

        // Test parameterized insert
        let insert_sql = format!("INSERT INTO {} (id, name, age) VALUES (?, ?, ?)", table_name);
        let result = conn.execute_with_params(
            &insert_sql,
            &[
                Value::Integer(9_007_199_254_740_993),
                Value::Text("O’Neil ?".into()),
                Value::Integer(25),
            ],
        )?;
        assert_eq!(result.row_count(), 1);

        // Test parameterized select
        let select_sql = format!("SELECT name, id FROM {table_name} WHERE id = ?");
        let result =
            conn.execute_with_params(&select_sql, &[Value::Integer(9_007_199_254_740_993)])?;
        match result {
            QueryResult::Data(ds) => {
                assert_eq!(ds.columns, ["name", "id"]);
                assert_eq!(ds.rows.len(), 1);
                assert_eq!(
                    ds.rows[0].values,
                    [Value::Text("O’Neil ?".into()), Value::Integer(9_007_199_254_740_993)]
                );
            }
            other => return Err(OxidbError::Execution(format!("Unexpected result: {:?}", other))),
        }

        Ok(())
    }

    #[test]
    fn test_parameterized_unsupported_select_fails_closed() -> Result<(), OxidbError> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute("CREATE TABLE bound_limits (id INTEGER)")?;
        conn.execute("INSERT INTO bound_limits VALUES (NULL)")?;
        let result = conn.execute_with_params(
            "SELECT id FROM bound_limits WHERE id = ? LIMIT 0",
            &[Value::Integer(1)],
        );
        assert_eq!(result?.row_count(), 0);
        let result = conn
            .execute_with_params("SELECT id FROM bound_limits WHERE id = ?", &[Value::Float(1.0)]);
        assert!(matches!(result, Err(OxidbError::NotImplemented { .. })));
        let result = conn
            .execute_with_params("SELECT id FROM bound_limits WHERE id != ?", &[Value::Integer(1)]);
        assert_eq!(result?.row_count(), 0);
        assert_eq!(
            conn.execute_with_params(
                "SELECT id FROM bound_limits WHERE id = ?",
                &[Value::Integer(1)],
            )?
            .row_count(),
            0
        );
        Ok(())
    }

    #[test]
    fn ephemeral_connections_own_distinct_paths_and_clean_up_after_close() -> Result<(), OxidbError>
    {
        let mut first = Connection::open_in_memory()?;
        let mut second = Connection::open_in_memory()?;
        let first_dir = first._temporary_directory.as_ref().unwrap().path().to_owned();
        let second_dir = second._temporary_directory.as_ref().unwrap().path().to_owned();
        assert_ne!(first_dir, second_dir);
        assert_ne!(first_dir.canonicalize()?, second_dir.canonicalize()?);
        for (conn, label) in [(&mut first, "first"), (&mut second, "second")] {
            conn.execute("CREATE TABLE same_table (id INTEGER PRIMARY KEY,name TEXT)")?;
            conn.execute_with_params(
                "INSERT INTO same_table VALUES (?,?)",
                &[Value::Integer(1), Value::Text(label.into())],
            )?;
            conn.persist()?;
        }
        for (dir, conn, label) in
            [(&first_dir, &mut first, "first"), (&second_dir, &mut second, "second")]
        {
            // TempDir can retain a short Windows user name or an alias
            // under /var. Compare the canonical owner and exact file name.
            let stored = conn.executor.store.read().unwrap().file_path().to_path_buf();
            assert_eq!(stored, dir.canonicalize()?.join("rows.db"));
            assert!(stored.is_file());
            assert_eq!(stored.canonicalize()?, dir.join("rows.db").canonicalize()?);
            assert!(dir.join("rows.db.wal").is_file());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(dir)?.permissions().mode() & 0o077, 0);
            }
            assert!(dir.join("oxidb_indexes").is_dir());
            assert_eq!(
                conn.query_all("SELECT name FROM same_table WHERE id=1")?[0].values,
                vec![Value::Text(label.into())]
            );
        }
        drop(first);
        assert!(!first_dir.exists());
        assert!(second_dir.exists());
        assert_eq!(
            second.query_all("SELECT name FROM same_table WHERE id=1")?[0].values,
            vec![Value::Text("second".into())]
        );
        drop(second);
        assert!(!second_dir.exists());
        Ok(())
    }

    #[test]
    fn test_parameterized_legacy_executor_uses_typed_values() -> Result<(), OxidbError> {
        use crate::core::query::executor::ExecutionResult;
        use crate::core::types::DataType;

        let mut conn = Connection::open_in_memory()?;
        conn.execute("CREATE TABLE bound_legacy (id INTEGER, name TEXT)")?;
        let exact = 9_007_199_254_740_993;
        assert_eq!(
            conn.executor.execute_parameterized_statement(
                "INSERT INTO bound_legacy VALUES (?, ?)",
                &[DataType::Integer(exact), DataType::Null],
            )?,
            ExecutionResult::Updated { count: 1 }
        );
        assert_eq!(
            conn.executor.execute_parameterized_statement(
                "SELECT id, name FROM bound_legacy WHERE id = ?",
                &[DataType::Integer(exact)],
            )?,
            ExecutionResult::Query {
                columns: vec!["id".into(), "name".into()],
                rows: vec![vec![DataType::Integer(exact), DataType::Null].into_boxed_slice()],
            }
        );
        Ok(())
    }

    #[test]
    fn test_parameterized_negation_rejected_without_writes() -> Result<(), OxidbError> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute("CREATE TABLE bound_not (id INTEGER PRIMARY KEY, note TEXT)")?;
        conn.execute("INSERT INTO bound_not VALUES (1, NULL)")?;
        for (sql, value) in [
            ("SELECT id FROM bound_not WHERE NOT (note = ?)", Value::Text("old".into())),
            ("UPDATE bound_not SET note = ? WHERE NOT (note = 'old')", Value::Text("new".into())),
            ("DELETE FROM bound_not WHERE id = ? OR NOT (note = 'old')", Value::Integer(2)),
        ] {
            let result = conn.execute_with_params(sql, &[value])?;
            assert_eq!(result.row_count(), 0);
        }
        let row = conn.query_first("SELECT * FROM bound_not")?;
        assert_eq!(row.map(|row| row.values), Some(vec![Value::Integer(1), Value::Null]));
        Ok(())
    }

    #[test]
    fn test_parameterized_mixed_wildcard_rejected() -> Result<(), OxidbError> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute("CREATE TABLE bound_star (id INTEGER, name TEXT)")?;
        conn.execute("INSERT INTO bound_star VALUES (1, 'one')")?;
        let QueryResult::Data(mixed) = conn.execute_with_params(
            "SELECT id, * FROM bound_star WHERE id = ?",
            &[Value::Integer(1)],
        )?
        else {
            panic!("expected query data");
        };
        assert_eq!(mixed.rows.len(), 1);
        assert_eq!(
            mixed.rows[0].values,
            vec![Value::Integer(1), Value::Integer(1), Value::Text("one".into())]
        );
        assert!(matches!(
            conn.execute_with_params("SELECT wrong.* FROM bound_star", &[]),
            Err(OxidbError::InvalidInput { .. })
        ));
        assert_eq!(
            conn.execute_with_params(
                "SELECT * FROM bound_star WHERE id = ?",
                &[Value::Integer(1)],
            )?
            .row_count(),
            1
        );
        Ok(())
    }

    #[test]
    fn public_delete_wrapper_preserves_leased_decimal_admission_and_wal() -> Result<(), OxidbError>
    {
        use crate::core::common::types::Decimal;
        use crate::core::query::commands::{ConditionValue, SqlConditionTree, SqlSimpleCondition};
        use crate::core::query::executor::ExecutionResult;
        use crate::core::types::DataType;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("profile");
        let mut conn = Connection::open_decimal_transactional(&path)?;
        conn.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))")?;
        conn.execute("INSERT INTO samples VALUES (1,1.0000),(2,2.0000)")?;
        let wal = path.join("rows.db.wal");
        let before = std::fs::read(&wal)?;
        let condition = |value| {
            Some(SqlConditionTree::Comparison(SqlSimpleCondition {
                column: "amount".into(),
                operator: ">".into(),
                value: ConditionValue::Literal(value),
            }))
        };
        assert!(conn
            .executor
            .handle_sql_delete("samples".into(), condition(DataType::Integer(1)))
            .is_err());
        assert_eq!(std::fs::read(&wal)?, before);
        let threshold = DataType::Decimal(Decimal::parse_literal("1.00001").unwrap());
        conn.begin_transaction()?;
        let tx = conn.executor.transaction_manager.current_active_transaction_id();
        assert!(matches!(tx,Some(id) if id.0!=0));
        assert_eq!(
            conn.executor.handle_sql_delete("samples".into(), condition(threshold.clone()))?,
            ExecutionResult::Updated { count: 1 }
        );
        assert_eq!(conn.executor.transaction_manager.current_active_transaction_id(), tx);
        assert!(conn.query_first("SELECT id FROM samples WHERE id=2")?.is_none());
        conn.rollback()?;
        assert!(conn.query_first("SELECT id FROM samples WHERE id=2")?.is_some());
        assert_eq!(
            conn.executor.handle_sql_delete("samples".into(), condition(threshold))?,
            ExecutionResult::Updated { count: 1 }
        );
        assert!(conn.executor.transaction_manager.current_active_transaction_id().is_none());
        assert!(conn.query_first("SELECT id FROM samples WHERE id=2")?.is_none());
        assert!(std::fs::read(&wal)?.starts_with(&before));
        drop(conn);
        let mut conn = Connection::open_decimal_transactional(&path)?;
        assert!(conn.query_first("SELECT id FROM samples WHERE id=1")?.is_some());
        assert!(conn.query_first("SELECT id FROM samples WHERE id=2")?.is_none());
        Ok(())
    }
    #[test]
    fn test_parameterized_ast_transaction_uses_one_boundary() -> Result<(), OxidbError> {
        use crate::core::query::commands::Command;
        use crate::core::query::executor::ExecutionResult;
        use crate::core::query::sql::ast::Statement;

        let mut conn = Connection::open_in_memory()?;
        for statement in [Statement::TransactionCommit, Statement::TransactionRollback] {
            assert_eq!(
                conn.executor.execute_command(Command::ParameterizedSql {
                    statement: Statement::TransactionBegin,
                    parameters: Vec::new(),
                })?,
                ExecutionResult::Success,
            );
            let current = conn.executor.transaction_manager.current_active_transaction_id();
            assert!(matches!(current, Some(id) if id.0 != 0));

            assert!(conn
                .executor
                .execute_command(Command::ParameterizedSql {
                    statement: Statement::TransactionBegin,
                    parameters: vec![Value::Integer(1)],
                })
                .is_err());
            assert_eq!(conn.executor.transaction_manager.current_active_transaction_id(), current);

            assert_eq!(
                conn.executor.execute_command(Command::ParameterizedSql {
                    statement,
                    parameters: Vec::new(),
                })?,
                ExecutionResult::Success,
            );
            assert!(conn.executor.transaction_manager.current_active_transaction_id().is_none());
        }
        Ok(())
    }

    #[test]
    fn test_transaction_lifecycle() -> Result<(), OxidbError> {
        let mut conn = Connection::open_in_memory()?;

        let table_name = format!("trans_test_{}", std::process::id());
        let create_sql =
            format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, value TEXT)", table_name);
        conn.execute(&create_sql)?;

        // Test successful transaction
        conn.begin_transaction()?;
        let insert_sql = format!("INSERT INTO {} (id, value) VALUES (1, 'test1')", table_name);
        conn.execute(&insert_sql)?;
        conn.commit()?;

        let select_sql = format!("SELECT * FROM {table_name}");
        let result = conn.query(&select_sql)?;
        // Should have 1 row
        match result {
            QueryResult::Data(ds) => assert_eq!(ds.rows.len(), 1),
            other => return Err(OxidbError::Execution(format!("Unexpected result: {:?}", other))),
        }

        // Test rollback
        conn.begin_transaction()?;
        let insert_sql2 = format!("INSERT INTO {} (id, value) VALUES (2, 'test2')", table_name);
        conn.execute(&insert_sql2)?;
        conn.rollback()?;

        let result = conn.query(&select_sql)?;
        // Should still have 1 row (rollback worked)
        match result {
            QueryResult::Data(ds) => assert_eq!(ds.rows.len(), 1),
            other => return Err(OxidbError::Execution(format!("Unexpected result: {:?}", other))),
        }

        Ok(())
    }

    #[test]
    fn test_convenience_methods() -> Result<(), OxidbError> {
        let mut conn = Connection::open_in_memory()?;

        // Use unique table name to avoid conflicts
        let table_name = format!("conv_test_{}", std::process::id());
        conn.execute(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, name TEXT)", table_name))?;

        let result1 =
            conn.execute(&format!("INSERT INTO {} (id, name) VALUES (1, 'Alice')", table_name))?;
        println!("First INSERT result: {:?}", result1);

        let result2 =
            conn.execute(&format!("INSERT INTO {} (id, name) VALUES (2, 'Bob')", table_name))?;
        println!("Second INSERT result: {:?}", result2);

        // Test basic query operations
        let result = conn.query(&format!("SELECT * FROM {} WHERE id = 1", table_name))?;
        match result {
            QueryResult::Data(ds) => assert_eq!(ds.rows.len(), 1),
            other => return Err(OxidbError::Execution(format!("Unexpected result: {:?}", other))),
        }

        // Test query_all equivalent
        let result = conn.query(&format!("SELECT * FROM {}", table_name))?;
        println!("SELECT * result: {:?}", result);
        match result {
            QueryResult::Data(ds) => {
                println!("Expected 2 rows, got {} rows", ds.rows.len());
                for (i, row) in ds.rows.iter().enumerate() {
                    println!("Row {}: {:?}", i, row);
                }
                assert_eq!(ds.rows.len(), 2);
            }
            other => return Err(OxidbError::Execution(format!("Unexpected result: {:?}", other))),
        }

        let rows =
            conn.execute_update(&format!("UPDATE {table_name} SET name = 'Charlie' WHERE id = 1"))?;
        assert_eq!(rows, 1);
        assert_eq!(
            conn.query_first(&format!("SELECT name FROM {table_name} WHERE id = 1"))?
                .map(|row| row.values),
            Some(vec![Value::Text("Charlie".into())])
        );
        Ok(())
    }

    #[test]
    fn test_indexed_update_uses_exact_table_storage_key() -> Result<(), OxidbError> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute("CREATE TABLE indexed_update (note TEXT, code TEXT PRIMARY KEY)")?;
        conn.execute("CREATE TABLE indexed_update_archive (note TEXT, code TEXT PRIMARY KEY)")?;
        conn.execute("INSERT INTO indexed_update VALUES ('live', 'sample(key)')")?;
        conn.execute("INSERT INTO indexed_update_archive VALUES ('archive', 'sample(key)')")?;

        assert_eq!(
            conn.execute_update(
                "UPDATE indexed_update SET note = 'updated' WHERE code = 'sample(key)'"
            )?,
            1
        );
        assert_eq!(
            conn.execute_update(
                "UPDATE indexed_update SET note = 'incorrect' WHERE code = 'absent'"
            )?,
            0
        );
        for (table, expected) in
            [("indexed_update", "updated"), ("indexed_update_archive", "archive")]
        {
            assert_eq!(
                conn.query_first(&format!("SELECT note FROM {table} WHERE code = 'sample(key)'"))?
                    .map(|row| row.values),
                Some(vec![Value::Text(expected.into())])
            );
        }
        Ok(())
    }

    #[test]
    fn test_parameter_validation() -> Result<(), OxidbError> {
        let mut conn = Connection::open_in_memory()?;

        // Use unique table name to avoid conflicts
        let table_name = format!("val_test_{}", std::process::id());
        conn.execute(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY)", table_name))?;

        // Test too many parameters
        let result = conn.execute_with_params(
            &format!("INSERT INTO {} (id) VALUES (?)", table_name),
            &[Value::Integer(1), Value::Integer(2)],
        );
        assert!(
            matches!(result, Err(OxidbError::InvalidInput { message }) if message == "Expected 1 SQL parameters, received 2")
        );

        // Test too few parameters
        let result = conn.execute_with_params(
            &format!("INSERT INTO {} (id) VALUES (?, ?)", table_name),
            &[Value::Integer(1)],
        );
        assert!(
            matches!(result, Err(OxidbError::InvalidInput { message }) if message == "Expected 2 SQL parameters, received 1")
        );
        assert!(conn.query_all(&format!("SELECT * FROM {table_name}"))?.is_empty());

        Ok(())
    }
}

/// Compatibility layer for legacy examples that expect the old `Oxidb` API.
///
/// This provides a wrapper around the modern `Connection` API to maintain
/// backward compatibility with existing examples and applications.
///
/// For new code, prefer using the `Connection` API directly.
#[derive(Debug)]
pub struct Oxidb {
    connection: Connection,
}

impl Oxidb {
    /// Create a new database connection at the specified path.
    ///
    /// This is a compatibility method for legacy examples.
    /// For new code, use `Connection::open()` instead.
    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self, OxidbError> {
        let connection = Connection::open(path)?;
        Ok(Self { connection })
    }

    /// Execute a SQL query and return the raw execution result.
    ///
    /// This method provides direct access to the `ExecutionResult` enum
    /// used internally, which some legacy examples expect.
    pub fn execute_query_str(
        &mut self,
        sql: &str,
    ) -> Result<crate::core::query::executor::ExecutionResult, OxidbError> {
        // Parse SQL to Command
        let command = parse_query(sql)?;
        self.connection.executor.execute_command(command)
    }

    /// Persist all changes to durable storage.
    ///
    /// This ensures that all pending changes are written to disk
    /// and can survive system crashes.
    pub fn persist(&mut self) -> Result<(), OxidbError> {
        self.connection.persist()
    }
}
