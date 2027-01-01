use super::planner::ScanShape;
use super::utils::datatype_to_ast_literal;
use super::{ExecutionResult, QueryExecutor};
use crate::core::common::OxidbError; // Changed
use crate::core::query::commands::{SelectColumnSpec, SqlOrderByExpr, SqlOrderDirection}; // Removed SqlCondition, Key
use crate::core::query::sql::ast::{SelectColumn, Statement as AstStatement}; // Removed AstCondition, AstLiteralValue
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;
use std::collections::HashSet;
use std::sync::Arc; // Import the helper

// ORDER BY is a bounded result sort, not a streaming scan or index. An
// admitted key is always present in each projected row.
const MAX_DECIMAL_SORT_ROWS: usize = 100_000;

fn decimal_sort_bound_error() -> OxidbError {
    OxidbError::NotImplemented { feature: "Decimal ORDER BY exceeds 100,000-row sort bound".into() }
}

fn push_decimal_sort_row(
    rows: &mut Vec<Box<[DataType]>>,
    row: Box<[DataType]>,
) -> Result<(), OxidbError> {
    if rows.len() >= MAX_DECIMAL_SORT_ROWS {
        return Err(decimal_sort_bound_error());
    }
    if rows.len() == rows.capacity() {
        // Geometric growth with a final capped reservation avoids extending
        // the result-row vector to the next power of two past its limit.
        let additional = rows.capacity().max(4).min(MAX_DECIMAL_SORT_ROWS - rows.len());
        rows.try_reserve_exact(additional).map_err(|error| {
            OxidbError::Execution(format!(
                "Unable to reserve Decimal ORDER BY result rows: {error}"
            ))
        })?;
    }
    rows.push(row);
    Ok(())
}

pub(super) struct DecimalOrder {
    key: usize,
    descending: bool,
    primary: Option<(usize, bool)>,
}

impl DecimalOrder {
    pub(super) fn admit(
        schema: &crate::core::types::Schema,
        projection: &SelectColumnSpec,
        order: &[SqlOrderByExpr],
    ) -> Result<Self, OxidbError> {
        use crate::core::common::types::ColumnType;
        let unsupported = || {
            OxidbError::NotImplemented {
            feature: "Decimal ORDER BY requires a projected Decimal column and optional projected integer primary-key tie-breaker".into(),
        }
        };
        let resolve = |expr: &SqlOrderByExpr| {
            let column = schema
                .columns
                .iter()
                .find(|column| column.name == expr.expression)
                .ok_or_else(unsupported)?;
            let index = match projection {
                SelectColumnSpec::All => {
                    schema.columns.iter().position(|candidate| candidate.name == column.name)
                }
                SelectColumnSpec::Specific(columns) => {
                    columns.iter().position(|name| name == &column.name)
                }
            }
            .ok_or_else(unsupported)?;
            Ok::<_, OxidbError>((
                column,
                index,
                matches!(expr.direction, Some(SqlOrderDirection::Desc)),
            ))
        };
        let [first, tail @ ..] = order else {
            return Err(unsupported());
        };
        let (column, key, descending) = resolve(first)?;
        if !matches!(column.data_type, ColumnType::Decimal(_)) {
            return Err(unsupported());
        }
        let primary = match tail {
            [] => None,
            [tie] => {
                let (column, index, descending) = resolve(tie)?;
                if !column.is_primary_key || column.data_type != ColumnType::Integer {
                    return Err(unsupported());
                }
                Some((index, descending))
            }
            _ => return Err(unsupported()),
        };
        Ok(Self { key, descending, primary })
    }

