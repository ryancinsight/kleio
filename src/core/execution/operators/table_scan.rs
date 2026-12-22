use super::sql_row;
use crate::core::common::OxidbError;
use crate::core::execution::{ExecutionOperator, Tuple};
use crate::core::query::commands::Key;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::schema::Schema;
use std::collections::HashSet;
use std::sync::{Arc, RwLock}; // Added RwLock

pub struct TableScanOperator<S: KeyValueStore<Key, Vec<u8>>> {
    /// The underlying key-value store instance, wrapped for thread-safe access.
    store: Arc<RwLock<S>>,
    snapshot_visibility: bool,
    canonical_profile: bool,
    /// The name of the table to scan. Currently unused in execute but kept for context.
    #[allow(dead_code)]
    table_name: String,
    /// The table schema to extract columns in the correct order
    schema: Schema,
    /// Transaction snapshot ID
    snapshot_id: u64,
    /// Set of committed transaction IDs for visibility check
    committed_ids: Arc<HashSet<u64>>,
}

impl<S: KeyValueStore<Key, Vec<u8>>> TableScanOperator<S> {
    pub const fn new(
        store: Arc<RwLock<S>>, // Changed to Arc<RwLock<S>>
        table_name: String,
        schema: Schema,
        snapshot_id: u64,
        committed_ids: Arc<HashSet<u64>>,
    ) -> Self {
        Self {
            store,
            table_name,
            schema,
            snapshot_id,
            committed_ids,
            snapshot_visibility: false,
            canonical_profile: false,
        }
    }
    pub(crate) fn with_canonical_profile(mut self) -> Self {
        self.canonical_profile = true;
        self
    }

    pub(crate) fn with_snapshot_visibility(mut self) -> Self {
        self.snapshot_visibility = true;
        self
    }
}

impl<S: KeyValueStore<Key, Vec<u8>> + 'static> ExecutionOperator for TableScanOperator<S> {
    fn execute(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = Result<Tuple, OxidbError>> + Send + Sync>, OxidbError> {
        // Now self.store is Arc<RwLock<S>>, so we need to lock it for reading.
        let store_guard = self.store.read().map_err(|e| {
            OxidbError::LockTimeout(format!("Failed to acquire read lock on store: {e}"))
        })?;

        let all_kvs = if self.snapshot_visibility {
            store_guard.scan_visible(self.snapshot_id, &self.committed_ids)?
        } else {
            store_guard.scan()?
        };

        let table_name = self.table_name.clone();
        let schema = self.schema.clone();
        let canonical_prefix = self.canonical_profile.then(|| format!("{table_name}_pk_"));
        let iterator = all_kvs.into_iter().filter_map(move |(key_bytes, value_bytes)| {
            // Filter out schema keys (and potentially other internal metadata)
            if key_bytes.starts_with(b"_schema_") {
                return None; // Skip schema entries
            }

            // Filter by table name - keys should start with the table name
            let key_str = String::from_utf8_lossy(&key_bytes);
            if !key_str.starts_with(canonical_prefix.as_deref().unwrap_or(&table_name)) {
                return None; // Skip entries from other tables
            }

            Some(sql_row::hydrate(&key_bytes, &value_bytes, &schema))
        });

        Ok(Box::new(iterator))
    }
}
