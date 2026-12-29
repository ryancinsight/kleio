// src/core/query/executor/executor.rs
//! Main QueryExecutor implementation

use crate::core::common::types::TransactionId;
use crate::core::common::OxidbError;
use crate::core::indexing::manager::IndexManager;
use crate::core::optimizer::Optimizer;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::transaction::lock_manager::LockManager;
use crate::core::transaction::manager::TransactionManager;
use crate::core::types::Schema;
use crate::core::wal::log_manager::LogManager;
use crate::core::wal::writer::WalWriter;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// Maximum auto-increment value to prevent overflow
pub const MAX_AUTO_INCREMENT_VALUE: i64 = i64::MAX - 1000;

/// Default index name for value storage
pub const DEFAULT_VALUE_INDEX_NAME: &str = "default_value_index";

/// Main query executor that coordinates all database operations
#[derive(Debug)]
pub struct QueryExecutor<S: KeyValueStore<Vec<u8>, Vec<u8>>> {
    /// The underlying key-value store, wrapped for thread-safe access.
    pub(crate) store: Arc<RwLock<S>>,
    /// Manages transactions, including their state and undo/redo logs.
    pub(crate) transaction_manager: TransactionManager,
    /// Manages locks on data to ensure transaction isolation.
    pub(crate) lock_manager: LockManager,
    /// Manages indexes for efficient data retrieval.
    pub(crate) index_manager: Arc<RwLock<IndexManager>>,
    /// Optimizes query plans for more efficient execution.
    pub(crate) optimizer: Optimizer,
    /// Manages the write-ahead log for durability.
    pub(crate) log_manager: Arc<LogManager>,
    /// Tracks the next auto-increment value for each table.column combination
    pub(crate) auto_increment_state: HashMap<String, i64>,
    pub(crate) poisoned: bool,
    pub(crate) physical_authority: bool,
    pub(crate) decimal_profile: bool,
    pub(crate) decimal_catalog_mode: bool,
    pub(crate) sql_parity_profile: bool,
    pub(super) prepared: HashMap<String, super::relational::Prepared>,
    pub(crate) aborted_tx_mode: bool,
    pub(crate) tx_aborted: bool,
    pub(super) deferred_check: std::sync::atomic::AtomicBool,
    pub(crate) savepoints: Vec<super::savepoints::SavepointState>,
    pub(crate) savepoint_undo: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    pub(crate) index_cache_valid: bool,
    pub(crate) decimal_catalog: Option<super::decimal_catalog::DecimalCatalog>,
    // Identity of this one leased executor, not a persisted index field.
    decimal_catalog_owner: Option<Arc<()>>,
}

impl<S: KeyValueStore<Vec<u8>, Vec<u8>>> QueryExecutor<S> {
    /// Create a legacy QueryExecutor instance.
    pub fn new(
        store: S,
        index_base_path: PathBuf,
        wal_writer: WalWriter,
        log_manager: Arc<LogManager>,
    ) -> Result<Self, OxidbError> {
        let mut manager = TransactionManager::new(wal_writer, log_manager.clone());
        let (committed, next) = store.recovered_transactions();
        manager.initialize_physical_epoch(committed, next);
        manager.add_committed_tx_id(TransactionId(0));
        Self::construct(store, index_base_path, manager, log_manager, false, false, false, false)
    }

    pub(crate) fn new_external(
        store: S,
        index_base_path: PathBuf,
        log_manager: Arc<LogManager>,
        decimal_profile: bool,
        decimal_catalog_mode: bool,
    ) -> Result<Self, OxidbError> {
        let mut manager = TransactionManager::new_external(log_manager.clone());
        let (committed, next) = store.recovered_transactions();
        manager.initialize_physical_epoch(committed, next);
        Self::construct(
            store,
            index_base_path,
            manager,
            log_manager,
            true,
            decimal_profile,
            decimal_catalog_mode,
            false,
        )
    }