    fn sort(&self, rows: &mut [Box<[DataType]>]) -> Result<(), OxidbError> {
        use std::cmp::Ordering;
        if rows.len() > MAX_DECIMAL_SORT_ROWS {
            return Err(decimal_sort_bound_error());
        }

        for row in rows.iter() {
            if !matches!(row.get(self.key), Some(DataType::Decimal(_) | DataType::Null))
                || self
                    .primary
                    .is_some_and(|(index, _)| !matches!(row.get(index), Some(DataType::Integer(_))))
            {
                return Err(OxidbError::Storage(
                    "Decimal ORDER BY encountered a noncanonical typed row".into(),
                ));
            }
        }
        // Stable within equal keys. PostgreSQL default NULL placement is
        // last for ASC and first for DESC; explicit PK order breaks ties.
        rows.sort_by(|a, b| {
            let ordered = match (&a[self.key], &b[self.key]) {
                (DataType::Decimal(a), DataType::Decimal(b)) => a.cmp(b),
                (DataType::Decimal(_), DataType::Null) => Ordering::Less,
                (DataType::Null, DataType::Decimal(_)) => Ordering::Greater,
                (DataType::Null, DataType::Null) => Ordering::Equal,
                _ => unreachable!("sort rows validated before comparison"),
            };
            let ordered = if self.descending { ordered.reverse() } else { ordered };
            ordered.then_with(|| {
                let Some((index, descending)) = self.primary else {
                    return Ordering::Equal;
                };
                let (DataType::Integer(a), DataType::Integer(b)) = (&a[index], &b[index]) else {
                    unreachable!("tie rows validated before comparison")
                };
                let order = a.cmp(b);
                if descending {
                    order.reverse()
                } else {
                    order
                }
            })
        });
        Ok(())
    }
}
// Make sure KeyValueStore is Send + Sync + 'static for build_execution_tree
impl<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static> QueryExecutor<S> {
    /// Handles a SELECT query.
    /// This involves:
    /// 1. Determining the transaction context (snapshot ID, committed IDs).
    /// 2. Converting the SELECT command into an AST statement.
    /// 3. Building an initial query plan using the optimizer.
    /// 4. Optimizing the query plan.
    /// 5. Building an execution tree from the optimized plan.
    /// 6. Executing the tree and collecting the results.
    pub(crate) fn handle_select(
        &mut self,
        select_columns_spec: SelectColumnSpec,
        source_table_name: String,
        condition_opt: Option<crate::core::query::commands::SqlConditionTree>, // Changed
        order_by: Option<&[SqlOrderByExpr]>,
    ) -> Result<ExecutionResult, OxidbError> {
        let snapshot_id: crate::core::common::types::TransactionId; // Explicitly TransactionId
        let committed_ids_vec: Vec<crate::core::common::types::TransactionId>;

        if let Some(active_tx) = self.transaction_manager.get_active_transaction() {
            snapshot_id = active_tx.id; // This is TransactionId
            committed_ids_vec = self.transaction_manager.get_committed_tx_ids_snapshot();
        } else {
            // For a SELECT without an active transaction, snapshot should see all committed data.
            // Using TransactionId(0) as a convention.
            snapshot_id = self
                .transaction_manager
                .current_active_transaction_id()
                .unwrap_or(crate::core::common::types::TransactionId(0));
            committed_ids_vec = self.transaction_manager.get_committed_tx_ids_snapshot();
        }

        // Map Vec<TransactionId> to HashSet<u64> for use with store.get() if needed by planner/execution tree
        let committed_ids_u64_set =
            Arc::new(committed_ids_vec.into_iter().map(|id| id.0).collect::<HashSet<u64>>());

        let schema = self
            .get_table_schema(&source_table_name)?
            .ok_or_else(|| OxidbError::TableNotFound(source_table_name.clone()))?;
        let order = order_by
            .map(|order| DecimalOrder::admit(&schema, &select_columns_spec, order))
            .transpose()?;
        let columns: Vec<String> = match &select_columns_spec {
            SelectColumnSpec::All => {
                schema.columns.iter().map(|column| column.name.clone()).collect()
            }
            SelectColumnSpec::Specific(columns) => columns.clone(),
        };
        // Active transaction queries retain the ordinary execution tree for
        // read-your-writes semantics. Idle mutations independently prepare
        // complete committed rows before their physical transaction begins.
        if self.decimal_catalog_mode
            && matches!(&select_columns_spec, SelectColumnSpec::Specific(columns) if columns.is_empty())
        {
            return Err(OxidbError::SqlParsing(
                "SELECT projection must contain at least one column".into(),
            ));
        }
        if let Some(plan) =
            self.plan_named_decimal_read(&source_table_name, condition_opt.as_ref())?
        {
            let mut rows = self.execute_named_decimal_read(
                plan,
                &schema,
                &select_columns_spec,
                &committed_ids_u64_set,
            )?;
            if let Some(order) = order {
                order.sort(&mut rows)?;
            }
            return Ok(ExecutionResult::Query { columns, rows });
        }
        let ast_select_items = match select_columns_spec {
            SelectColumnSpec::All => vec![SelectColumn::Asterisk],
            SelectColumnSpec::Specific(cols) => {
                cols.into_iter().map(SelectColumn::ColumnName).collect()
            }
        };

        // Convert Option<commands::SqlConditionTree> to Option<ast::ConditionTree>
        let ast_condition_tree_opt: Option<crate::core::query::sql::ast::ConditionTree> =
            match condition_opt {
                Some(sql_cond_tree) => {
                    Some(command_condition_tree_to_ast_condition_tree(&sql_cond_tree, self)?)
                } // Pass self if needed by helper
                None => None,
            };

        let ast_statement = AstStatement::Select(crate::core::query::sql::ast::SelectStatement {
            columns: ast_select_items,
            from_clause: crate::core::query::sql::ast::TableReference {
                name: source_table_name,
                alias: None,
            },
            joins: Vec::new(),                 // Added new empty joins vector
            condition: ast_condition_tree_opt, // Changed
            group_by: None,
            having: None,
            order_by: None,
            limit: None,
        });

        let initial_plan = self.optimizer.build_initial_plan(&ast_statement)?;
        let optimized_plan =
            self.optimizer.optimize_with_indexes(initial_plan, &self.index_manager)?;

        let mut execution_tree_root = self.build_tree(
            optimized_plan,
            snapshot_id.0,
            committed_ids_u64_set,
            ScanShape::SqlRow,
        )?; // Pass snapshot_id.0 (u64)

        let results_iter = execution_tree_root.execute()?;
        let mut rows: Vec<Box<[DataType]>> = Vec::new();

        for tuple_result in results_iter {
            let tuple = tuple_result?;
            if tuple.len() != columns.len() {
                return Err(OxidbError::Internal(format!(
                    "SQL projection produced {} cells for {} columns",
                    tuple.len(),
                    columns.len()
                )));
            }
            let row = tuple.into_boxed_slice();
            if order.is_some() {
                push_decimal_sort_row(&mut rows, row)?;
            } else {
                rows.push(row);
            }
        }

        if let Some(order) = order {
            order.sort(&mut rows)?;
        }
        Ok(ExecutionResult::Query { columns, rows })
    }
}

