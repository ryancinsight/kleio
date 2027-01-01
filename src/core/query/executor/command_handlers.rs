// File: src/core/query/executor/command_handlers.rs
use super::{ExecutionResult, QueryExecutor};
use crate::core::common::types::TransactionId;
use crate::core::common::OxidbError;
use crate::core::query::commands::Command;

use crate::core::query::sql::translator::{translate_bound_ast_mode, validate_select_shape_mode};
use crate::core::storage::engine::traits::KeyValueStore; // Required for TransactionId(0)

impl<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static> QueryExecutor<S> {
    pub fn execute_command(&mut self, command: Command) -> Result<ExecutionResult, OxidbError> {
        if self.poisoned {
            return Err(OxidbError::Storage("authority outcome uncertain; reopen".into()));
        }
        // Classify the bound command before starting an implicit transaction.
        let command = match command {
            Command::ParameterizedSql { mut statement, parameters } => {
                if self.physical_authority {
                    validate_select_shape_mode(&statement, true, self.decimal_profile)?;
                }
                if self.decimal_profile {
                    self.bind_decimal_literals(&mut statement)?;
                }
                translate_bound_ast_mode(statement, &parameters, self.decimal_profile)?
            }
            command => command,
        };
        // Bind first so a deferred SQL ROLLBACK is recognized here.
        // Connection::commit and pre-parsed commands bypass SQL interception.
        if self.tx_aborted && !matches!(command, Command::RollbackTransaction) {
            return Err(super::savepoints::aborted_tx_error());
        }
        command.validate_select_execution(self.decimal_profile)?;
        if !self.decimal_profile && contains_sql_decimal(&command) {
            return Err(OxidbError::NotImplemented {
                feature: "DECIMAL requires explicit leased v2 profile".into(),
            });
        }
        // Named index DDL owns its one physical transaction and checks the
        // v3/idle profile before mutation; never route through the ordinary
        // implicit transaction path or legacy index manager.
        if matches!(command, Command::CreateIndex { .. } | Command::DropIndex { .. }) {
            return command.process_validated(self, None);
        }
        let mut command = command;
        if self.sql_parity_profile {
            super::parity_types::coerce_command(self, &mut command)?;
        }
        if self.physical_authority {
            self.validate_transactional_command(&command)?;
        }
        // Database-wide maintenance does not start or finish a transaction.
        if matches!(command, Command::Vacuum) {
            return command.process_validated(self, None);
        }
        if self.physical_authority
            && matches!(command, Command::Select { .. })
            && self.transaction_manager.current_active_transaction_id().is_none()
        {
            return command.process_validated(self, None);
        }
        if self.physical_authority
            && matches!(
                &command,
                Command::CreateTable { table_name, if_not_exists: true, .. }
                    if self.get_table_schema(table_name)?.is_some()
            )
        {
            return Ok(ExecutionResult::Success);
        }
        if !self.physical_authority
            && self.transaction_manager.current_active_transaction_id().is_some_and(|id| id.0 != 0)
            && matches!(command, Command::CreateTable { .. } | Command::DropTable { .. })
        {
            return Err(OxidbError::NotImplemented { feature: "Explicit legacy DDL is not durable; migrate to the leased transactional profile".into() });
        }
        // Verify the entire indexed selection against authoritative committed
        // rows before opening an implicit writer. The exclusive leased owner
        // prevents an intervening commit; explicit transactions always scan.
        let preselected = self.prepare_named_decimal_mutation(&command)?;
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

        // Dispatch only after profile admission and transaction setup.
        // This will call the specific handle_... method in QueryExecutor or logic in processors.rs
        let result = if !self.physical_authority {
            super::parity_types::coerce_command(self, &mut command)
                .and_then(|()| command.process_validated(self, preselected))
        } else {
            command.process_validated(self, preselected)
        };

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
            } else if self.aborted_tx_mode && !requires_auto_commit {
                self.tx_aborted = true;
            } else {
                // Call QueryExecutor's handle_rollback_transaction.
                self.handle_rollback_transaction()?;
            }
        }
        result
    }

    pub(super) fn bind_decimal_literals(
        &self,
        statement: &mut crate::core::query::sql::ast::Statement,
    ) -> Result<(), OxidbError> {
        use crate::core::common::types::ColumnType;
        use crate::core::query::sql::ast::{AstExpressionValue, AstLiteralValue, Statement};
        let bind = |value: &mut AstExpressionValue, kind: &ColumnType| -> Result<(), OxidbError> {
            if let ColumnType::Decimal(spec) = kind {
                match value {
                    AstExpressionValue::Literal(AstLiteralValue::Number(text)) => {
                        let exact = spec
                            .parse_rescaled_exact(text)
                            .map_err(|e| OxidbError::ConstraintViolation(e.to_string()))?;
                        *value = AstExpressionValue::Literal(AstLiteralValue::Decimal(exact));
                    }
                    AstExpressionValue::Literal(AstLiteralValue::Null)
                    | AstExpressionValue::Parameter(_) => {}
                    AstExpressionValue::Literal(AstLiteralValue::Decimal(exact)) => {
                        spec.validate(*exact)
                            .map_err(|e| OxidbError::ConstraintViolation(e.to_string()))?;
                    }
                    _ => {
                        return Err(OxidbError::ConstraintViolation(
                            "DECIMAL requires exact numeric literal or typed Decimal parameter"
                                .into(),
                        ))
                    }
                }
            } else {
                super::parity_types::bind_numeric_ast_value(value, kind)?;
            }
            Ok(())
        };
        let missing = || {
            OxidbError::ConstraintViolation("Unknown or incomplete decimal target column".into())
        };
        // Unlike assignment values, predicate thresholds need not fit the
        // column's declared scale or precision: exact mathematical ordering
        // against any representable Decimal is well-defined.
        let bind_predicate =
            |condition: &mut Option<crate::core::query::sql::ast::ConditionTree>,
             schema: &crate::core::types::Schema|
             -> Result<(), OxidbError> {
                use crate::core::common::types::Decimal;
                use crate::core::query::sql::ast::ConditionTree;
                if let Some(ConditionTree::Comparison(condition)) = condition {
                    let column = schema
                        .columns
                        .iter()
                        .find(|col| col.name == condition.column)
                        .ok_or_else(missing)?;
                    if matches!(column.data_type, ColumnType::Decimal(_)) {
                        if let AstExpressionValue::Literal(AstLiteralValue::Number(text)) =
                            &condition.value
                        {
                            let exact = Decimal::parse_literal(text)
                                .map_err(|e| OxidbError::ConstraintViolation(e.to_string()))?;
                            condition.value =
                                AstExpressionValue::Literal(AstLiteralValue::Decimal(exact));
                        }
                    }
                }
                Ok(())
            };
        match statement {
            Statement::Insert(insert) => {
                let schema = self
                    .get_table_schema(&insert.table_name)?
                    .ok_or_else(|| OxidbError::TableNotFound(insert.table_name.clone()))?;
                let fields = match &insert.columns {
                    Some(names) => names
                        .iter()
                        .map(|name| {
                            schema.columns.iter().find(|col| col.name == *name).ok_or_else(missing)
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    None => schema.columns.iter().collect(),
                };
                for row in &mut insert.values {
                    if row.len() != fields.len() {
                        return Err(missing());
                    }
                    for (value, column) in row.iter_mut().zip(&fields) {
                        bind(value, &column.data_type)?;
                    }
                }
            }
            Statement::Update(update) => {
                let schema = self
                    .get_table_schema(&update.source)?
                    .ok_or_else(|| OxidbError::TableNotFound(update.source.clone()))?;
                for assignment in &mut update.assignments {
                    let col = schema
                        .columns
                        .iter()
                        .find(|col| col.name == assignment.column)
                        .ok_or_else(missing)?;
                    bind(&mut assignment.value, &col.data_type)?;
                }
                bind_predicate(&mut update.condition, &schema)?;
            }
            Statement::Select(select) => {
                let schema = self
                    .get_table_schema(&select.from_clause.name)?
                    .ok_or_else(|| OxidbError::TableNotFound(select.from_clause.name.clone()))?;
                bind_predicate(&mut select.condition, &schema)?;
            }
            Statement::Delete(delete) => {
                let schema = self
                    .get_table_schema(&delete.table_name)?
                    .ok_or_else(|| OxidbError::TableNotFound(delete.table_name.clone()))?;
                bind_predicate(&mut delete.condition, &schema)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn validate_transactional_command(&self, command: &Command) -> Result<(), OxidbError> {
        use super::profile_rows::{
            profile_column_value_matches, profile_value_matches, validate_profile_schema_flags,
        };
        use crate::core::query::commands::{ConditionValue, SelectColumnSpec, SqlConditionTree};
        use crate::core::types::DataType;
        let unsupported = || OxidbError::NotImplemented {
            feature: "Command is outside transactional profile v1".into(),
        };
        let check_predicate = |schema: &crate::core::types::Schema,
                               condition: &Option<SqlConditionTree>| {
            let primary =
                schema.columns.iter().find(|col| col.is_primary_key).ok_or_else(unsupported)?;
            match condition {
                Some(_) if self.sql_parity_profile => Ok(()),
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
                Some(SqlConditionTree::Comparison(c)) if self.decimal_profile => {
                    let column = schema
                        .columns
                        .iter()
                        .find(|col| col.name == c.column)
                        .ok_or_else(unsupported)?;
                    if !matches!(
                        column.data_type,
                        crate::core::common::types::ColumnType::Decimal(_)
                    ) {
                        return Err(unsupported());
                    }
                    match (&c.value, c.operator.as_str()) {
                        (
                            ConditionValue::Literal(DataType::Decimal(_) | DataType::Null),
                            "=" | "!=" | "<" | ">" | "<=" | ">=",
                        )
                        | (ConditionValue::Literal(DataType::Null), "IS NULL" | "IS NOT NULL") => {
                            Ok(())
                        }
                        _ => Err(unsupported()),
                    }
                }
                _ => Err(unsupported()),
            }
        };
        match command {
            Command::BeginTransaction
            | Command::CommitTransaction
            | Command::RollbackTransaction => Ok(()),
            Command::CreateTable { table_name, columns, if_not_exists } => {
                validate_profile_schema_flags(
                    table_name,
                    columns,
                    self.decimal_profile,
                    self.sql_parity_profile,
                )?;
                if !*if_not_exists && self.get_table_schema(table_name)?.is_some() {
                    return Err(OxidbError::AlreadyExists {
                        name: format!("Table '{table_name}'"),
                    });
                }
                Ok(())
            }
            Command::SqlInsert { table_name, columns, values } => {
                let schema = self
                    .get_table_schema(table_name)?
                    .ok_or_else(|| OxidbError::TableNotFound(table_name.clone()))?;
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
                for col in &schema.columns {
                    if !col.is_nullable && !names.contains(col.name.as_str()) {
                        return Err(OxidbError::ConstraintViolation(format!(
                            "NOT NULL constraint failed for column '{}' in table '{table_name}'",
                            col.name
                        )));
                    }
                }
                let mut batch_keys = std::collections::HashSet::new();
                for row in values {
                    if row.len() != fields.len() {
                        return Err(unsupported());
                    }
                    let primary_value = &row[primary_index];
                    if !profile_column_value_matches(primary, primary_value) {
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
                        if !col.is_nullable && *value == DataType::Null {
                            return Err(OxidbError::ConstraintViolation(format!(
                                "NOT NULL constraint failed for column '{}' in table '{table_name}'",
                                col.name
                            )));
                        }
                        if !profile_column_value_matches(col, value) {
                            return Err(unsupported());
                        }
                    }
                }
                Ok(())
            }
            Command::Select { columns, source, condition, order_by, limit } => {
                let schema = self
                    .get_table_schema(source)?
                    .ok_or_else(|| OxidbError::TableNotFound(source.clone()))?;
                if limit.is_some() {
                    return Err(unsupported());
                }
                if let SelectColumnSpec::Specific(cols) = columns {
                    if cols.is_empty() {
                        return Err(OxidbError::SqlParsing(
                            "SELECT projection must contain at least one column".into(),
                        ));
                    }
                    for col_name in cols {
                        if !schema.columns.iter().any(|col| col.name == *col_name) {
                            return Err(OxidbError::SqlParsing(format!(
                                "Column '{col_name}' not found in table '{source}'"
                            )));
                        }
                    }
                }
                if let Some(order) = order_by {
                    if !self.decimal_profile {
                        return Err(unsupported());
                    }
                    super::select_execution::DecimalOrder::admit(&schema, columns, order)?;
                }
                if condition.is_some() {
                    check_predicate(&schema, condition)?;
                }
                Ok(())
            }
            Command::Update { source, assignments, condition } => {
                let schema = self
                    .get_table_schema(source)?
                    .ok_or_else(|| OxidbError::TableNotFound(source.clone()))?;
                check_predicate(&schema, condition)?;
                let mut assigned = std::collections::HashSet::new();
                for assignment in assignments {
                    let col = schema
                        .columns
                        .iter()
                        .find(|col| col.name == assignment.column)
                        .ok_or_else(unsupported)?;
                    if !assigned.insert(col.name.as_str()) {
                        return Err(OxidbError::ConstraintViolation(
                            "Duplicate UPDATE column".into(),
                        ));
                    }
                    if !col.is_nullable && assignment.value == DataType::Null {
                        return Err(OxidbError::ConstraintViolation(format!(
                            "NOT NULL constraint failed for column '{}' in table '{source}'",
                            col.name
                        )));
                    }
                    if col.is_primary_key || !profile_column_value_matches(col, &assignment.value) {
                        return Err(unsupported());
                    }
                }
                Ok(())
            }
            Command::SqlDelete { table_name, condition } => {
                let schema = self
                    .get_table_schema(table_name)?
                    .ok_or_else(|| OxidbError::TableNotFound(table_name.clone()))?;
                check_predicate(&schema, condition)
            }
            _ => Err(unsupported()),
        }
    }
}

fn condition_has_decimal(c: &crate::core::query::commands::SqlConditionTree) -> bool {
    use crate::core::query::commands::{ConditionValue, SqlConditionTree};
    use crate::core::types::DataType;
    let is_dec = |v: &ConditionValue| matches!(v, ConditionValue::Literal(DataType::Decimal(_)));
    let mut stack = vec![c];
    while let Some(node) = stack.pop() {
        match node {
            SqlConditionTree::Comparison(c) => {
                if is_dec(&c.value) {
                    return true;
                }
            }
            SqlConditionTree::And(a, b) | SqlConditionTree::Or(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            SqlConditionTree::Not(inner) => stack.push(inner),
            SqlConditionTree::InList { values, .. } => {
                if values.iter().any(is_dec) {
                    return true;
                }
            }
            SqlConditionTree::Between { low, high, .. } => {
                if is_dec(low) || is_dec(high) {
                    return true;
                }
            }
            SqlConditionTree::Like { pattern, .. } => {
                if is_dec(pattern) {
                    return true;
                }
            }
            SqlConditionTree::IsDistinctFrom { left, right, .. } => {
                if is_dec(left) || is_dec(right) {
                    return true;
                }
            }
            SqlConditionTree::BooleanLiteral(_) => {}
        }
    }
    false
}

fn contains_sql_decimal(command: &Command) -> bool {
    use crate::core::common::types::ColumnType;
    use crate::core::types::DataType;
    match command {
        Command::CreateTable { columns, .. } => {
            columns.iter().any(|col| matches!(col.data_type, ColumnType::Decimal(_)))
        }
        Command::SqlInsert { values, .. } => {
            values.cells().iter().any(|value| matches!(value, DataType::Decimal(_)))
        }
        Command::Select { condition, .. } | Command::SqlDelete { condition, .. } => {
            condition.as_ref().is_some_and(condition_has_decimal)
        }
        Command::Update { assignments, condition, .. } => {
            assignments.iter().any(|a| matches!(a.value, DataType::Decimal(_)))
                || condition.as_ref().is_some_and(condition_has_decimal)
        }
        _ => false,
    }
}