    pub(crate) fn new_external_parity(
        store: S,
        index_base_path: PathBuf,
        log_manager: Arc<LogManager>,
    ) -> Result<Self, OxidbError> {
        let mut manager = TransactionManager::new_external(log_manager.clone());
        let (committed, next) = store.recovered_transactions();
        manager.initialize_physical_epoch(committed, next);
        Self::construct(store, index_base_path, manager, log_manager, true, true, false, true)
    }

    #[expect(clippy::too_many_arguments)]
    fn construct(
        mut store: S,
        index_base_path: PathBuf,
        transaction_manager: TransactionManager,
        log_manager: Arc<LogManager>,
        physical_authority: bool,
        decimal_profile: bool,
        decimal_catalog_mode: bool,
        sql_parity_profile: bool,
    ) -> Result<Self, OxidbError> {
        let recovered = if !physical_authority && store.supports_physical_decisions() {
            let committed = transaction_manager
                .get_committed_tx_ids_snapshot()
                .into_iter()
                .map(|id| id.0)
                .collect();
            match super::legacy_indexes::recover(&store, index_base_path.clone(), &committed) {
                Ok(indexes) => indexes,
                Err(error) => {
                    store.preserve_original_on_failed_open();
                    return Err(error);
                }
            }
        } else {
            None
        };
        let mut index_manager = match recovered {
            Some(indexes) => indexes,
            None => IndexManager::new_with_auto_discovery(index_base_path, !physical_authority)?,
        };
        if index_manager.get_index(DEFAULT_VALUE_INDEX_NAME).is_none() {
            if physical_authority {
                index_manager.create_empty_hash_index(DEFAULT_VALUE_INDEX_NAME.into())?;
            } else {
                index_manager.create_index(DEFAULT_VALUE_INDEX_NAME.into(), "hash")?;
            }
        }
        let mut executor = Self {
            store: Arc::new(RwLock::new(store)),
            transaction_manager,
            lock_manager: LockManager::new(),
            optimizer: Optimizer::new(),
            index_manager: Arc::new(RwLock::new(index_manager)),
            log_manager,
            auto_increment_state: HashMap::new(),
            poisoned: false,
            physical_authority,
            decimal_profile,
            decimal_catalog_mode,
            sql_parity_profile,
            prepared: HashMap::new(),
            aborted_tx_mode: sql_parity_profile,
            tx_aborted: false,
            deferred_check: std::sync::atomic::AtomicBool::new(false),
            savepoints: Vec::new(),
            savepoint_undo: Vec::new(),
            index_cache_valid: true,
            decimal_catalog: None,
            decimal_catalog_owner: decimal_catalog_mode.then(|| Arc::new(())),
        };
        executor.load_auto_increment_state()?;
        if physical_authority {
            executor.rebuild_primary_indexes()?;
            if decimal_catalog_mode {
                executor.decimal_catalog = executor.prepare_decimal_catalog(0)?;
            }
        }
        Ok(executor)
    }
    pub(super) fn decimal_catalog_owner(&self) -> Result<&Arc<()>, OxidbError> {
        self.decimal_catalog_owner.as_ref().ok_or_else(|| {
            OxidbError::Storage("Decimal catalog lease identity is unavailable".into())
        })
    }

