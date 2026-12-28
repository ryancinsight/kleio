use super::{ExecutionResult, QueryExecutor};
use crate::core::common::types::TransactionId;
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::transaction::Transaction;

impl<S: KeyValueStore<Vec<u8>, Vec<u8>>> QueryExecutor<S> {
    /* Legacy method - commented out to enforce SQL-only API
    pub(crate) fn handle_find_by_index(...) -> ...
    */

    /// Handles the creation of a new table.
    /// This involves storing the table's schema and creating any necessary indexes
    /// for primary or unique keys defined in the schema.
    pub(crate) fn handle_create_table(
        &mut self,
        table_name: String,
        columns: Vec<crate::core::types::schema::ColumnDef>,
        if_not_exists: bool,
    ) -> Result<ExecutionResult, OxidbError> {
        let schema_key = Self::schema_key(&table_name); // Use helper from QueryExecutor in mod.rs

        let table_exists = self.get_table_schema(&table_name)?.is_some();
        if table_exists && !if_not_exists {
            return Err(OxidbError::AlreadyExists { name: format!("Table '{table_name}'") });
        }

        if columns.iter().filter(|col| col.is_primary_key).count() > 1 {
            return Err(OxidbError::NotImplemented {
                feature: "Composite legacy primary keys require a reviewed migration".into(),
            });
        }
        // The old index naming convention is not injective when identifiers
        // contain underscores. Reject collisions before writing any schema.
        let mut names = std::collections::HashSet::new();
        for col in &columns {
            if !super::utils::unambiguous_legacy_column(&table_name, &col.name)
                || (col.is_primary_key
                    && !super::utils::unambiguous_legacy_namespace(&table_name, &col.name))
                || !names.insert(&col.name)
            {
                return Err(OxidbError::ConstraintViolation(
                    "Ambiguous or duplicate SQL identifier".into(),
                ));
            }
        }
        if table_exists {
            return Ok(ExecutionResult::Success);
        }
        let manager = self
            .index_manager
            .read()
            .map_err(|e| OxidbError::LockTimeout(format!("index read: {e}")))?;
        for col in &columns {
            if (col.is_primary_key || col.is_unique)
                && manager.get_index(&format!("idx_{table_name}_{}", col.name)).is_some()
            {
                return Err(OxidbError::ConstraintViolation(
                    "SQL index namespace already occupied".into(),
                ));
            }
        }
        drop(manager);
        let schema_to_store = crate::core::types::schema::Schema::new(columns);

        // Serialize the Schema object. Assuming JSON serialization for now.
        let serialized_schema = serde_json::to_vec(&schema_to_store).map_err(|e| {
            OxidbError::Serialization(format!(
                "Failed to serialize schema for table '{table_name}': {e}"
            ))
        })?;

        // Use a system transaction (ID 0) for DDL operations like schema storage.
        // LSN generation for DDL is also important.
        let _system_tx = Transaction::new(TransactionId(0));
        let lsn = self.log_manager.allocate_physical::<false>()?;

        // The schema itself is stored as a Vec<u8> value.
        // The `handle_insert` is for DataType values, so use store.put directly.
        // Use the current transaction context (which will be Tx0 if auto-committing)
        let current_tx = self.transaction_manager.get_active_transaction().map_or_else(
            || Transaction::new(TransactionId(0)),
            crate::core::transaction::Transaction::clone_for_store,
        ); // Fallback to new Tx0 if somehow none (should be set by execute_command)

        // Ensure prev_lsn is updated for the active transaction (likely Tx0)
        if let Some(active_tx_mut) = self.transaction_manager.get_active_transaction_mut() {
            active_tx_mut.prev_lsn = lsn;
        }

        super::savepoints::record_before_image(self, &schema_key)?;
        self.store
            .write()
            .map_err(|e| {
                OxidbError::LockTimeout(format!(
                    "Failed to acquire write lock on store for create table: {e}"
                ))
            })?
            .put(
                schema_key,
                serialized_schema,
                &current_tx, // Use current_tx (which would be Tx0 in auto-commit)
                lsn,
            )?;

        // Iterate through columns to create indexes for primary key or unique columns
        for col_def in &schema_to_store.columns {
            if col_def.is_primary_key || col_def.is_unique {
                let index_name = format!("idx_{}_{}", table_name, col_def.name);
                // Using "hash" as the index type for simplicity, good for exact lookups.
                // The actual index implementation (e.g., BTree, Hash) would be determined by
                // the string passed here and handled by the IndexManager.
                let mut manager = self.index_manager.write().map_err(|e| {
                    OxidbError::LockTimeout(format!(
                        "Failed to acquire write lock on index manager for create index: {e}"
                    ))
                })?;
                let result = if self.physical_authority {
                    manager.create_empty_hash_index(index_name.clone())
                } else {
                    manager.create_index(index_name.clone(), "hash")
                };
                match result {
                    // Acquire write lock
                    Ok(()) => {}
                    Err(OxidbError::Index(msg)) if msg.contains("already exists") => {
                        // This case might occur if an index with the same name somehow exists.
                        // For CREATE TABLE, this should ideally not happen if table names are unique
                        // and index naming convention is followed.
                        // We can choose to ignore this error or propagate it.
                        // For now, let's print a warning and continue, as the goal is to have the index.
                        eprintln!("[Executor::handle_create_table] Warning: Index '{index_name}' already exists. Assuming it's usable.");
                    }
                    Err(e) => {
                        // For other errors during index creation, propagate them.
                        return Err(OxidbError::Index(format!(
                            "Failed to create index '{}' for table '{}', column '{}': {}",
                            index_name, table_name, col_def.name, e
                        )));
                    }
                }
            }
        }

        // TODO: Persist schema changes and new index metadata immediately or rely on normal WAL/persist cycle?
        // For simplicity now, rely on normal cycle. Critical DDL might force persist.
        // IndexManager::create_index typically handles its own persistence for index metadata.

        // Auto-commit logic is now handled by QueryExecutor::execute_command wrapper.
        // No need for explicit commit logging to store's WAL here.
        // The wrapper will call handle_commit_transaction, which calls transaction_manager.commit_transaction(),
        // which logs LogRecord::CommitTransaction to TM's WAL.

        Ok(ExecutionResult::Success)
    }

