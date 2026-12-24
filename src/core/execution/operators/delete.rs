// src/core/execution/operators/delete.rs

use crate::core::common::types::TransactionId; // Changed path for TransactionId
use crate::core::common::OxidbError;
use crate::core::execution::{ExecutionOperator, Tuple}; // Changed to ExecutionOperator
use crate::core::query::commands::Key; // For primary key type
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::wal::log_manager::LogManager;
use std::collections::HashSet; // Added HashSet
use std::sync::{Arc, RwLock};

// Removed #[derive(Debug)] because Box<dyn ExecutionOperator> is not Debug
pub struct DeleteOperator<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static> {
    // Input is now Box<dyn ExecutionOperator ...>
    pub input: Box<dyn ExecutionOperator + Send + Sync>,
    pub table_name: String,
    pub store: Arc<RwLock<S>>,
    pub log_manager: Arc<LogManager>,
    pub transaction_id: TransactionId,
    pub primary_key_column_index: usize,
    pub committed_ids: Arc<HashSet<u64>>, // Added committed_ids
    // deleted_count will be stored in the iterator after execute
    /// Tracks if `perform_deletes` has already been called.
    processed_input: bool,
    /// The schema of the table being deleted from.
    schema: Arc<Schema>, // Added schema field
}

impl<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static> DeleteOperator<S> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        input: Box<dyn ExecutionOperator + Send + Sync>,
        table_name: String,
        store: Arc<RwLock<S>>,
        log_manager: Arc<LogManager>,
        transaction_id: TransactionId,
        primary_key_column_index: usize,
        committed_ids: Arc<HashSet<u64>>,
        schema: Arc<Schema>,
    ) -> Self {
        Self {
            input,
            table_name,
            store,
            log_manager,
            transaction_id,
            primary_key_column_index,
            committed_ids,
            processed_input: false,
            schema,
        }
    }

    /// Performs the actual deletion of rows from the store based on the input tuples.
    ///
    /// This method iterates through tuples provided by the input operator, extracts
    /// the primary key, and deletes the corresponding row from the key-value store.
    /// It also logs the delete operation via the `LogManager`.
    ///
    /// Returns a list of (`primary_key`, `serialized_row_data`) for each successfully
    /// deleted row, which can be used for updating indexes or other post-deletion tasks.
    fn perform_deletes(&mut self) -> Result<Vec<(Key, Vec<u8>)>, OxidbError> {
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        let primary = self
            .schema
            .columns
            .get(self.primary_key_column_index)
            .filter(|col| col.is_primary_key)
            .ok_or_else(|| OxidbError::Storage("DELETE requires declared primary key".into()))?;
        for result in self.input.execute()? {
            let tuple = result?;
            if tuple.len() != self.schema.columns.len() {
                return Err(OxidbError::Execution("DELETE row shape differs from schema".into()));
            }
            let value = &tuple[self.primary_key_column_index];
            let key = crate::core::query::executor::utils::legacy_sql_primary_key(
                &self.table_name,
                &primary.name,
                value,
            );
            crate::core::query::executor::utils::validate_primary_locator(
                &self.table_name,
                primary,
                value,
                &key,
            )?;
            let bytes = self
                .store
                .read()
                .map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?
                .get(&key, self.transaction_id.0, &self.committed_ids)?
                .ok_or_else(|| OxidbError::Storage("DELETE selected a missing row".into()))?;
            let actual = super::sql_row::hydrate(&key, &bytes, &self.schema)?;
            if actual != tuple || !seen.insert(key.clone()) {
                return Err(OxidbError::Storage(
                    "DELETE selected an inconsistent or duplicate row".into(),
                ));
            }
            candidates.push((key, bytes));
        }
        // Preserve exact stored before-images for index maintenance and undo.
        let mut deleted_rows_info = Vec::with_capacity(candidates.len());
        let tx = crate::core::transaction::Transaction::new(self.transaction_id);
        let mut store =
            self.store.write().map_err(|e| OxidbError::LockTimeout(format!("store write: {e}")))?;
        for (key, bytes) in candidates {
            if !store.delete(
                &key,
                &tx,
                self.log_manager.allocate_physical::<false>()?,
                &self.committed_ids,
            )? {
                return Err(OxidbError::Storage(
                    "DELETE target disappeared after validation".into(),
                ));
            }
            deleted_rows_info.push((key, bytes));
        }
        Ok(deleted_rows_info)
    }
}

