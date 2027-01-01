mod three_valued;

use crate::core::common::types::value::{cmp_decimal_float, cmp_signed_float};
use crate::core::common::OxidbError;
use crate::core::execution::{ExecutionOperator, Tuple};
use crate::core::optimizer::Expression;
use crate::core::types::{schema::Schema, DataType};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::Arc;
use three_valued::eval_three_valued;
pub(crate) use three_valued::{like_match, Tribool};

pub struct FilterOperator {
    /// The input operator that provides tuples.
    input: Box<dyn ExecutionOperator + Send + Sync>,
    /// The expression used to filter tuples.
    predicate: Expression,
    /// The schema of the input tuples, used to resolve column names to indices
    schema: Option<Arc<Schema>>,
}

/// Order two values that the comparison `op` can take.
pub(crate) fn order(left: &DataType, right: &DataType, op: &str) -> Result<Ordering, OxidbError> {
    match (left, right) {
        (DataType::Integer(a), DataType::Integer(b)) => Ok(a.cmp(b)),
        (DataType::Decimal(a), DataType::Decimal(b)) => Ok(a.cmp(b)),
        (DataType::Float(a), DataType::Float(b)) => Ok(a.cmp(b)),
        (DataType::String(a), DataType::String(b)) => Ok(a.cmp(b)),
        (DataType::Boolean(a), DataType::Boolean(b)) => Ok(a.cmp(b)),
        (DataType::Date(a), DataType::Date(b)) => Ok(a.cmp(b)),
        (DataType::Time(a), DataType::Time(b)) => Ok(a.cmp(b)),
        (DataType::Timestamp(a), DataType::Timestamp(b)) => Ok(a.cmp(b)),
        (DataType::TimestampTz(a), DataType::TimestampTz(b)) => Ok(a.cmp(b)),
        (DataType::Interval(a), DataType::Interval(b)) => Ok(a.cmp(b)),
        (DataType::Uuid(a), DataType::Uuid(b)) => Ok(a.cmp(b)),
        (DataType::RawBytes(a), DataType::RawBytes(b)) => Ok(a.cmp(b)),
        // OrderedFloat puts NaN after all numbers.
        (DataType::Float(a), DataType::Integer(b)) => {
            Ok(cmp_signed_float(*b, a.0).map_or(Ordering::Greater, Ordering::reverse))
        }
        (DataType::Integer(a), DataType::Float(b)) => {
            Ok(cmp_signed_float(*a, b.0).unwrap_or(Ordering::Less))
        }
        (DataType::Decimal(a), DataType::Float(b)) => {
            Ok(cmp_decimal_float(*a, b.0).unwrap_or(Ordering::Less))
        }
        (DataType::Float(a), DataType::Decimal(b)) => {
            Ok(cmp_decimal_float(*b, a.0).map_or(Ordering::Greater, Ordering::reverse))
        }
        _ => Err(OxidbError::Type(format!("Type mismatch for '{op}' operator"))),
    }
}

/// Compare two non-null values for `=` / `!=` / `<>`, rejecting mismatched types.
pub(crate) fn equal(left: &DataType, right: &DataType, op: &str) -> Result<bool, OxidbError> {
    match (left, right) {
        (DataType::Integer(a), DataType::Float(b)) => {
            Ok(cmp_signed_float(*a, b.0).is_some_and(Ordering::is_eq))
        }
        (DataType::Float(a), DataType::Integer(b)) => {
            Ok(cmp_signed_float(*b, a.0).is_some_and(Ordering::is_eq))
        }
        (DataType::Decimal(a), DataType::Float(b)) => {
            Ok(cmp_decimal_float(*a, b.0).is_some_and(Ordering::is_eq))
        }
        (DataType::Float(a), DataType::Decimal(b)) => {
            Ok(cmp_decimal_float(*b, a.0).is_some_and(Ordering::is_eq))
        }
        _ if std::mem::discriminant(left) == std::mem::discriminant(right) => Ok(left == right),
        _ => Err(OxidbError::Type(format!("Type mismatch for '{op}' operator"))),
    }
}

