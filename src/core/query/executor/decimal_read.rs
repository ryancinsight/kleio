//! Read-only access planner for the bounded leased Decimal catalog.
//! The generic legacy/mutation optimizer is deliberately not changed.
use super::decimal_catalog::DecimalCatalog;
use super::profile_rows::decode_profile_row_for_schema;
use super::utils::legacy_sql_primary_key;
use super::QueryExecutor;
use crate::core::common::types::{ColumnType, Decimal};
use crate::core::common::OxidbError;
use crate::core::execution::operators::{filter::FilterOperator, project::project_tuple};
use crate::core::indexing::decimal_key::DecimalIndexComparison;
use crate::core::optimizer::Expression;
use crate::core::query::commands::{
    ConditionValue, SelectColumnSpec, SqlConditionTree, SqlSimpleCondition,
};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::{DataType, Schema};
use std::collections::HashSet;
use std::sync::Arc;

enum DecimalReadSelector {
    Compare(DecimalIndexComparison, Option<Decimal>),
    Null,
    Nonnull,
}

/// Private access plan, tied to the current committed cache and exact WHERE
/// predicate. It is never used as an update/delete locator.
pub(crate) struct NamedDecimalRead<'a> {
    catalog: &'a DecimalCatalog,
    selector: DecimalReadSelector,
    predicate: &'a SqlSimpleCondition,
}

impl<S: KeyValueStore<Vec<u8>, Vec<u8>>> QueryExecutor<S> {
    pub(crate) fn plan_named_decimal_read<'a>(
        &'a self,
        table: &str,
        condition: Option<&'a SqlConditionTree>,
    ) -> Option<NamedDecimalRead<'a>> {
        // A mutable owner holds the sole writer lease. Any active physical
        // transaction has a distinct visibility set and must use the original
        // scan path rather than the cached committed index.
        if !self.physical_authority
            || !self.decimal_catalog_mode
            || self.poisoned
            || self.transaction_manager.current_active_transaction_id().is_some()
        {
            return None;
        }
        let catalog = self.decimal_catalog.as_ref()?;
        let SqlConditionTree::Comparison(predicate) = condition? else {
            return None;
        };
        if catalog.descriptor.table != table || catalog.descriptor.column != predicate.column {
            return None;
        }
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
                    _ => return None,
                };
                let comparison = match operator {
                    "=" => C::Eq,
                    "!=" => C::Ne,
                    "<" => C::Lt,
                    "<=" => C::Le,
                    ">" => C::Gt,
                    ">=" => C::Ge,
                    _ => return None,
                };
                DecimalReadSelector::Compare(comparison, threshold)
            }
            _ => return None,
        };
        Some(NamedDecimalRead { catalog, selector, predicate })
    }

    pub(super) fn execute_named_decimal_read(
        &self,
        plan: NamedDecimalRead<'_>,
        schema: &Arc<Schema>,
        projection: &SelectColumnSpec,
        committed: &HashSet<u64>,
    ) -> Result<Vec<Vec<DataType>>, OxidbError> {
        let invariant =
            || OxidbError::Storage("Committed Decimal index and authoritative row disagree".into());
        plan.catalog
            .verify_committed_revision(self.transaction_manager.latest_committed_tx_id())?;
        let snapshot = &plan.catalog.snapshot;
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
        let keys = match plan.selector {
            DecimalReadSelector::Compare(op, threshold) => snapshot.lookup(op, threshold)?,
            DecimalReadSelector::Null => snapshot.null_primary_keys().to_vec(),
            DecimalReadSelector::Nonnull => snapshot.nonnull_primary_keys().collect(),
        };
        let mut rows = Vec::new();
        rows.try_reserve_exact(keys.len())
            .map_err(|error| OxidbError::Execution(error.to_string()))?;
        // No row-byte or DB-wide scan clones. Derive the exact canonical
        // locator, validate owner and original predicate, fail closed if stale.
        for id in keys {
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
            rows.push(project_tuple(tuple, &indices)?);
        }
        Ok(rows)
    }
}