    /// Handles dropping a table.
    /// This removes the table's schema, drops associated indexes, and deletes table data.
    pub(crate) fn handle_drop_table(
        &mut self,
        table_name: String,
        if_exists: bool,
    ) -> Result<ExecutionResult, OxidbError> {
        // 1. Check if table exists (get schema)
        let schema_arc_opt = self.get_table_schema(&table_name)?;

        let schema_arc = match schema_arc_opt {
            Some(s) => s,
            None => {
                if if_exists {
                    return Ok(ExecutionResult::Success);
                } else {
                    return Err(OxidbError::TableNotFound(table_name));
                }
            }
        };

        let schema = schema_arc.as_ref();

        // Resolve every owned row before removing any index or row.
        let primary = schema.columns.iter().find(|col| col.is_primary_key);
        if table_name.contains("_pk_")
            || table_name.ends_with("_pk")
            || primary.is_some_and(|col| {
                !super::utils::unambiguous_legacy_namespace(&table_name, &col.name)
            })
        {
            return Err(OxidbError::Storage("DROP TABLE cannot prove the legacy namespace".into()));
        }
        let prefix = primary.map_or_else(
            || format!("{table_name}_"),
            |col| format!("{table_name}_pk_{}_", col.name),
        );
        let committed_ids = self
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        let keys_to_delete = {
            let store = self
                .store
                .read()
                .map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?;
            let mut keys = Vec::new();
            for (key, bytes) in store.scan_visible(0, &committed_ids)? {
                let Some(suffix) = key.strip_prefix(prefix.as_bytes()) else {
                    continue;
                };
                if primary.is_none()
                    && std::str::from_utf8(suffix)
                        .ok()
                        .and_then(|s| uuid::Uuid::parse_str(s).ok())
                        .is_none()
                {
                    continue;
                }
                let crate::core::types::DataType::Map(row) =
                    crate::core::common::serialization::deserialize_data_type(&bytes)?
                else {
                    return Err(OxidbError::Storage("DROP TABLE found an unowned row".into()));
                };
                if let Some(col) = primary {
                    let value = row.0.get(col.name.as_bytes()).ok_or_else(|| {
                        OxidbError::Storage("DROP TABLE row lacks primary key".into())
                    })?;
                    super::utils::validate_primary_locator(&table_name, col, value, &key)?;
                }
                keys.push(key);
            }
            keys
        };
        // 2. Drop associated indexes
        {
            let mut index_manager = self.index_manager.write().map_err(|e| {
                OxidbError::LockTimeout(format!(
                    "Failed to acquire write lock on index manager for drop table: {e}"
                ))
            })?;

            let names = schema
                .columns
                .iter()
                .filter(|col| col.is_primary_key || col.is_unique)
                .map(|col| format!("idx_{table_name}_{}", col.name))
                .collect::<Vec<_>>();
            if names.iter().any(|name| index_manager.get_index(name).is_none()) {
                return Err(OxidbError::Index(
                    "DROP TABLE cannot validate all owned indexes".into(),
                ));
            }
            for name in names {
                index_manager.drop_index(&name)?;
            }
        }
        // 3. Delete all data rows associated with the table
        {
            for key in &keys_to_delete {
                super::savepoints::record_before_image(self, key)?;
            }
            let schema_key = Self::schema_key(&table_name);
            super::savepoints::record_before_image(self, &schema_key)?;
            let mut store = self
                .store
                .write()
                .map_err(|e| OxidbError::LockTimeout(format!("store write: {e}")))?;
            let tx = Transaction::new(TransactionId(0));
            for key in keys_to_delete {
                if !store.delete(
                    &key,
                    &tx,
                    self.log_manager.allocate_physical::<false>()?,
                    &committed_ids,
                )? {
                    return Err(OxidbError::Storage(
                        "DROP TABLE row disappeared after validation".into(),
                    ));
                }
            }
            if !store.delete(
                &Self::schema_key(&table_name),
                &tx,
                self.log_manager.allocate_physical::<false>()?,
                &committed_ids,
            )? {
                return Err(OxidbError::Storage(
                    "DROP TABLE schema disappeared after validation".into(),
                ));
            }
        }
        // 4. Clean up auto-increment state
        // Need to find and remove keys in `auto_increment_state` that start with "{table_name}."
        let keys_to_remove: Vec<String> = self
            .auto_increment_state
            .keys()
            .filter(|k| k.starts_with(&format!("{}.", table_name)))
            .cloned()
            .collect();

        for k in keys_to_remove {
            self.auto_increment_state.remove(&k);
        }

        Ok(ExecutionResult::Success)
    }
}