/// Ensure every column referenced in `expr` exists in `schema` so unknown columns
/// fail explicitly even when the input table is empty.
fn validate_predicate_columns(expr: &Expression, schema: &Schema) -> Result<(), OxidbError> {
    match expr {
        Expression::Column(col_name) => {
            if schema.get_column_index(col_name).is_none() {
                return Err(OxidbError::InvalidInput {
                    message: format!("Column '{col_name}' not found in schema"),
                });
            }
            Ok(())
        }
        Expression::CompareOp { left, right, .. }
        | Expression::BinaryOp { left, right, .. }
        | Expression::IsDistinctFrom { left, right, .. } => {
            validate_predicate_columns(left, schema)?;
            validate_predicate_columns(right, schema)
        }
        Expression::InList { expr, list, .. } => {
            validate_predicate_columns(expr, schema)?;
            for item in list {
                validate_predicate_columns(item, schema)?;
            }
            Ok(())
        }
        Expression::Between { expr, low, high, .. } => {
            validate_predicate_columns(expr, schema)?;
            validate_predicate_columns(low, schema)?;
            validate_predicate_columns(high, schema)
        }
        Expression::Like { expr, pattern, .. } => {
            validate_predicate_columns(expr, schema)?;
            validate_predicate_columns(pattern, schema)
        }
        Expression::UnaryOp { expr, .. } => validate_predicate_columns(expr, schema),
        Expression::Literal(_) => Ok(()),
    }
}

impl FilterOperator {
    #[must_use]
    pub fn new(input: Box<dyn ExecutionOperator + Send + Sync>, predicate: Expression) -> Self {
        Self { input, predicate, schema: None }
    }

    #[must_use]
    pub fn with_schema(
        input: Box<dyn ExecutionOperator + Send + Sync>,
        predicate: Expression,
        schema: Arc<Schema>,
    ) -> Self {
        Self { input, predicate, schema: Some(schema) }
    }

    // Static version of evaluate_predicate for use in the closure
    /// Evaluates a predicate against a tuple.
    ///
    /// This is a static method used internally by the `FilterOperator`.
    ///
    /// # Arguments
    /// * `tuple` - The tuple to evaluate the predicate against.
    /// * `predicate` - The expression representing the predicate.
    /// * `schema` - Optional schema to resolve column names to indices.
    ///
    /// # Returns
    /// * `Ok(true)` if the predicate evaluates to true for the tuple.
    /// * `Ok(false)` if the predicate evaluates to false for the tuple.
    /// * `Err(OxidbError)` if an error occurs during evaluation (e.g., type mismatch, unimplemented operator).
    pub(crate) fn static_evaluate_predicate(
        tuple: &Tuple,
        predicate: &Expression,
        schema: Option<&Arc<Schema>>,
    ) -> Result<bool, OxidbError> {
        Ok(eval_three_valued(tuple, predicate, schema)? == Tribool::True)
    }

