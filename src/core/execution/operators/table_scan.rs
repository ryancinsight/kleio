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
        Self { store, table_name, schema, snapshot_id, committed_ids, snapshot_visibility: false }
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
        let primary =
            schema.columns.iter().find(|col| col.is_primary_key).map(|col| col.name.clone());
        if table_name.contains("_pk_")
            || table_name.ends_with("_pk")
            || primary.as_deref().is_some_and(|col| {
                !crate::core::query::executor::utils::unambiguous_legacy_namespace(&table_name, col)
            })
        {
            return Err(OxidbError::Storage(
                "Ambiguous legacy table namespace; migrate reviewed snapshot".into(),
            ));
        }
        let prefix = primary
            .as_ref()
            .map_or_else(|| format!("{table_name}_"), |col| format!("{table_name}_pk_{col}_"));
        let iterator = all_kvs.into_iter().filter_map(move |(key_bytes, value_bytes)| {
            // Filter out schema keys (and potentially other internal metadata)
            if key_bytes.starts_with(b"_schema_") {
                return None; // Skip schema entries
            }

            // Exact schema-owned locator prefix, not a bare table-name prefix.
            let suffix = key_bytes.strip_prefix(prefix.as_bytes())?;
            if primary.is_none()
                && std::str::from_utf8(suffix)
                    .ok()
                    .and_then(|s| uuid::Uuid::parse_str(s).ok())
                    .is_none()
            {
                return None;
            }
            Some(sql_row::hydrate(&key_bytes, &value_bytes, &schema).and_then(|row| {
                if let Some((index, col)) =
                    schema.columns.iter().enumerate().find(|(_, col)| col.is_primary_key)
                {
                    let value = row.get(index).ok_or_else(|| {
                        OxidbError::Storage("SQL row lacks its primary key".into())
                    })?;
                    crate::core::query::executor::utils::validate_primary_locator(
                        &table_name,
                        col,
                        value,
                        &key_bytes,
                    )?;
                }
                Ok(row)
            }))
        });

        Ok(Box::new(iterator))
    }
}
