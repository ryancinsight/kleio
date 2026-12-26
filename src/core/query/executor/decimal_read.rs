//! Committed access planner for the bounded leased Decimal catalog.
//! Active transactions and broad predicates retain the generic execution path.
use super::decimal_catalog::DecimalCatalog;
use super::profile_rows::decode_profile_row_for_schema;
use super::utils::legacy_sql_primary_key;
use super::QueryExecutor;
use crate::core::common::types::ColumnType;
use crate::core::common::OxidbError;
use crate::core::execution::operators::{filter::FilterOperator, project::ProjectionPlan};
use crate::core::execution::{ExecutionOperator, Tuple};
use crate::core::indexing::{decimal_key::DecimalIndexComparison, decimal_snapshot::DecimalLookup};
use crate::core::optimizer::Expression;
use crate::core::query::commands::{
    Command, ConditionValue, SelectColumnSpec, SqlConditionTree, SqlSimpleCondition,
};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::{DataType, Schema};
use std::collections::HashSet;
use std::sync::Arc;

enum DecimalReadSelector<'a> {
    Compare(DecimalLookup<'a>),
    Null,
    Nonnull,
}

/// Private access plan, tied to the current committed cache and exact WHERE
/// predicate. Full verified rows can also feed the existing mutation planner
/// before an implicit physical transaction starts.
pub(crate) struct NamedDecimalRead<'a> {
    catalog: &'a DecimalCatalog,
    selector: DecimalReadSelector<'a>,
    count: usize,
    predicate: &'a SqlSimpleCondition,
}

/// Complete, verified committed rows for exactly one implicit mutation.
/// Privately constructed before beginning that transaction; consumed once by
/// the existing UPDATE/DELETE pipeline rather than becoming a new write path.
pub(crate) struct ValidatedDecimalRows(Option<Vec<Box<[DataType]>>>);