// Helper function to convert commands::SqlConditionTree to ast::ConditionTree
fn condition_value_to_ast(
    value: &crate::core::query::commands::ConditionValue,
) -> Result<crate::core::query::sql::ast::AstExpressionValue, OxidbError> {
    match value {
        crate::core::query::commands::ConditionValue::Literal(lit) => {
            Ok(crate::core::query::sql::ast::AstExpressionValue::Literal(datatype_to_ast_literal(
                lit,
            )?))
        }
        crate::core::query::commands::ConditionValue::Column(col_name) => {
            Ok(crate::core::query::sql::ast::AstExpressionValue::ColumnIdentifier(col_name.clone()))
        }
    }
}

pub(super) fn command_condition_tree_to_ast_condition_tree<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
>(
    sql_tree: &crate::core::query::commands::SqlConditionTree,
    _executor: &QueryExecutor<S>, // May be needed if type conversion requires context, e.g. schema
) -> Result<crate::core::query::sql::ast::ConditionTree, OxidbError> {
    use crate::core::query::commands::SqlConditionTree as Src;
    use crate::core::query::sql::ast::ConditionTree as Dst;

    enum Frame<'a> {
        Visit(&'a Src),
        BuildAnd,
        BuildOr,
        BuildNot,
    }

    let mut work = vec![Frame::Visit(sql_tree)];
    let mut results: Vec<Dst> = Vec::new();

    while let Some(frame) = work.pop() {
        match frame {
            Frame::Visit(node) => match node {
                Src::Comparison(sql_simple_cond) => {
                    results.push(Dst::Comparison(crate::core::query::sql::ast::Condition {
                        column: sql_simple_cond.column.clone(),
                        operator: sql_simple_cond.operator.clone(),
                        value: condition_value_to_ast(&sql_simple_cond.value)?,
                    }));
                }
                Src::And(left_sql, right_sql) => {
                    work.push(Frame::BuildAnd);
                    work.push(Frame::Visit(right_sql));
                    work.push(Frame::Visit(left_sql));
                }
                Src::Or(left_sql, right_sql) => {
                    work.push(Frame::BuildOr);
                    work.push(Frame::Visit(right_sql));
                    work.push(Frame::Visit(left_sql));
                }
                Src::Not(sql_cond) => {
                    work.push(Frame::BuildNot);
                    work.push(Frame::Visit(sql_cond));
                }
                Src::InList { column, values, negated } => {
                    results.push(Dst::InList {
                        column: column.clone(),
                        values: values
                            .iter()
                            .map(condition_value_to_ast)
                            .collect::<Result<Vec<_>, _>>()?,
                        negated: *negated,
                    });
                }
                Src::Between { column, low, high, negated } => {
                    results.push(Dst::Between {
                        column: column.clone(),
                        low: condition_value_to_ast(low)?,
                        high: condition_value_to_ast(high)?,
                        negated: *negated,
                    });
                }
                Src::Like { column, pattern, case_insensitive, negated } => {
                    results.push(Dst::Like {
                        column: column.clone(),
                        pattern: condition_value_to_ast(pattern)?,
                        case_insensitive: *case_insensitive,
                        negated: *negated,
                    });
                }
                Src::IsDistinctFrom { left, right, negated } => {
                    results.push(Dst::IsDistinctFrom {
                        left: condition_value_to_ast(left)?,
                        right: condition_value_to_ast(right)?,
                        negated: *negated,
                    });
                }
                Src::BooleanLiteral(value) => results.push(Dst::BooleanLiteral(*value)),
            },
            Frame::BuildAnd => {
                let right = results.pop().ok_or_else(|| {
                    OxidbError::Internal("Condition conversion stack underflow".to_string())
                })?;
                let left = results.pop().ok_or_else(|| {
                    OxidbError::Internal("Condition conversion stack underflow".to_string())
                })?;
                results.push(Dst::And(Box::new(left), Box::new(right)));
            }
            Frame::BuildOr => {
                let right = results.pop().ok_or_else(|| {
                    OxidbError::Internal("Condition conversion stack underflow".to_string())
                })?;
                let left = results.pop().ok_or_else(|| {
                    OxidbError::Internal("Condition conversion stack underflow".to_string())
                })?;
                results.push(Dst::Or(Box::new(left), Box::new(right)));
            }
            Frame::BuildNot => {
                let inner = results.pop().ok_or_else(|| {
                    OxidbError::Internal("Condition conversion stack underflow".to_string())
                })?;
                results.push(Dst::Not(Box::new(inner)));
            }
        }
    }

    results
        .pop()
        .ok_or_else(|| OxidbError::Internal("Condition conversion produced no result".to_string()))
}

