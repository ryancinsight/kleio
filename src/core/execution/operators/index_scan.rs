use super::sql_row;
use crate::core::common::serialization::deserialize_data_type;
use crate::core::common::OxidbError;
use crate::core::execution::{ExecutionOperator, Tuple};
use crate::core::indexing::manager::IndexManager;
use crate::core::query::commands::Key;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::schema::Schema;
use crate::core::types::DataType; // Import JsonSafeMap
use std::collections::HashSet;
use std::sync::{Arc, RwLock}; // Added RwLock

pub struct IndexScanOperator<S: KeyValueStore<Key, Vec<u8>>> {
    /// The underlying key-value store.
    store: Arc<RwLock<S>>, // Changed to Arc<RwLock<S>>
    /// The index manager to access indexes.
    index_manager: Arc<RwLock<IndexManager>>, // Changed to Arc<RwLock<IndexManager>>
    /// The name of the index to scan.
    index_name: String,
    /// The serialized value to scan for in the index.
    scan_value: Vec<u8>,
    /// The snapshot ID for MVCC visibility.
    snapshot_id: u64,
    /// The set of committed transaction IDs for MVCC visibility.
    committed_ids: Arc<HashSet<u64>>,
    /// Flag to ensure the operator is executed only once.
    executed: bool,
    sql_schema: Option<(Arc<Schema>, String, crate::core::optimizer::SimplePredicate, bool)>,
}

impl<S: KeyValueStore<Key, Vec<u8>>> IndexScanOperator<S> {
    pub const fn new(
        store: Arc<RwLock<S>>,                    // Changed to Arc<RwLock<S>>
        index_manager: Arc<RwLock<IndexManager>>, // Changed to Arc<RwLock<IndexManager>>
        index_name: String,
        scan_value: Vec<u8>,
        snapshot_id: u64,
        committed_ids: Arc<HashSet<u64>>,
    ) -> Self {
        Self {
            store,
            index_manager,
            index_name,
            scan_value,
            snapshot_id,
            committed_ids,
            executed: false,
            sql_schema: None,
        }
    }

    pub(crate) fn with_sql_schema(
        mut self,
        schema: Arc<Schema>,
        table: String,
        predicate: crate::core::optimizer::SimplePredicate,
        emit_sql_row: bool,
    ) -> Self {
        self.sql_schema = Some((schema, table, predicate, emit_sql_row));
        self
    }
}

impl<S: KeyValueStore<Key, Vec<u8>> + 'static> ExecutionOperator for IndexScanOperator<S> {
    fn execute(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = Result<Tuple, OxidbError>> + Send + Sync>, OxidbError> {
        // Changed DbError to OxidbError
        if self.executed {
            return Err(OxidbError::Internal(
                // Changed
                "IndexScanOperator cannot be executed more than once".to_string(),
            ));
        }
        self.executed = true;

        let primary_keys: std::vec::Vec<std::vec::Vec<u8>> = (self
            .index_manager
            .read()
            .map_err(|e| {
                OxidbError::LockTimeout(format!(
                    "Failed to acquire read lock on index manager: {e}"
                ))
            })?
            .find_by_index(&self.index_name, &self.scan_value)?) // Acquire read lock
        .unwrap_or_default();

        if primary_keys.is_empty() {
            return Ok(Box::new(std::iter::empty()));
        }

        // self.store is Arc<RwLock<S>>, so clone it for the move into the iterator map.
        // The lock will be acquired per .get() call.
        let store_arc_clone = Arc::clone(&self.store);
        let snapshot_id = self.snapshot_id; // Copy, as u64 is Copy
        let committed_ids_clone = Arc::clone(&self.committed_ids);

        let sql_schema = self.sql_schema.clone();
        let iterator = primary_keys.into_iter().filter_map(move |pk| {
            // Acquire read lock for each get operation
            let store_guard = match store_arc_clone.read() {
                Ok(guard) => guard,
                Err(e) => {
                    return Some(Err(OxidbError::LockTimeout(format!(
                        "Failed to acquire read lock on store for PK {pk:?}: {e}"
                    ))))
                }
            };
            match store_guard.get(&pk, snapshot_id, &committed_ids_clone) {
                Ok(Some(value_bytes)) if sql_schema.is_some() => {
                    sql_schema.as_ref().map(|(schema, table, predicate, emit_sql_row)| {
                        let DataType::Map(row) = deserialize_data_type(&value_bytes)? else {
                            return Err(OxidbError::Storage("Indexed SQL row is not a map".into()));
                        };
                        let primary =
                            schema.columns.iter().find(|col| col.is_primary_key).ok_or_else(
                                || OxidbError::Storage("Indexed SQL row has no primary key".into()),
                            )?;
                        crate::core::query::executor::utils::checked_indexed_update_key(
                            table,
                            primary,
                            predicate,
                            pk.clone(),
                            &row,
                        )?;
                        if *emit_sql_row {
                            sql_row::hydrate(&pk, &value_bytes, schema)
                        } else {
                            Ok(vec![DataType::RawBytes(pk), DataType::Map(row)])
                        }
                    })
                }
                Ok(Some(value_bytes)) => match deserialize_data_type(&value_bytes) {
                    Ok(row_data_type) => {
                        // Mutation plans consume [raw storage key, decoded row].
                        Some(Ok(vec![DataType::RawBytes(pk), row_data_type]))
                    }
                    Err(e) => Some(Err(OxidbError::Deserialization(format!(
                        "Failed to deserialize row data for key {:?}: {}",
                        String::from_utf8_lossy(&pk),
                        e
                    )))),
                },
                Ok(None) if sql_schema.is_some() => Some(Err(OxidbError::Storage(
                    "Indexed SQL locator does not resolve to a visible row".into(),
                ))),
                Ok(None) => None, // Row pointed to by index key not found or not visible
                Err(e) => Some(Err(e)),
            }
        });

        Ok(Box::new(iterator))
    }
}