impl ExecutionOperator for ValidatedDecimalRows {
    fn execute(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = Result<Tuple, OxidbError>> + Send + Sync>, OxidbError> {
        let rows = self.0.take().ok_or_else(|| {
            OxidbError::Internal("Indexed mutation input already consumed".into())
        })?;
        Ok(Box::new(rows.into_iter().map(|row| Ok(row.into_vec()))))
    }
}

impl<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static> QueryExecutor<S> {
    pub(crate) fn prepare_named_decimal_mutation(
        &self,
        command: &Command,
    ) -> Result<Option<ValidatedDecimalRows>, OxidbError> {
        let (table, condition) = match command {
            Command::Update { source, condition, .. } => (source, condition),
            Command::SqlDelete { table_name, condition } => (table_name, condition),
            _ => return Ok(None),
        };
        let Some(plan) = self.plan_named_decimal_read(table, condition.as_ref())? else {
            return Ok(None);
        };
        let schema = self
            .get_table_schema(table)?
            .ok_or_else(|| OxidbError::TableNotFound(table.clone()))?;
        let committed = self
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        self.execute_named_decimal_read(plan, &schema, &SelectColumnSpec::All, &committed)
            .map(|rows| ValidatedDecimalRows(Some(rows)))
            .map(Some)
    }
}

impl<S: KeyValueStore<Vec<u8>, Vec<u8>>> QueryExecutor<S> {
    pub(crate) fn plan_named_decimal_read<'a>(
        &'a self,
        table: &str,
        condition: Option<&'a SqlConditionTree>,
    ) -> Result<Option<NamedDecimalRead<'a>>, OxidbError> {
        // A mutable owner holds the sole writer lease. Any active physical
        // transaction has a distinct visibility set and must use the original
        // scan path rather than the cached committed index.
        if !self.physical_authority
            || !self.decimal_catalog_mode
            || self.poisoned
            || self.transaction_manager.current_active_transaction_id().is_some()
        {
            return Ok(None);
        }
        let Some(catalog) = self.decimal_catalog.as_ref() else {
            return Ok(None);
        };
        let Some(SqlConditionTree::Comparison(predicate)) = condition else {
            return Ok(None);
        };
        if !catalog.matches_owner(table, &predicate.column) {
            return Ok(None);
        }
        self.verify_decimal_catalog(catalog)?;
        use DecimalIndexComparison as C;
        let selector = match (&predicate.value, predicate.operator.as_str()) {
            (ConditionValue::Literal(DataType::Null), "IS NULL") => DecimalReadSelector::Null,
            (ConditionValue::Literal(DataType::Null), "IS NOT NULL") => {
                DecimalReadSelector::Nonnull
            }
            (ConditionValue::Literal(value), operator) => {
                let threshold = match value {
                    DataType::Decimal(value) => Some(*value),
                    DataType::Null => None,
                    _ => return Ok(None),
                };
                let comparison = match operator {
                    "=" => C::Eq,
                    "!=" => C::Ne,
                    "<" => C::Lt,
                    "<=" => C::Le,
                    ">" => C::Gt,
                    ">=" => C::Ge,
                    _ => return Ok(None),
                };
                DecimalReadSelector::Compare(catalog.snapshot().plan_lookup(comparison, threshold)?)
            }
            _ => return Ok(None),
        };
        let count = match &selector {
            DecimalReadSelector::Compare(lookup) => lookup.len(),
            DecimalReadSelector::Null => catalog.snapshot().null_rows(),
            DecimalReadSelector::Nonnull => catalog.snapshot().indexed_rows(),
        };
        // Exact candidate count includes NULL owner rows in the denominator.
        // Same-runner selectivity measurements support a conservative 75%
        // threshold; broad reads retain the existing scan path.
        let owner_rows = catalog.snapshot().indexed_rows() + catalog.snapshot().null_rows();
        if count * 4 > owner_rows * 3 {
            return Ok(None);
        }
        Ok(Some(NamedDecimalRead { catalog, selector, count, predicate }))
    }

    pub(super) fn execute_named_decimal_read(
        &self,
        plan: NamedDecimalRead<'_>,
        schema: &Arc<Schema>,
        projection: &SelectColumnSpec,
        committed: &HashSet<u64>,
    ) -> Result<Vec<Box<[DataType]>>, OxidbError> {
        let invariant =
            || OxidbError::Storage("Committed Decimal index and authoritative row disagree".into());
        self.verify_decimal_catalog(plan.catalog)?;
        let snapshot = plan.catalog.snapshot();
        let col = schema
            .columns
            .iter()
            .find(|col| col.name == snapshot.column())
            .ok_or_else(invariant)?;
        if col.data_type != ColumnType::Decimal(snapshot.descriptor()) {
            return Err(invariant());
        }
        let primary = schema
            .columns
            .iter()
            .find(|col| col.is_primary_key && col.data_type == ColumnType::Integer)
            .ok_or_else(invariant)?;
        // Validate projection before resolving even an empty index result.
        let indices = match projection {
            SelectColumnSpec::All => Vec::new(),
            SelectColumnSpec::Specific(columns) if columns.is_empty() => {
                return Err(OxidbError::SqlParsing(
                    "SELECT projection must contain at least one column".into(),
                ))
            }
            SelectColumnSpec::Specific(columns) => columns
                .iter()
                .map(|name| {
                    schema.get_column_index(name).ok_or_else(|| {
                        OxidbError::SqlParsing(format!(
                            "Column '{name}' not found in table '{}'",
                            snapshot.table()
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        };
        let mut projection = ProjectionPlan::new(indices);
        let ConditionValue::Literal(value) = &plan.predicate.value else {
            return Err(invariant());
        };
        let predicate = Expression::CompareOp {
            left: Box::new(Expression::Column(plan.predicate.column.clone())),
            op: plan.predicate.operator.clone(),
            right: Box::new(Expression::Literal(value.clone())),
        };
        // Keep the chosen cache and point hydration within the same
        // committed store read guard and exclusive writer lease.
        let store =
            self.store.read().map_err(|error| OxidbError::LockTimeout(error.to_string()))?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(plan.count)
            .map_err(|error| OxidbError::Execution(error.to_string()))?;
        // No row-byte or DB-wide scan clones. Derive the exact canonical
        // locator, validate owner and original predicate, fail closed if stale.
        let mut hydrate = |id| -> Result<(), OxidbError> {
            let key =
                legacy_sql_primary_key(snapshot.table(), &primary.name, &DataType::Integer(id));
            let bytes = store.borrowed_visible_value(&key, 0, committed)?.ok_or_else(invariant)?;
            let (actual, tuple) =
                decode_profile_row_for_schema(&key, bytes, snapshot.table(), schema)?;
            if actual != id
                || !FilterOperator::static_evaluate_predicate(&tuple, &predicate, Some(schema))?
            {
                return Err(invariant());
            }
            rows.push(projection.project(tuple)?.into_boxed_slice());
            Ok(())
        };
        // Iterate the borrowed range/null postings directly; no intermediate
        // Vec of primary locators is needed by SQL.
        match plan.selector {
            DecimalReadSelector::Compare(lookup) => {
                lookup.primary_keys().try_for_each(&mut hydrate)?
            }
            DecimalReadSelector::Null => {
                snapshot.null_primary_keys().iter().copied().try_for_each(&mut hydrate)?
            }
            DecimalReadSelector::Nonnull => {
                snapshot.nonnull_primary_keys().try_for_each(&mut hydrate)?
            }
        }
        Ok(rows)
    }
}