#[cfg(test)]
mod decimal_order_tests {
    use super::*;
    use crate::core::common::types::Decimal;
    #[test]
    fn decimal_order_bound_and_stability_without_database_io() {
        let order = DecimalOrder { key: 0, descending: false, primary: None };
        let d = DataType::Decimal(Decimal::parse_literal("1").unwrap());
        let equivalent = DataType::Decimal(Decimal::parse_literal("1.000").unwrap());
        let mut rows = vec![
            vec![d, DataType::Integer(2)].into_boxed_slice(),
            vec![equivalent, DataType::Integer(1)].into_boxed_slice(),
            vec![DataType::Null, DataType::Integer(3)].into_boxed_slice(),
        ];
        order.sort(&mut rows).unwrap();
        assert_eq!(
            rows.iter().map(|row| row[1].clone()).collect::<Vec<_>>(),
            vec![DataType::Integer(2), DataType::Integer(1), DataType::Integer(3)]
        );
        let mut capped = Vec::new();
        for _ in 0..MAX_DECIMAL_SORT_ROWS {
            push_decimal_sort_row(&mut capped, Vec::new().into_boxed_slice()).unwrap();
            assert!(capped.capacity() <= MAX_DECIMAL_SORT_ROWS);
        }
        assert_eq!(capped.len(), MAX_DECIMAL_SORT_ROWS);
        let capacity = capped.capacity();
        assert!(push_decimal_sort_row(&mut capped, Vec::new().into_boxed_slice()).is_err());
        assert_eq!((capped.len(), capped.capacity()), (MAX_DECIMAL_SORT_ROWS, capacity));
        let mut oversized = vec![Vec::new().into_boxed_slice(); MAX_DECIMAL_SORT_ROWS + 1];
        assert!(matches!(order.sort(&mut oversized), Err(OxidbError::NotImplemented { .. })));
        assert!(oversized.iter().all(|row| row.is_empty()));
        let mut invalid = vec![
            vec![DataType::Integer(2)].into_boxed_slice(),
            vec![DataType::Null].into_boxed_slice(),
        ];
        let before = invalid.clone();
        assert!(order.sort(&mut invalid).is_err());
        assert_eq!(invalid, before);
    }
}
