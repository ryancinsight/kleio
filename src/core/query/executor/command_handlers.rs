// File: src/core/query/executor/command_handlers.rs
use super::{ExecutionResult, QueryExecutor};
use crate::core::common::types::TransactionId;
use crate::core::common::OxidbError;
use crate::core::query::commands::Command;
use crate::core::query::executor::processors::CommandProcessor;
use crate::core::query::sql::translator::{translate_bound_ast, validate_select_shape};
use crate::core::storage::engine::traits::KeyValueStore; // Required for TransactionId(0)

impl<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static> QueryExecutor<S> {
    pub fn execute_command(&mut self, command: Command) -> Result<ExecutionResult, OxidbError> {
        if self.poisoned {
            return Err(OxidbError::Storage("authority outcome uncertain; reopen".into()));
        }
        // Classify the bound command before starting an implicit transaction.
        let command = match command {
            Command::ParameterizedSql { statement, parameters } => {
                if self.physical_authority {
                    validate_select_shape(&statement, true)?;
                }
                translate_bound_ast(statement, &parameters)?
            }
            command => command,
        };
        command.validate_select_execution()?;
        if self.physical_authority {
            self.validate_transactional_command(&command)?;
        }
        if self.physical_authority
            && matches!(command, Command::Select { .. })
            && self.transaction_manager.current_active_transaction_id().is_none()
        {
            return command.process(self);
        }
        if !self.physical_authority
            && self.transaction_manager.current_active_transaction_id().is_some_and(|id| id.0 != 0)
            && matches!(command, Command::CreateTable { .. } | Command::DropTable { .. })
        {
            return Err(OxidbError::NotImplemented { feature: "Explicit legacy DDL is not durable; migrate to the leased transactional profile".into() });
        }
        let mut requires_auto_commit = false;
        let is_transaction_management_command = matches!(
            command,
            Command::BeginTransaction | Command::CommitTransaction | Command::RollbackTransaction
        );

        if !is_transaction_management_command
            && self.transaction_manager.current_active_transaction_id().is_none()
        {
            // If no active transaction and not a TxMgmt command, start Tx0 for auto-commit.
            // This directly calls TransactionManager's method to set active_transaction to Tx0.
            if self.physical_authority {
                self.transaction_manager.begin_physical()?;
            } else {
                self.transaction_manager.begin_transaction_with_id(TransactionId(0))?;
            }
            requires_auto_commit = true;
        }

        // Delegate processing to the command itself (via CommandProcessor trait)
        // This will call the specific handle_... method in QueryExecutor or logic in processors.rs
        let result = command.process(self);

        if requires_auto_commit
            || (result.is_err()
                && !is_transaction_management_command
                && self
                    .transaction_manager
                    .current_active_transaction_id()
                    .is_some_and(|id| id.0 != 0))
        {
            // If a temporary transaction (Tx0) was started for auto-commit.
            if result.is_ok() {
                // Call QueryExecutor's handle_commit_transaction.
                // It will commit the current active transaction (which is Tx0).
                // handle_commit_transaction logs physical commit, releases locks, and calls TM::commit_transaction.
                self.handle_commit_transaction()?;
            } else {
                // Call QueryExecutor's handle_rollback_transaction.
                self.handle_rollback_transaction()?;
            }
        }
        result
    }

    fn validate_transactional_command(&self, command: &Command) -> Result<(), OxidbError> {
        use super::profile_rows::{profile_value_matches, validate_profile_schema};
        use crate::core::query::commands::{ConditionValue, SqlConditionTree};
        use crate::core::types::DataType;
        let unsupported = || OxidbError::NotImplemented {
            feature: "Command is outside transactional profile v1".into(),
        };
        let check_predicate = |schema: &crate::core::types::Schema,
                               condition: &Option<SqlConditionTree>| {
            let primary =
                schema.columns.iter().find(|col| col.is_primary_key).ok_or_else(unsupported)?;
            match condition {
                Some(SqlConditionTree::Comparison(c))
                    if c.column == primary.name && c.operator == "=" =>
                {
                    if let ConditionValue::Literal(value) = &c.value {
                        if profile_value_matches(&primary.data_type, value)
                            && *value != DataType::Null
                        {
                            return Ok(());
                        }
                    }
                    Err(unsupported())
                }
                _ => Err(unsupported()),
            }
        };
        match command {
            Command::BeginTransaction
            | Command::CommitTransaction
            | Command::RollbackTransaction => Ok(()),
            Command::CreateTable { table_name, columns } => {
                validate_profile_schema(table_name, columns)
            }
            Command::SqlInsert { table_name, columns, values } => {
                let schema = self.get_table_schema(table_name)?.ok_or_else(unsupported)?;
                let fields: Vec<&str> = match columns {
                    Some(columns) => columns.iter().map(String::as_str).collect(),
                    None => schema.columns.iter().map(|col| col.name.as_str()).collect(),
                };
                let mut names = std::collections::HashSet::new();
                if fields.iter().any(|name| {
                    !names.insert(*name) || !schema.columns.iter().any(|col| col.name == *name)
                }) {
                    return Err(unsupported());
                }
                let primary =
                    schema.columns.iter().find(|col| col.is_primary_key).ok_or_else(unsupported)?;
                let primary_index =
                    fields.iter().position(|name| *name == primary.name).ok_or_else(unsupported)?;
                let mut batch_keys = std::collections::HashSet::new();
                for row in values {
                    if row.len() != fields.len() {
                        return Err(unsupported());
                    }
                    let primary_value = &row[primary_index];
                    if !profile_value_matches(&primary.data_type, primary_value)
                        || *primary_value == DataType::Null
                    {
                        return Err(unsupported());
                    }
                    let key = super::utils::legacy_sql_primary_key(
                        table_name,
                        &primary.name,
                        primary_value,
                    );
                    if self.get(&key)?.is_some() || (values.len() > 1 && !batch_keys.insert(key)) {
                        return Err(OxidbError::ConstraintViolation(
                            "Duplicate primary key in transactional profile".into(),
                        ));
                    }
                    for (name, value) in fields.iter().zip(row) {
                        let col = schema
                            .columns
                            .iter()
                            .find(|col| col.name == *name)
                            .ok_or_else(unsupported)?;
                        if !profile_value_matches(&col.data_type, value) {
                            return Err(unsupported());
                        }
                    }
                }
                Ok(())
            }
            Command::Select { source, condition, order_by, limit, .. } => {
                let schema = self.get_table_schema(source)?.ok_or_else(unsupported)?;
                if order_by.is_some() || limit.is_some() {
                    return Err(unsupported());
                }
                if condition.is_some() {
                    check_predicate(&schema, condition)?;
                }
                Ok(())
            }
            Command::Update { source, assignments, condition } => {
                let schema = self.get_table_schema(source)?.ok_or_else(unsupported)?;
                check_predicate(&schema, condition)?;
                for assignment in assignments {
                    let col = schema
                        .columns
                        .iter()
                        .find(|col| col.name == assignment.column)
                        .ok_or_else(unsupported)?;
                    if col.is_primary_key
                        || !profile_value_matches(&col.data_type, &assignment.value)
                    {
                        return Err(unsupported());
                    }
                }
                Ok(())
            }
            Command::SqlDelete { table_name, condition } => {
                let schema = self.get_table_schema(table_name)?.ok_or_else(unsupported)?;
                check_predicate(&schema, condition)
            }
            _ => Err(unsupported()),
        }
    }
}
