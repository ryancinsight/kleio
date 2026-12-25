// src/core/query/executor/processors.rs

use crate::core::common::types::ColumnType;
use crate::core::common::OxidbError;
use crate::core::query::commands::Command;
use crate::core::query::executor::{ExecutionResult, QueryExecutor};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;
use uuid; // Added for Uuid::new_v4()

/// The `CommandProcessor` trait defines the interface for processing a specific command.
pub trait CommandProcessor<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static> {
    /// Processes the command using the provided `QueryExecutor`.
    fn process(&self, executor: &mut QueryExecutor<S>) -> Result<ExecutionResult, OxidbError>;
}

// Implementation of CommandProcessor for the Command enum itself
impl<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static> CommandProcessor<S> for Command {
    fn process(&self, executor: &mut QueryExecutor<S>) -> Result<ExecutionResult, OxidbError> {
        // Public callers must never bypass profile admission or transaction
        // orchestration. The validated dispatch below is crate-private.
        executor.execute_command(self.clone())
    }
}

impl Command {
    pub(super) fn process_validated<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
        &self,
        executor: &mut QueryExecutor<S>,
        preselected: Option<super::decimal_read::ValidatedDecimalRows>,
    ) -> Result<ExecutionResult, OxidbError> {
        match self {
            Self::BeginTransaction => executor.handle_begin_transaction(),
            Self::CommitTransaction => executor.handle_commit_transaction(),
            Self::RollbackTransaction => executor.handle_rollback_transaction(),
            Self::Vacuum => executor.handle_vacuum(),
            Self::Select { columns, source, condition, order_by, .. } => executor.handle_select(
                columns.clone(),
                source.clone(),
                condition.clone(),
                order_by.as_deref(),
            ),
            Self::Update { source, assignments, condition } => executor.handle_update(
                source.clone(),
                assignments.clone(),
                condition.clone(),
                preselected,
            ),
            Self::CreateTable { table_name, columns, if_not_exists } => {
                // Call the actual DDL handler in QueryExecutor
                executor.handle_create_table(table_name.clone(), columns.clone(), *if_not_exists)
            }
            Self::CreateIndex { name, table, column, unique } => {
                executor.handle_create_decimal_index(name, table, column, *unique)
            }
            Self::DropIndex { name } => executor.handle_drop_decimal_index(name),
            Self::SqlInsert { table_name, columns: insert_columns_opt, values } => {
                let schema_arc = executor.get_table_schema(table_name)?.ok_or_else(|| {
                    OxidbError::Execution(format!("Table '{table_name}' not found."))
                })?;
                let schema = schema_arc.as_ref();

                let current_op_tx_id = executor
                    .transaction_manager
                    .current_active_transaction_id()
                    .unwrap_or(crate::core::common::types::TransactionId(0));

                // Prepare all rows and reject batch conflicts before changing data or indexes.
                let mut prepared = Vec::with_capacity(values.len());
                let mut batch_keys = std::collections::HashSet::new();
                let mut batch_unique = std::collections::HashSet::new();
                for row_values_to_insert in values {
                    let mut row_map_data = std::collections::HashMap::new();
                    let mut pk_value_opt: Option<DataType> = None;
                    let mut pk_col_name_opt: Option<String> = None;

                    // Populate row_map_data based on provided columns or schema order
                    if let Some(insert_column_names) = insert_columns_opt {
                        if insert_column_names.len() != row_values_to_insert.len() {
                            return Err(OxidbError::Execution(
                                "Column count does not match value count for INSERT.".to_string(),
                            ));
                        }
                        let mut names = std::collections::HashSet::new();
                        if insert_column_names.iter().any(|name| {
                            !names.insert(name)
                                || !schema.columns.iter().any(|col| col.name == *name)
                        }) {
                            return Err(OxidbError::ConstraintViolation(
                                "Unknown or duplicate INSERT column".into(),
                            ));
                        }
                        for (col_name, value) in
                            insert_column_names.iter().zip(row_values_to_insert.iter())
                        {
                            row_map_data.insert(col_name.as_bytes().to_vec(), value.clone());
                        }
                    } else {
                        if schema.columns.len() != row_values_to_insert.len() {
                            return Err(OxidbError::Execution(
                                "Column count does not match value count for INSERT (schema order).".to_string()
                            ));
                        }
                        for (col_def, value) in
                            schema.columns.iter().zip(row_values_to_insert.iter())
                        {
                            row_map_data.insert(col_def.name.as_bytes().to_vec(), value.clone());
                        }
                    }

                    // Auto-increment processing: Generate values for auto-increment columns that are NULL or missing
                    for col_def in &schema.columns {
                        if col_def.is_auto_increment {
                            let current_value = row_map_data
                                .get(col_def.name.as_bytes())
                                .cloned()
                                .unwrap_or(DataType::Null);

                            // Only generate auto-increment value if no explicit value was provided (NULL or missing)
                            if current_value == DataType::Null {
                                let table_column = format!("{}.{}", table_name, col_def.name);
                                let next_id = executor.next_auto_increment(&table_column)?;
                                let auto_value = match col_def.data_type {
                                    ColumnType::Integer => DataType::Integer(next_id),
                                    _ => return Err(OxidbError::Execution(
                                        format!("AUTOINCREMENT is only supported for INTEGER columns, but column '{}' is {:?}",
                                               col_def.name, col_def.data_type)
                                    )),
                                };
                                row_map_data.insert(col_def.name.as_bytes().to_vec(), auto_value);
                            }
                        }
                    }

                    // Constraint Checks
                    for col_def in &schema.columns {
                        let value_for_column = row_map_data
                            .get(col_def.name.as_bytes())
                            .cloned()
                            .unwrap_or(DataType::Null); // Treat missing columns in map as Null for constraint checks

                        // Canonical integer/text catalogs must not write values
                        // their own strict recovery format would reject.
                        if matches!(col_def.data_type, ColumnType::Integer | ColumnType::Text)
                            && !super::profile_rows::profile_value_matches(
                                &col_def.data_type,
                                &value_for_column,
                            )
                        {
                            return Err(OxidbError::ConstraintViolation(format!(
                                "Invalid type for {}.{}",
                                table_name, col_def.name
                            )));
                        }
                        // NOT NULL Check
                        if !col_def.is_nullable && value_for_column == DataType::Null {
                            return Err(OxidbError::ConstraintViolation(format!(
                                "NOT NULL constraint failed for column '{}' in table '{}'",
                                col_def.name, table_name
                            )));
                        }

                        // UNIQUE / PRIMARY KEY Uniqueness Check
                        if col_def.is_unique {
                            // is_primary_key implies is_unique (set during translation)
                            if value_for_column == DataType::Null && !col_def.is_primary_key {
                                // Standard SQL: Multiple NULLs allowed in UNIQUE column, but not for PK.
                                // PK nullability is already handled by is_nullable = false for PKs.
                            } else {
                                if !batch_unique
                                    .insert((col_def.name.as_str(), value_for_column.clone()))
                                {
                                    return Err(OxidbError::ConstraintViolation(
                                        "Duplicate UNIQUE value in INSERT batch".into(),
                                    ));
                                }
                                // For INSERT, current_row_pk_bytes is None as there's no "current row" yet.
                                executor.check_uniqueness(
                                    table_name,
                                    &col_def.name,
                                    &value_for_column,
                                    None, // No existing row's PK to exclude for INSERT
                                )?;
                            }
                        }
                        if col_def.is_primary_key {
                            pk_value_opt = Some(value_for_column.clone());
                            pk_col_name_opt = Some(col_def.name.clone());
                        }
                    }

                    // Determine KV store key
                    // TODO: Handle composite PKs. For now, assume single PK or use UUID.
                    let kv_key = if let (Some(pk_value), Some(pk_column)) =
                        (&pk_value_opt, &pk_col_name_opt)
                    {
                        super::utils::legacy_sql_primary_key(table_name, pk_column, pk_value)
                    } else {
                        // Fallback to UUID if no PK or complex PK (not yet supported for keying)
                        format!("{}_{}", table_name, uuid::Uuid::new_v4()).into_bytes()
                    };

                    if !batch_keys.insert(kv_key.clone()) || executor.get(&kv_key)?.is_some() {
                        return Err(OxidbError::ConstraintViolation(
                            "Duplicate or ambiguous canonical row locator".into(),
                        ));
                    }
                    prepared.push((kv_key, row_map_data));
                }
                for (kv_key, row_map_data) in prepared {
                    // Use the owned row for indexing before moving it to storage.
                    for col_def in &schema.columns {
                        if col_def.is_primary_key || col_def.is_unique {
                            let value_for_column = row_map_data
                                .get(col_def.name.as_bytes())
                                .unwrap_or(&DataType::Null);

                            if *value_for_column == DataType::Null && !col_def.is_primary_key {
                                // Skip indexing NULLs for non-primary key unique columns
                                continue;
                            }

                            let index_name = format!("idx_{}_{}", table_name, col_def.name);
                            let serialized_column_value =
                                crate::core::common::serialization::serialize_data_type(
                                    value_for_column,
                                )?;

                            // Insert into the specific column index
                            executor
                                .index_manager
                                .write()
                                .map_err(|e| OxidbError::LockTimeout(format!("Failed to acquire write lock on index manager for insert: {e}")))?
                                .insert_into_index(
                                    &index_name,
                                    &serialized_column_value,
                                    &kv_key,
                                )?;

                            // Add undo log for this index insertion
                            if current_op_tx_id.0 != 0 {
                                // Only if in an active transaction
                                if let Some(active_tx_mut) =
                                    executor.transaction_manager.get_active_transaction_mut()
                                {
                                    active_tx_mut.add_undo_operation(
                                        crate::core::transaction::UndoOperation::IndexRevertInsert { // Adjusted path
                                            index_name, // Moves index_name
                                            key: kv_key.clone(), // Primary key of the row
                                            value_for_index: serialized_column_value, // Serialized value of the indexed column
                                        },
                                    );
                                }
                            }
                        }
                    }
                    let row_data_type =
                        DataType::Map(crate::core::types::JsonSafeMap(row_map_data));
                    executor.store_row_data(kv_key, &row_data_type)?;
                }
                Ok(ExecutionResult::Updated { count: values.len() }) // Return rows affected
            }
            Self::SqlDelete { table_name, condition } => {
                executor.handle_delete(table_name.clone(), condition.clone(), preselected)
            }
            Self::SimilaritySearch {
                table_name: _table_name,
                vector_column_name: _vector_column_name,
                query_vector: _query_vector,
                top_k: _top_k,
            } => {
                // TODO: Implement actual call to an executor method for similarity search
                // For now, using a placeholder. This will likely involve calling a new method on `executor`.
                // executor.handle_similarity_search(table_name.clone(), vector_column_name.clone(), query_vector.clone(), *top_k)
                Err(OxidbError::NotImplemented {
                    feature: "SimilaritySearch command processing".to_string(),
                })
            }
            Self::DropTable { table_name, if_exists } => {
                executor.handle_drop_table(table_name.clone(), *if_exists)
            }
            // execute_command must translate and admit bound statements before dispatch.
            Self::ParameterizedSql { .. } => Err(OxidbError::Execution(
                "Internal invariant: untranslated parameterized SQL reached dispatcher".into(),
            )),
        }
    }
}