    /// Load auto-increment state from storage
    fn load_auto_increment_state(&mut self) -> Result<(), OxidbError> {
        let committed: std::collections::HashSet<u64> = self
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        let rows = self
            .store
            .read()
            .map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?
            .scan_visible(0, &committed)?;
        let mut schemas = std::collections::BTreeMap::new();
        for (key, bytes) in &rows {
            if let Some(rest) = key.strip_prefix(b"schema:") {
                if let (Ok(name), Ok(schema)) =
                    (std::str::from_utf8(rest), serde_json::from_slice::<Schema>(bytes))
                {
                    schemas.insert(name.to_owned(), schema);
                }
            }
        }
        for (key, bytes) in &rows {
            if key.starts_with(b"schema:")
                || key.starts_with(b"sys:seq:")
                || key.starts_with(b"sys:index:")
            {
                continue;
            }
            if let Ok(Some((table, values))) =
                super::constraints::decode_parity_row(key, bytes, &schemas)
            {
                for (col, val) in schemas[table].columns.iter().zip(&values) {
                    if col.is_auto_increment || col.sequence.is_some() {
                        if let crate::core::types::DataType::Integer(id) = val {
                            let k = format!("{table}.{}", col.name);
                            let cur = self.auto_increment_state.get(&k).copied().unwrap_or(0);
                            if *id > cur {
                                self.auto_increment_state.insert(k, *id);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Get the next auto-increment value for a table column
    pub(crate) fn next_auto_increment(&mut self, table_column: &str) -> Result<i64, OxidbError> {
        let current = self.auto_increment_state.get(table_column).copied().unwrap_or(0);
        let next = current + 1;

        if next > MAX_AUTO_INCREMENT_VALUE {
            return Err(OxidbError::AutoIncrementOverflow {
                table_column: table_column.to_string(),
                max_value: MAX_AUTO_INCREMENT_VALUE,
            });
        }

        self.auto_increment_state.insert(table_column.to_string(), next);
        Ok(next)
    }

    /// Reset auto-increment value for a table column
    #[allow(dead_code)] // Used in tests
    pub(crate) fn reset_auto_increment(
        &mut self,
        table_column: &str,
        value: i64,
    ) -> Result<(), OxidbError> {
        if !(0..=MAX_AUTO_INCREMENT_VALUE).contains(&value) {
            return Err(OxidbError::InvalidAutoIncrementValue {
                value,
                max_allowed: MAX_AUTO_INCREMENT_VALUE,
            });
        }

        self.auto_increment_state.insert(table_column.to_string(), value);
        Ok(())
    }

    /// Get current auto-increment value for a table column
    #[allow(dead_code)] // Used in tests
    pub(crate) fn get_auto_increment(&self, table_column: &str) -> i64 {
        self.auto_increment_state.get(table_column).copied().unwrap_or(0)
    }

    /// Persist all data and indexes to disk
    pub fn persist(&mut self) -> Result<(), OxidbError> {
        self.persist_store()?;
        if self.physical_authority {
            return Ok(());
        }

        // Persist indexes
        self.index_manager
            .read()
            .map_err(|e| {
                OxidbError::LockTimeout(format!(
                    "Failed to acquire read lock on index manager for persist: {e}"
                ))
            })?
            .save_all_indexes()
    }

    /// Get the index base path
    pub fn index_base_path(&self) -> Result<PathBuf, OxidbError> {
        Ok(self
            .index_manager
            .read()
            .map_err(|e| OxidbError::LockTimeout(format!("Failed to acquire read lock: {e}")))?
            .base_path())
    }

    /// Generate a schema key for the given table name
    pub fn schema_key(table_name: &str) -> Vec<u8> {
        format!("schema:{}", table_name).into_bytes()
    }

    /// Get table schema from storage
    pub fn get_table_schema(&self, table_name: &str) -> Result<Option<Arc<Schema>>, OxidbError> {
        let schema_key = Self::schema_key(table_name);

        match self.get(&schema_key)? {
            Some(schema_bytes) => {
                let schema: Schema =
                    serde_json::from_slice(&schema_bytes).map_err(OxidbError::Json)?;
                Ok(Some(Arc::new(schema)))
            }
            None => Ok(None),
        }
    }

    /// Store table schema in storage
    pub fn store_table_schema(
        &mut self,
        table_name: &str,
        schema: &Schema,
    ) -> Result<(), OxidbError> {
        let schema_key = Self::schema_key(table_name);
        let schema_bytes = serde_json::to_vec(schema).map_err(OxidbError::Json)?;

        // Use a simple transaction for schema storage
        let tx = crate::core::transaction::Transaction::new(TransactionId(0));
        let lsn: crate::core::common::types::Lsn = 0;
        super::savepoints::record_before_image(self, &schema_key)?;

        let mut store = self.store.write().map_err(|e| {
            OxidbError::LockTimeout(format!("Failed to acquire write lock on store: {e}"))
        })?;

        store.put(schema_key, schema_bytes, &tx, lsn)?;
        Ok(())
    }

    /// Simple wrapper for key-value retrieval with current transaction context
    pub fn get(&self, key: &Vec<u8>) -> Result<Option<Vec<u8>>, OxidbError> {
        let store = self.store.read().map_err(|e| {
            OxidbError::LockTimeout(format!("Failed to acquire read lock on store: {e}"))
        })?;

        // Use committed transaction set for visibility
        let committed_tx_ids: std::collections::HashSet<u64> = self
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        let snapshot =
            self.transaction_manager.current_active_transaction_id().map_or(0, |id| id.0);
        store.get(key, snapshot, &committed_tx_ids)
    }

    /// Simple wrapper for key-value storage with current transaction context  
    pub fn set(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), OxidbError> {
        let tx = self.transaction_manager.get_active_transaction().map_or_else(
            || crate::core::transaction::Transaction::new(TransactionId(0)),
            crate::core::transaction::Transaction::clone_for_store,
        );
        if self.physical_authority && tx.id.0 == 0 {
            return Err(OxidbError::NoActiveTransaction);
        }
        // Preserve the legacy tx0 data-record contract, but explicit writes
        // must be associated with the transaction that can commit/abort them.
        super::savepoints::record_before_image(self, &key)?;
        let lsn = if tx.id.0 == 0 { 0 } else { self.log_manager.allocate_physical::<false>()? };
        self.store
            .write()
            .map_err(|e| OxidbError::LockTimeout(format!("store write: {e}")))?
            .put(key, value, &tx, lsn)
    }
    /// Reconstruct indexes from canonical profile schema/PK rows
    /// are admitted, and no stale on-disk index contents are trusted.
    pub(crate) fn rebuild_primary_indexes(&mut self) -> Result<(), OxidbError> {
        use super::profile_rows::{collect_profile_schemas_flags, decode_profile_row};
        use crate::core::common::serialization::serialize_data_type;
        use crate::core::types::DataType;
        let committed = self
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        let rows = self
            .store
            .read()
            .map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?
            .scan_visible(0, &committed)?;
        let path = self.index_base_path()?;
        let mut indexes = IndexManager::new_with_auto_discovery(path, false)?;
        indexes.create_empty_hash_index(DEFAULT_VALUE_INDEX_NAME.into())?;
        let schemas = collect_profile_schemas_flags(
            rows.iter().map(|(k, v)| (k.as_slice(), v.as_slice())),
            self.decimal_profile,
            self.sql_parity_profile,
        )?;
        for (table, schema) in &schemas {
            if self.sql_parity_profile {
                for col in schema.columns.iter().filter(|c| c.is_primary_key || c.is_unique) {
                    indexes.create_empty_hash_index(format!("idx_{table}_{}", col.name))?;
                }
                continue;
            }
            let col = schema
                .columns
                .iter()
                .find(|col| col.is_primary_key)
                .ok_or_else(|| OxidbError::Storage("missing primary key schema".into()))?;
            indexes.create_empty_hash_index(format!("idx_{}_{}", table, col.name))?;
        }
        for (key, bytes) in &rows {
            if key.starts_with(b"schema:")
                || key.starts_with(b"sys:seq:")
                || key.starts_with(b"sys:index:")
                || (self.decimal_catalog_mode && key == super::decimal_catalog::CATALOG_KEY)
            {
                continue;
            }
            if self.sql_parity_profile {
                if let Some((table, values)) =
                    super::constraints::decode_parity_row(key, bytes, &schemas)?
                {
                    let schema = &schemas[table];
                    for (col, val) in schema.columns.iter().zip(&values) {
                        if (col.is_primary_key || col.is_unique) && *val != DataType::Null {
                            indexes.insert_into_index(
                                &format!("idx_{table}_{}", col.name),
                                &serialize_data_type(val)?,
                                key,
                            )?;
                        }
                        if col.sequence.is_some() || col.is_auto_increment {
                            if let DataType::Integer(id) = val {
                                let k = format!("{table}.{}", col.name);
                                let cur = self.auto_increment_state.get(&k).copied().unwrap_or(0);
                                if *id > cur {
                                    self.auto_increment_state.insert(k, *id);
                                }
                            }
                        }
                    }
                    continue;
                }
                continue;
            }
            let (table, pk, _) = decode_profile_row(key, bytes, &schemas)?;
            let col = schemas
                .get(table)
                .and_then(|schema| schema.columns.iter().find(|col| col.is_primary_key))
                .ok_or_else(|| OxidbError::Storage("missing primary key schema".into()))?;
            indexes.insert_into_index(
                &format!("idx_{}_{}", table, col.name),
                &serialize_data_type(&DataType::Integer(pk))?,
                key,
            )?;
        }
        *self
            .index_manager
            .write()
            .map_err(|e| OxidbError::LockTimeout(format!("index write: {e}")))? = indexes;
        Ok(())
    }
    /// Persist data to disk - wrapper for store persistence
    pub fn persist_store(&self) -> Result<(), OxidbError> {
        if self.poisoned {
            return Err(OxidbError::Storage("authority outcome uncertain; reopen".into()));
        }
        if self
            .transaction_manager
            .current_active_transaction_id()
            .is_some_and(|id| self.physical_authority || id.0 != 0)
        {
            return Err(OxidbError::Transaction("Cannot persist an active transaction".into()));
        }
        // Serialise publication with mutations and other checkpoint attempts.
        self.store
            .try_write()
            .map_err(|error| match error {
                std::sync::TryLockError::WouldBlock => {
                    OxidbError::LockConflict { message: "Store busy during checkpoint".into() }
                }
                std::sync::TryLockError::Poisoned(_) => {
                    OxidbError::Lock("Checkpoint store poisoned".into())
                }
            })?
            .checkpoint()
    }

    /// Store row data in the key-value store
    pub fn store_row_data(
        &mut self,
        key: Vec<u8>,
        data: &crate::core::types::DataType,
    ) -> Result<(), OxidbError> {
        use crate::core::common::serialization::serialize_data_type;
        let serialized_data = serialize_data_type(data)?;
        self.set(key, serialized_data)
    }

    /// Handle SQL DELETE operations
    pub fn handle_sql_delete(
        &mut self,
        table_name: String,
        condition: Option<crate::core::query::commands::SqlConditionTree>,
    ) -> Result<crate::core::query::executor::types::ExecutionResult, OxidbError> {
        // Public SQL entry points must run admission and own exactly one
        // transaction boundary. The private dispatcher calls handle_delete.
        self.execute_command(crate::core::query::commands::Command::SqlDelete {
            table_name,
            condition,
        })
    }

    /// Parse and bind a SQL statement, then execute the resulting typed command.
    pub fn execute_parameterized_statement(
        &mut self,
        statement: &str,
        parameters: &[crate::core::types::DataType],
    ) -> Result<crate::core::query::executor::types::ExecutionResult, OxidbError> {
        let command = if self.decimal_profile {
            let mut ast =
                crate::core::query::parser::parse_decimal_statement(statement, parameters.len())?;
            self.bind_decimal_literals(&mut ast)?;
            crate::core::query::sql::translator::translate_bound_ast_mode(ast, parameters, true)?
        } else if self.physical_authority {
            crate::core::query::parser::parse_query_with_params_transactional(
                statement, parameters,
            )?
        } else {
            crate::core::query::parser::parse_query_with_params(statement, parameters)?
        };
        self.execute_command(command)
    }

    /// Check constraints against visible row data, never against possibly stale
    /// derived index files. Canonical integer locators are checked directly;
    /// secondary uniqueness uses the exact table namespace.
    pub fn check_uniqueness(
        &mut self,
        table_name: &str,
        column_name: &str,
        value: &crate::core::types::DataType,
        exclude_key: Option<&Vec<u8>>,
    ) -> Result<bool, OxidbError> {
        use crate::core::common::types::ColumnType;
        use crate::core::types::DataType;
        let schema = self
            .get_table_schema(table_name)?
            .ok_or_else(|| OxidbError::TableNotFound(table_name.into()))?;
        let column = schema
            .columns
            .iter()
            .find(|c| c.name == column_name)
            .ok_or_else(|| OxidbError::ConstraintViolation("Unknown UNIQUE column".into()))?;
        let Some(primary) = schema.columns.iter().find(|c| c.is_primary_key) else {
            return Err(OxidbError::NotImplemented {
                feature: "UNIQUE requires a recoverable primary row locator".into(),
            });
        };
        let violation = || {
            OxidbError::ConstraintViolation(format!(
                "UNIQUE constraint failed: {table_name}.{column_name}"
            ))
        };
        if !super::utils::unambiguous_legacy_namespace(table_name, &primary.name) {
            return Err(OxidbError::NotImplemented {
                feature: "Ambiguous legacy SQL namespace; use a reviewed migration".into(),
            });
        }
        if column.is_primary_key {
            if !super::profile_rows::profile_value_matches(&column.data_type, value)
                || value == &DataType::Null
            {
                return Err(violation());
            }
            // Text keys may collide under the historical codec; never overwrite
            // an occupied locator, even if its stored type/value differs.
            let key = super::utils::legacy_sql_primary_key(table_name, column_name, value);
            super::utils::validate_primary_locator(table_name, primary, value, &key)?;
            if exclude_key != Some(&key) && self.get(&key)?.is_some() {
                return Err(violation());
            }
            return Ok(true);
        }
        if value == &DataType::Null {
            return Ok(true);
        }
        if primary.data_type != ColumnType::Integer
            || !super::profile_rows::profile_value_matches(&column.data_type, value)
        {
            return Err(OxidbError::NotImplemented {
                feature: "Secondary UNIQUE requires a canonical integer primary key; migrate the legacy database".into(),
            });
        }
        let snapshot =
            self.transaction_manager.current_active_transaction_id().map_or(0, |id| id.0);
        let committed = self
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        let prefix = format!("{table_name}_pk_");
        let store =
            self.store.read().map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?;
        let schemas =
            std::collections::BTreeMap::from([(table_name.to_owned(), schema.as_ref().clone())]);
        let column_index =
            schema.columns.iter().position(|col| col.name == column_name).ok_or_else(violation)?;
        for (key, bytes) in store.scan_visible(snapshot, &committed)? {
            if !key.starts_with(prefix.as_bytes()) {
                continue;
            }
            let (_, _, values) = super::profile_rows::decode_profile_row(&key, &bytes, &schemas)?;
            if exclude_key != Some(&key) && values.get(column_index) == Some(value) {
                return Err(violation());
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::storage::engine::SimpleFileKvStore;
    use tempfile::TempDir;

    fn create_test_executor() -> (QueryExecutor<SimpleFileKvStore>, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let store_path = temp_dir.path().join("test.db");
        let index_path = temp_dir.path().join("indexes");
        let wal_path = temp_dir.path().join("wal.log");

        let store = SimpleFileKvStore::new(store_path).unwrap();
        let wal_config = crate::core::wal::writer::WalWriterConfig::default();
        let wal_writer = WalWriter::new(wal_path, wal_config);
        let log_manager = Arc::new(LogManager::new());

        let executor = QueryExecutor::new(store, index_path, wal_writer, log_manager).unwrap();
        (executor, temp_dir)
    }

    #[test]
    fn foreign_or_missing_index_locator_cannot_update_or_delete_another_row() {
        use crate::core::common::serialization::serialize_data_type;
        use crate::core::types::DataType;
        let (mut exec, _dir) = create_test_executor();
        for sql in [
            "CREATE TABLE a (id INTEGER PRIMARY KEY,name TEXT)",
            "CREATE TABLE ab (id INTEGER PRIMARY KEY,name TEXT)",
            "INSERT INTO a VALUES (1,'source')",
            "INSERT INTO ab VALUES (1,'other')",
        ] {
            exec.execute_command(crate::core::query::parser::parse_query(sql).unwrap()).unwrap();
        }
        let index_key = serialize_data_type(&DataType::Integer(1)).unwrap();
        let foreign =
            super::super::utils::legacy_sql_primary_key("ab", "id", &DataType::Integer(1));
        exec.index_manager
            .read()
            .unwrap()
            .insert_into_index("idx_a_id", &index_key, &foreign)
            .unwrap();
        for sql in ["UPDATE a SET name='wrong' WHERE id=1", "DELETE FROM a WHERE id=1"] {
            assert!(exec
                .execute_command(crate::core::query::parser::parse_query(sql).unwrap())
                .is_err());
        }
        assert!(exec.get(&foreign).unwrap().is_some());
        let bytes = exec
            .get(&super::super::utils::legacy_sql_primary_key("a", "id", &DataType::Integer(1)))
            .unwrap()
            .unwrap();
        let DataType::Map(row) =
            crate::core::common::serialization::deserialize_data_type(&bytes).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(row.0.get(b"name".as_slice()), Some(&DataType::String("source".into())));
        exec.index_manager
            .read()
            .unwrap()
            .delete_from_index("idx_a_id", &index_key, Some(&foreign))
            .unwrap();
        let missing = super::super::utils::legacy_sql_primary_key("a", "id", &DataType::Integer(2));
        let missing_value = serialize_data_type(&DataType::Integer(2)).unwrap();
        exec.index_manager
            .read()
            .unwrap()
            .insert_into_index("idx_a_id", &missing_value, &missing)
            .unwrap();
        assert!(exec
            .execute_command(
                crate::core::query::parser::parse_query("DELETE FROM a WHERE id=2").unwrap()
            )
            .is_err());
    }
    #[test]
    fn public_sql_delete_cannot_bypass_admission_or_transaction() {
        use crate::core::common::types::Decimal;
        use crate::core::query::commands::{ConditionValue, SqlConditionTree, SqlSimpleCondition};
        use crate::core::types::DataType;
        let (mut executor, _dir) = create_test_executor();
        for sql in [
            "CREATE TABLE safe (id INTEGER PRIMARY KEY, amount INTEGER)",
            "INSERT INTO safe VALUES (1,10)",
        ] {
            executor
                .execute_command(crate::core::query::parser::parse_query(sql).unwrap())
                .unwrap();
        }
        let key = super::super::utils::legacy_sql_primary_key("safe", "id", &DataType::Integer(1));
        let before = executor.get(&key).unwrap().unwrap();
        let predicate = |value| {
            Some(SqlConditionTree::Comparison(SqlSimpleCondition {
                column: "id".into(),
                operator: "=".into(),
                value: ConditionValue::Literal(value),
            }))
        };
        assert!(executor
            .handle_sql_delete(
                "safe".into(),
                predicate(DataType::Decimal(Decimal::parse_literal("1.0").unwrap()))
            )
            .is_err());
        assert_eq!(executor.get(&key).unwrap(), Some(before.clone()));
        executor.execute_command(crate::core::query::commands::Command::BeginTransaction).unwrap();
        executor.handle_sql_delete("safe".into(), predicate(DataType::Integer(1))).unwrap();
        assert!(executor.get(&key).unwrap().is_none());
        executor
            .execute_command(crate::core::query::commands::Command::RollbackTransaction)
            .unwrap();
        assert_eq!(executor.get(&key).unwrap(), Some(before));
        executor.handle_sql_delete("safe".into(), predicate(DataType::Integer(1))).unwrap();
        assert!(executor.get(&key).unwrap().is_none());
        drop(executor);
    }
    #[test]
    fn public_command_processor_cannot_bypass_decimal_admission() {
        use crate::core::common::types::{ColumnDef, ColumnType, DecimalType};
        use crate::core::query::commands::Command;
        use crate::core::query::executor::processors::CommandProcessor;
        use crate::core::types::DataType;
        let (mut executor, _dir) = create_test_executor();
        let spec = DecimalType::new(20, 4).unwrap();
        let command = Command::CreateTable {
            table_name: "unsafeDecimal".into(),
            columns: vec![
                ColumnDef::primary_key("id".into(), ColumnType::Integer),
                ColumnDef::new("amount".into(), ColumnType::Decimal(spec), false),
            ],
            if_not_exists: false,
        };
        assert!(command.process(&mut executor).is_err());
        assert!(executor.get_table_schema("unsafeDecimal").unwrap().is_none());
        let create = crate::core::query::parser::parse_query(
            "CREATE TABLE safe (id INTEGER PRIMARY KEY, amount INTEGER)",
        )
        .unwrap();
        create.process(&mut executor).unwrap();
        let insert = Command::SqlInsert {
            table_name: "safe".into(),
            columns: None,
            values: crate::core::query::row_batch::RowBatch::from_single(vec![
                DataType::Integer(1),
                DataType::Decimal(spec.parse_exact("1.0000").unwrap()),
            ]),
        };
        assert!(insert.process(&mut executor).is_err());
        assert!(executor
            .get(&super::super::utils::legacy_sql_primary_key("safe", "id", &DataType::Integer(1)))
            .unwrap()
            .is_none());
        drop(executor);
        drop(_dir);
    }
    #[test]
    fn tx0_update_rollback_restores_the_committed_row() {
        use crate::core::query::parser::parse_query;
        use crate::core::types::DataType;

        let (mut exec, _dir) = create_test_executor();
        for sql in [
            "CREATE TABLE items (id INTEGER PRIMARY KEY, amount INTEGER)",
            "INSERT INTO items VALUES (1,10)",
            "INSERT INTO items VALUES (2,20)",
        ] {
            exec.execute_command(parse_query(sql).unwrap()).unwrap();
        }
        use super::super::utils::legacy_sql_primary_key;
        let key = |id| legacy_sql_primary_key("items", "id", &DataType::Integer(id));
        let original = exec.get(&key(1)).unwrap().unwrap();
        let other = exec.get(&key(2)).unwrap().unwrap();

        // Hold the implicit transaction open to exercise its error path deterministically.
        exec.transaction_manager.begin_transaction_with_id(TransactionId(0)).unwrap();
        let first = "UPDATE items SET amount=11 WHERE id=1";
        let second = "UPDATE items SET amount=12 WHERE id=1";
        for sql in [first, second] {
            exec.execute_command(parse_query(sql).unwrap()).unwrap();
            assert_ne!(exec.get(&key(1)).unwrap().unwrap(), original);
        }
        exec.handle_rollback_transaction().unwrap();
        assert_eq!(exec.get(&key(1)).unwrap(), Some(original));
        assert_eq!(exec.get(&key(2)).unwrap(), Some(other));
    }

    #[test]
    fn test_executor_creation() {
        let (_executor, _temp_dir) = create_test_executor();
        // If we get here without panicking, the test passes
    }

    #[test]
    fn test_auto_increment() {
        let (mut executor, _temp_dir) = create_test_executor();

        // Test initial value
        assert_eq!(executor.get_auto_increment("users.id"), 0);

        // Test increment
        let next = executor.next_auto_increment("users.id").unwrap();
        assert_eq!(next, 1);
        assert_eq!(executor.get_auto_increment("users.id"), 1);

        // Test another increment
        let next = executor.next_auto_increment("users.id").unwrap();
        assert_eq!(next, 2);

        // Test reset
        executor.reset_auto_increment("users.id", 100).unwrap();
        assert_eq!(executor.get_auto_increment("users.id"), 100);

        let next = executor.next_auto_increment("users.id").unwrap();
        assert_eq!(next, 101);
    }

    #[test]
    fn test_auto_increment_overflow() {
        let (mut executor, _temp_dir) = create_test_executor();

        // Set to near maximum
        executor.reset_auto_increment("test.id", MAX_AUTO_INCREMENT_VALUE).unwrap();

        // This should fail due to overflow protection
        let result = executor.next_auto_increment("test.id");
        assert!(result.is_err());
    }

    #[test]
    fn test_invalid_auto_increment_reset() {
        let (mut executor, _temp_dir) = create_test_executor();

        // Test negative value
        let result = executor.reset_auto_increment("test.id", -1);
        assert!(result.is_err());

        // Test overflow value
        let result = executor.reset_auto_increment("test.id", MAX_AUTO_INCREMENT_VALUE + 1);
        assert!(result.is_err());
    }
}