    pub(super) fn eval_operand<'a>(
        tuple: &'a Tuple,
        expr: &Expression,
        schema: Option<&Arc<Schema>>,
    ) -> Result<Cow<'a, DataType>, OxidbError> {
        Self::evaluate_expression_to_datatype(tuple, expr, schema)
    }

    /// Helper function to evaluate an expression to a concrete `DataType`.
    /// Supports Literal and Column expressions.
    /// For Column expressions, it attempts to resolve column names against a `DataType::Map`
    /// assumed to be the first element of the tuple.
    fn evaluate_expression_to_datatype<'a>(
        // Lifetime 'a tied to tuple
        tuple: &'a Tuple,
        expr: &Expression,
        schema: Option<&Arc<Schema>>,
    ) -> Result<Cow<'a, DataType>, OxidbError> {
        match expr {
            Expression::Literal(val) => Ok(Cow::Owned(val.clone())), // Literals are cloned
            Expression::Column(col_name) => {
                // First, try to resolve column name using schema if available
                if let Some(schema) = schema {
                    let column_index = schema.get_column_index(col_name).ok_or_else(|| {
                        OxidbError::InvalidInput {
                            message: format!("Column '{col_name}' not found in schema"),
                        }
                    })?;
                    if column_index >= tuple.len() {
                        return Err(OxidbError::Internal(format!(
                            "Column index {} (for column '{}') out of bounds for tuple with len {}.",
                            column_index,
                            col_name,
                            tuple.len()
                        )));
                    }
                    return Ok(Cow::Borrowed(&tuple[column_index]));
                }

                // If schema is not available or column not found, try parsing as numeric index
                if let Ok(column_index) = col_name.parse::<usize>() {
                    if column_index >= tuple.len() {
                        return Err(OxidbError::Internal(format!(
                            "Column index {} out of bounds for tuple with len {}.",
                            column_index,
                            tuple.len()
                        )));
                    }
                    Ok(Cow::Borrowed(&tuple[column_index]))
                } else {
                    // If not a usize and no schema available, assume it's a named column for a map.
                    // This is specific to how UPDATE works: the SELECT sub-query for UPDATE
                    // should yield full DataType::Map rows if filtering by name is intended.
                    // We assume the map is the first (and likely only) element in the tuple.
                    // If not a usize, assume it's a named column for a map.
                    // The TableScanOperator now produces: vec![key_data_type, row_data_type]
                    // So, the actual row data (e.g., a map) is at tuple[1].
                    if tuple.len() < 2 {
                        return Err(OxidbError::Internal(format!(
                            "Tuple too short ({}) for named column lookup ('{}'). Expected at least 2 elements (key, map).",
                            tuple.len(), col_name
                        )));
                    }
                    match &tuple[1] { // Check tuple[1] for the map
                        DataType::Map(map_data) => {
                            let key_bytes = col_name.as_bytes().to_vec();

                            // Direct lookup with raw bytes - this should work since INSERT stores column names as raw bytes
                            if let Some(data_type_value) = map_data.0.get(&key_bytes) {
                                return Ok(Cow::Borrowed(data_type_value));
                            }

                            // Debug: Print available keys to help diagnose the issue
                            let available_keys: Vec<String> = map_data.0.keys()
                                .map(|k| String::from_utf8_lossy(k).to_string())
                                .collect();

                            Err(OxidbError::InvalidInput { message: format!(
                                "Column '{col_name}' not found in map at tuple[1]. Available keys: {available_keys:?}"
                            )})
                        }
                        _ => Err(OxidbError::Type(format!(
                            "Expected DataType::Map at tuple[1] for named column lookup ('{}'), but found {:?}.",
                            col_name, tuple[1]
                        ))),
                    }
                }
            }
            _ => Err(OxidbError::NotImplemented {
                feature:
                    "Expression type not supported for direct DataType evaluation in predicate."
                        .to_string(),
            }),
        }
    }
}

impl ExecutionOperator for FilterOperator {
    fn execute(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = Result<Tuple, OxidbError>> + Send + Sync>, OxidbError> {
        if let Some(ref schema) = self.schema {
            validate_predicate_columns(&self.predicate, schema)?;
        }
        let input_iter = self.input.execute()?;
        let predicate_clone = self.predicate.clone();
        let schema_clone = self.schema.clone();

        let iterator = input_iter.filter_map(move |tuple_result| match tuple_result {
            Ok(tuple) => match Self::static_evaluate_predicate(
                &tuple,
                &predicate_clone,
                schema_clone.as_ref(),
            ) {
                Ok(true) => Some(Ok(tuple)),
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            },
            Err(e) => Some(Err(e)),
        });
        Ok(Box::new(iterator))
    }
}

#[cfg(test)]
mod tests;
