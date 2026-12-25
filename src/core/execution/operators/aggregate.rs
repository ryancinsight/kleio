use crate::core::common::OxidbError;
use crate::core::execution::{ExecutionOperator, Tuple};
use crate::core::query::sql::ast::AggregateFunction;
use crate::core::types::DataType;
use std::collections::HashMap;

pub struct AggregateOperator {
    input: Box<dyn ExecutionOperator + Send + Sync>,
    aggregates: Vec<AggregateSpec>,
    group_by_indices: Vec<usize>,
}

#[derive(Clone)]
pub struct AggregateSpec {
    pub function: AggregateFunction,
    pub column_index: Option<usize>, // None for COUNT(*)
    pub alias: Option<String>,
}

impl AggregateOperator {
    pub fn new(
        input: Box<dyn ExecutionOperator + Send + Sync>,
        aggregates: Vec<AggregateSpec>,
        group_by_indices: Vec<usize>,
    ) -> Self {
        Self { input, aggregates, group_by_indices }
    }
}

impl ExecutionOperator for AggregateOperator {
    fn execute(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = Result<Tuple, OxidbError>> + Send + Sync>, OxidbError> {
        let input_iter = self.input.execute()?;
        let aggregates = self.aggregates.clone();
        // Avoid cloning by using reference to group_by_indices
        let group_by_indices = &self.group_by_indices;

        // Collect all rows to compute aggregates (unavoidable for aggregate operations)
        let rows: Result<Vec<Tuple>, OxidbError> = input_iter.collect();
        let rows = rows?;

        if group_by_indices.is_empty() {
            // No GROUP BY - single result row
            let result = compute_aggregates_no_group(&rows, &aggregates)?;
            Ok(Box::new(std::iter::once(Ok(result))))
        } else {
            // GROUP BY - group rows and compute aggregates per group
            let grouped_results =
                compute_aggregates_with_group(&rows, &aggregates, group_by_indices)?;
            Ok(Box::new(grouped_results.into_iter().map(Ok)))
        }
    }
}

enum SumState {
    Empty,
    Int(i64),
    Float(f64),
    Decimal { coeff: i128, scale: u8 },
}

fn add_decimal_scaled(
    coeff_a: i128,
    scale_a: u8,
    coeff_b: i128,
    scale_b: u8,
) -> Result<(i128, u8), OxidbError> {
    let target_scale = scale_a.max(scale_b);
    let scale_coeff = |c: i128, s: u8| -> Result<i128, OxidbError> {
        let diff = u32::from(target_scale - s);
        let factor = 10_i128
            .checked_pow(diff)
            .ok_or_else(|| OxidbError::Execution("SUM decimal scale overflow".to_string()))?;
        c.checked_mul(factor)
            .ok_or_else(|| OxidbError::Execution("SUM decimal overflow".to_string()))
    };
    let a = scale_coeff(coeff_a, scale_a)?;
    let b = scale_coeff(coeff_b, scale_b)?;
    let sum = a
        .checked_add(b)
        .ok_or_else(|| OxidbError::Execution("SUM decimal overflow".to_string()))?;
    Ok((sum, target_scale))
}

fn compute_sum(rows: &[Tuple], col_idx: usize) -> Result<DataType, OxidbError> {
    let mut state = SumState::Empty;
    for val in rows.iter().filter_map(|row| row.get(col_idx)) {
        state = match (state, val) {
            (s, DataType::Null) => s,
            (SumState::Empty, DataType::Integer(i)) => SumState::Int(*i),
            (SumState::Empty, DataType::Float(f)) => SumState::Float(f.0),
            (SumState::Empty, DataType::Decimal(d)) => {
                SumState::Decimal { coeff: d.coefficient(), scale: d.scale() }
            }
            (SumState::Int(acc), DataType::Integer(i)) => SumState::Int(
                acc.checked_add(*i)
                    .ok_or_else(|| OxidbError::Execution("SUM integer overflow".to_string()))?,
            ),
            (SumState::Int(acc), DataType::Float(f)) => SumState::Float(acc as f64 + f.0),
            (SumState::Float(acc), DataType::Integer(i)) => SumState::Float(acc + *i as f64),
            (SumState::Float(acc), DataType::Float(f)) => SumState::Float(acc + f.0),
            (SumState::Decimal { coeff, scale }, DataType::Decimal(d)) => {
                let (sum, target_scale) =
                    add_decimal_scaled(coeff, scale, d.coefficient(), d.scale())?;
                SumState::Decimal { coeff: sum, scale: target_scale }
            }
            (SumState::Decimal { .. }, DataType::Integer(_) | DataType::Float(_))
            | (SumState::Int(_) | SumState::Float(_), DataType::Decimal(_)) => {
                return Err(OxidbError::Type(
                    "SUM cannot mix Decimal with Integer or Float values".to_string(),
                ));
            }
            _ => return Err(OxidbError::Type("SUM requires numeric values".to_string())),
        };
    }

    match state {
        SumState::Empty => Ok(DataType::Null),
        SumState::Int(s) => Ok(DataType::Integer(s)),
        SumState::Float(s) => Ok(DataType::Float(crate::core::types::OrderedFloat(s))),
        SumState::Decimal { coeff, scale } => {
            crate::core::common::types::Decimal::from_coefficient(coeff, scale)
                .map(DataType::Decimal)
                .map_err(|e| OxidbError::Execution(format!("SUM decimal overflow: {e}")))
        }
    }
}

fn compute_aggregates_no_group(
    rows: &[Tuple],
    aggregates: &[AggregateSpec],
) -> Result<Tuple, OxidbError> {
    let mut result = Vec::new();

    for agg in aggregates {
        let value = match agg.function {
            AggregateFunction::Count => {
                if let Some(col_idx) = agg.column_index {
                    // COUNT(column) - count non-null values
                    let count = rows
                        .iter()
                        .filter(|row| {
                            row.get(col_idx).is_some_and(|v| !matches!(v, DataType::Null))
                        })
                        .count();
                    DataType::Integer(count as i64)
                } else {
                    // COUNT(*)
                    DataType::Integer(rows.len() as i64)
                }
            }
            AggregateFunction::Sum => {
                if let Some(col_idx) = agg.column_index {
                    compute_sum(rows, col_idx)?
                } else {
                    return Err(OxidbError::Execution("SUM requires a column".to_string()));
                }
            }
            AggregateFunction::Avg => {
                if let Some(col_idx) = agg.column_index {
                    let mut float_sum = 0.0f64;
                    let mut dec_state: Option<(i128, u8)> = None;
                    let mut count = 0usize;
                    for val in rows.iter().filter_map(|row| row.get(col_idx)) {
                        match (dec_state, val) {
                            (_, DataType::Null) => {}
                            (None, DataType::Integer(i)) => {
                                float_sum += *i as f64;
                                count += 1;
                            }
                            (None, DataType::Float(f)) => {
                                float_sum += f.0;
                                count += 1;
                            }
                            (None, DataType::Decimal(d)) if count == 0 => {
                                dec_state = Some((d.coefficient(), d.scale()));
                                count = 1;
                            }
                            (Some((coeff, scale)), DataType::Decimal(d)) => {
                                dec_state = Some(add_decimal_scaled(
                                    coeff,
                                    scale,
                                    d.coefficient(),
                                    d.scale(),
                                )?);
                                count += 1;
                            }
                            _ => {
                                return Err(OxidbError::Type(
                                    "AVG requires compatible numeric values".to_string(),
                                ));
                            }
                        }
                    }
                    if count == 0 {
                        DataType::Null
                    } else if let Some((coeff, scale)) = dec_state {
                        let sum_dec =
                            crate::core::common::types::Decimal::from_coefficient(coeff, scale)
                                .map_err(|e| {
                                    OxidbError::Execution(format!("AVG decimal overflow: {e}"))
                                })?;
                        let divisor =
                            crate::core::common::types::Decimal::from_coefficient(count as i128, 0)
                                .map_err(|e| {
                                    OxidbError::Execution(format!("AVG count overflow: {e}"))
                                })?;
                        let target_scale = scale.max(6);
                        sum_dec
                            .checked_div_scaled(divisor, target_scale)
                            .map(DataType::Decimal)
                            .map_err(|e| {
                                OxidbError::Execution(format!("AVG decimal division: {e}"))
                            })?
                    } else {
                        DataType::Float(crate::core::types::OrderedFloat(float_sum / count as f64))
                    }
                } else {
                    return Err(OxidbError::Execution("AVG requires a column".to_string()));
                }
            }
            AggregateFunction::Min => {
                if let Some(col_idx) = agg.column_index {
                    let mut min_value: Option<DataType> = None;
                    for row in rows {
                        if let Some(val) = row.get(col_idx) {
                            if !matches!(val, DataType::Null) {
                                match &min_value {
                                    None => min_value = Some(val.clone()),
                                    Some(current_min) => {
                                        if val < current_min {
                                            min_value = Some(val.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    min_value.unwrap_or(DataType::Null)
                } else {
                    return Err(OxidbError::Execution("MIN requires a column".to_string()));
                }
            }
            AggregateFunction::Max => {
                if let Some(col_idx) = agg.column_index {
                    let mut max_value: Option<DataType> = None;
                    for row in rows {
                        if let Some(val) = row.get(col_idx) {
                            if !matches!(val, DataType::Null) {
                                match &max_value {
                                    None => max_value = Some(val.clone()),
                                    Some(current_max) => {
                                        if val > current_max {
                                            max_value = Some(val.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    max_value.unwrap_or(DataType::Null)
                } else {
                    return Err(OxidbError::Execution("MAX requires a column".to_string()));
                }
            }
        };
        result.push(value);
    }

    Ok(result)
}

fn compute_aggregates_with_group(
    rows: &[Tuple],
    aggregates: &[AggregateSpec],
    group_by_indices: &[usize],
) -> Result<Vec<Tuple>, OxidbError> {
    // Group rows by the group_by columns
    let mut groups: HashMap<Vec<DataType>, Vec<&Tuple>> = HashMap::new();

    for row in rows {
        let mut key = Vec::with_capacity(group_by_indices.len());
        for &idx in group_by_indices {
            let value = row.get(idx).cloned().ok_or_else(|| {
                OxidbError::Execution(format!(
                    "GROUP BY column index {idx} out of bounds for row of length {}",
                    row.len()
                ))
            })?;
            key.push(value);
        }
        groups.entry(key).or_default().push(row);
    }

    // Compute aggregates for each group
    let mut results = Vec::new();
    for (group_key, group_rows) in groups {
        let mut result_row = group_key;

        // Use iterator to avoid unnecessary cloning when possible
        let group_rows_owned: Vec<Tuple> = group_rows.into_iter().cloned().collect();
        let agg_values = compute_aggregates_no_group(&group_rows_owned, aggregates)?;

        result_row.extend(agg_values);
        results.push(result_row);
    }

    Ok(results)
}