use crate::core::types::schema::Schema;
use crate::core::types::DataType; // Added for constructing row map // Required to interpret the tuple correctly

// Implement the ExecutionOperator trait
impl<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static> ExecutionOperator
    for DeleteOperator<S>
{
    fn execute(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = Result<Tuple, OxidbError>> + Send + Sync>, OxidbError> {
        if self.processed_input {
            return Err(OxidbError::Execution(
                "DeleteOperator cannot be executed more than once.".to_string(),
            ));
        }

        let deleted_rows_info = self.perform_deletes()?;
        self.processed_input = true;

        // Return an iterator that yields tuples representing deleted rows (pk, serialized_data)
        // For now, to fit the existing structure that expects a count, we'll return the count.
        // The actual deleted_rows_info will need to be passed back to QueryExecutor::handle_sql_delete
        // This requires a more significant change in how results are passed or DeleteOperator is used.
        // For this step, let's make perform_deletes accessible to QueryExecutor or change execute's return.
        //
        // Option A: Change execute to return Vec<(Key, Vec<u8>)> or similar. This breaks ExecutionOperator trait.
        // Option B: Store deleted_rows_info in DeleteOperator and add a method to retrieve it.
        // Option C: QueryExecutor::handle_sql_delete will re-fetch rows before physical delete, which is inefficient.
        //
        // Let's assume for now that QueryExecutor will handle the index logic by re-fetching data
        // before calling the physical delete, or that DeleteOperator's role is simplified to just deleting
        // from the store and the index logic is fully in QueryExecutor::handle_sql_delete before plan execution.
        // This is a mismatch with the idea of DeleteOperator handling the data.
        //
        // Revisit: The most direct way is for DeleteOperator to do its job, including preparing info for indexes.
        // The `execute` method should probably return an iterator of `(Key, RowData)` that were deleted.
        // For now, to make progress, `handle_sql_delete` will be more complex and re-fetch data if needed.
        // The current `DeleteResultIterator` returns a count. This is what `handle_sql_delete` expects.
        // To pass the deleted rows info, the design needs to change.
        //
        // Let's stick to the original plan: `DeleteOperator`'s iterator returns `(Key, Vec<u8>)`.
        // This means `DeleteResultIterator` needs to change.
        // And `handle_sql_delete` will process this iterator.

        Ok(Box::new(DeleteResultIterator {
            deleted_rows: deleted_rows_info, // Pass owned data
            current_index: 0,
        }))
    }
}

/// An iterator that yields the results of a `DeleteOperator` execution.
/// Each item is a `Tuple` representing a deleted row, containing the primary key
/// and the serialized row data as `DataType::RawBytes`.
struct DeleteResultIterator {
    /// A vector of (`primary_key`, `serialized_row_data`) for the deleted rows.
    deleted_rows: Vec<(Key, Vec<u8>)>,
    /// The current index into the `deleted_rows` vector.
    current_index: usize,
}

impl Iterator for DeleteResultIterator {
    type Item = Result<Tuple, OxidbError>; // Tuple will contain [DataType::Bytes(pk), DataType::Bytes(serialized_row)]

    #[allow(clippy::arithmetic_side_effects)] // Index increment is standard for iterators
    fn next(&mut self) -> Option<Self::Item> {
        if self.current_index >= self.deleted_rows.len() {
            None
        } else {
            let (pk_bytes, row_bytes) = self.deleted_rows[self.current_index].clone(); // Clone to avoid lifetime issues with self
            self.current_index += 1;
            // Represent PK and row_bytes as DataType::RawBytes within a Tuple
            let tuple = vec![DataType::RawBytes(pk_bytes), DataType::RawBytes(row_bytes)];
            Some(Ok(tuple))
        }
    }
}

// A helper method to get the count, if still needed by some parts of the system.
impl DeleteResultIterator {
    /// Returns the total number of rows that were deleted.
    #[allow(dead_code)]
    pub fn count(&self) -> usize {
        self.deleted_rows.len()
    }
}
