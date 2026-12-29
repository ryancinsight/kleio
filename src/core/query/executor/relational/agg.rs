//! Grouping and aggregate computation (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `DISTINCT`)
//! with exact `DECIMAL` accumulation and SQL NULL-equals-NULL grouping keys.

use super::ast::{AggKind, EvalRow, ScalarExpr};
use super::eval::{eval_expr, format_data_type_text, values_order, ColInfo, EvalCtx};
use crate::core::common::types::Decimal;
use crate::core::common::OxidbError;
use crate::core::types::{DataType, OrderedFloat};
use std::collections::{HashMap, HashSet};

/// One aggregate call extracted from an expression tree.
#[derive(Debug, Clone)]
pub(super) struct AggCall {
    pub(super) kind: AggKind,
    pub(super) distinct: bool,
    pub(super) arg: Option<ScalarExpr>,
    pub(super) delim: Option<ScalarExpr>,
    pub(super) filter: Option<ScalarExpr>,
}

/// Collect aggregate calls in pre-order traversal matching `eval_expr`'s cursor order.
pub(super) fn collect_agg_calls(expr: &ScalarExpr, out: &mut Vec<AggCall>) {
    match expr {
        ScalarExpr::Aggregate { kind, distinct, arg, delim, filter } => {
            out.push(AggCall {
                kind: *kind,
                distinct: *distinct,
                arg: arg.as_deref().cloned(),
                delim: delim.as_deref().cloned(),
                filter: filter.as_deref().cloned(),
            });
        }
        ScalarExpr::Unary { expr, .. }
        | ScalarExpr::IsNull { expr, .. }
        | ScalarExpr::IsBool { expr, .. }
        | ScalarExpr::Cast { expr, .. } => collect_agg_calls(expr, out),
        ScalarExpr::Binary { left, right, .. }
        | ScalarExpr::IsDistinctFrom { left, right, .. }
        | ScalarExpr::NullIf(left, right) => {
            collect_agg_calls(left, out);
            collect_agg_calls(right, out);
        }
        ScalarExpr::Between { expr, low, high, .. } => {
            collect_agg_calls(expr, out);
            collect_agg_calls(low, out);
            collect_agg_calls(high, out);
        }
        ScalarExpr::InList { expr, list, .. } => {
            collect_agg_calls(expr, out);
            for item in list {
                collect_agg_calls(item, out);
            }
        }
        ScalarExpr::Like { expr, pattern, .. } => {
            collect_agg_calls(expr, out);
            collect_agg_calls(pattern, out);
        }
        ScalarExpr::Case { operand, when_then, else_expr } => {
            if let Some(op) = operand {
                collect_agg_calls(op, out);
            }
            for (w, t) in when_then {
                collect_agg_calls(w, out);
                collect_agg_calls(t, out);
            }
            if let Some(e) = else_expr {
                collect_agg_calls(e, out);
            }
        }
        ScalarExpr::Coalesce(args)
        | ScalarExpr::Routine { args, .. }
        | ScalarExpr::Func { args, .. } => {
            for arg in args {
                collect_agg_calls(arg, out);
            }
        }
        ScalarExpr::Null
        | ScalarExpr::Bool(_)
        | ScalarExpr::Int(_)
        | ScalarExpr::Float(_)
        | ScalarExpr::Decimal(_)
        | ScalarExpr::Str(_)
        | ScalarExpr::Param(_)
        | ScalarExpr::Column { .. }
        | ScalarExpr::Window { .. }
        | ScalarExpr::Exists { .. }
        | ScalarExpr::InSubquery { .. }
        | ScalarExpr::ScalarSubquery(_) => {}
    }
}

pub(super) fn expr_has_agg(expr: &ScalarExpr) -> bool {
    let mut found = Vec::new();
    collect_agg_calls(expr, &mut found);
    !found.is_empty()
}

/// Group rows using `group_by` expressions, preserving first-seen group order.
/// Empty input with empty `group_by` produces one empty group (SQL scalar aggregate rule).
pub(super) fn partition_groups(
    rows: &[EvalRow],
    group_by: &[ScalarExpr],
    layout: &[ColInfo],
    params: &[DataType],
) -> Result<Vec<(EvalRow, Vec<usize>)>, OxidbError> {
    if group_by.is_empty() {
        let rep = rows
            .first()
            .cloned()
            .unwrap_or_else(|| EvalRow::new(vec![DataType::Null; layout.len()]));
        let indices: Vec<usize> = (0..rows.len()).collect();
        return Ok(vec![(rep, indices)]);
    }
    // Borrow ordinary single-column group keys. Avoid allocating a key
    // vector for every input row (including every duplicate).
    if let [ScalarExpr::Column { table, name }] = group_by {
        let slot = super::eval::resolve_column_index(layout, table.as_deref(), name)?;
        let mut by_value = HashMap::new();
        let mut groups: Vec<(EvalRow, Vec<usize>)> = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let gid = by_value.entry(&row.cells()[slot]).or_insert_with(|| {
                groups.push((row.clone(), Vec::new()));
                groups.len() - 1
            });
            groups[*gid].1.push(i);
        }
        return Ok(groups);
    }
    let mut map: HashMap<EvalRow, usize> = HashMap::new();
    let mut groups: Vec<(EvalRow, Vec<usize>)> = Vec::new();
    for (row_idx, row) in rows.iter().enumerate() {
        let ctx = EvalCtx::new(layout, row.cells(), params);
        let mut key_cells = Vec::with_capacity(group_by.len());
        for gexpr in group_by {
            let mut cursor = 0;
            key_cells.push(eval_expr(gexpr, &ctx, &mut cursor)?);
        }
        let key = EvalRow::new(key_cells);
        if let Some(&gid) = map.get(&key) {
            groups[gid].1.push(row_idx);
        } else {
            let gid = groups.len();
            map.insert(key, gid);
            groups.push((row.clone(), vec![row_idx]));
        }
    }
    Ok(groups)
}

/// Evaluate all `calls` over a subset of rows given by `indices`.
pub(super) fn eval_group_aggs(
    rows: &[EvalRow],
    indices: &[usize],
    calls: &[AggCall],
    layout: &[ColInfo],
    params: &[DataType],
) -> Result<Vec<DataType>, OxidbError> {
    let mut results = Vec::with_capacity(calls.len());
    for call in calls {
        results.push(eval_single_agg(rows, &[indices], call, layout, params)?);
    }
    Ok(results)
}

enum SumAcc {
    Empty,
    Int(i128),
    Float(f64),
    Dec(Decimal),
}

pub(super) fn finish_integer(kind: AggKind, sum: i128, count: i64) -> Result<DataType, OxidbError> {
    if kind == AggKind::Count {
        return Ok(DataType::Integer(count));
    }
    if count == 0 {
        return Ok(DataType::Null);
    }
    if kind == AggKind::Avg {
        return Ok(DataType::Float(OrderedFloat(sum as f64 / count as f64)));
    }
    i64::try_from(sum)
        .map(DataType::Integer)
        .or_else(|_| Decimal::from_coefficient(sum, 0).map(DataType::Decimal))
        .map_err(|e| OxidbError::Execution(e.to_string()))
}

pub(super) fn eval_single_agg(
    rows: &[EvalRow],
    runs: &[&[usize]],
    call: &AggCall,
    layout: &[ColInfo],
    params: &[DataType],
) -> Result<DataType, OxidbError> {
    let passes_filter = |idx: usize| -> Result<bool, OxidbError> {
        let Some(cond) = &call.filter else {
            return Ok(true);
        };
        let ctx = EvalCtx::new(layout, rows[idx].cells(), params);
        super::eval::eval_predicate(cond, &ctx)
    };
    if call.kind == AggKind::Count && call.arg.is_none() {
        if call.filter.is_none() {
            return Ok(DataType::Integer(runs.iter().map(|r| r.len() as i64).sum()));
        }
        let mut cnt = 0i64;
        for &idx in runs.iter().copied().flatten() {
            if passes_filter(idx)? {
                cnt += 1;
            }
        }
        return Ok(DataType::Integer(cnt));
    }
    let Some(arg_expr) = call.arg.as_ref() else {
        return Err(OxidbError::SqlParsing("Aggregate requires an argument".into()));
    };
    let mut seen: HashSet<DataType> = HashSet::new();
    let mut count = 0i64;
    let mut sum = SumAcc::Empty;
    let mut extreme: Option<DataType> = None;
    let mut array = Vec::new();
    let mut joined: Vec<String> = Vec::new();
    let mut delim_str = None;

    for &idx in runs.iter().copied().flatten() {
        if !passes_filter(idx)? {
            continue;
        }
        let ctx = EvalCtx::new(layout, rows[idx].cells(), params);
        let mut cursor = 0;
        let val = eval_expr(arg_expr, &ctx, &mut cursor)?;
        if call.kind != AggKind::ArrayAgg && matches!(val, DataType::Null) {
            continue;
        }
        if call.distinct && !seen.insert(val.clone()) {
            continue;
        }
        count += 1;
        match call.kind {
            AggKind::Count => {}
            AggKind::ArrayAgg => array.push(match val {
                DataType::Integer(v) => v.into(),
                DataType::Boolean(v) => v.into(),
                DataType::String(v) => v.into(),
                DataType::Float(v) if v.0.is_finite() => v.0.into(),
                DataType::JsonBlob(v) => v.0,
                DataType::Null => serde_json::Value::Null,
                _ => serde_json::Value::String(format_data_type_text(&val)),
            }),
            AggKind::StringAgg => {
                if let Some(d_expr) = &call.delim {
                    let mut dc = 0;
                    let dv = eval_expr(d_expr, &ctx, &mut dc)?;
                    if !matches!(dv, DataType::Null) {
                        delim_str = Some(format_data_type_text(&dv));
                    }
                }
                joined.push(format_data_type_text(&val));
            }
            AggKind::Sum | AggKind::Avg => {
                sum = match (sum, val) {
                    (SumAcc::Empty, DataType::Integer(i)) => SumAcc::Int(i128::from(i)),
                    (SumAcc::Empty, DataType::Float(f)) => SumAcc::Float(f.0),
                    (SumAcc::Empty, DataType::Decimal(d)) => SumAcc::Dec(d),
                    (SumAcc::Int(a), DataType::Integer(b)) => SumAcc::Int(
                        a.checked_add(i128::from(b))
                            .ok_or_else(|| OxidbError::Execution("SUM overflow".into()))?,
                    ),
                    (SumAcc::Int(a), DataType::Float(b)) => SumAcc::Float(a as f64 + b.0),
                    (SumAcc::Float(a), DataType::Integer(b)) => SumAcc::Float(a + b as f64),
                    (SumAcc::Float(a), DataType::Float(b)) => SumAcc::Float(a + b.0),
                    (SumAcc::Dec(a), DataType::Decimal(b)) => {
                        SumAcc::Dec(a.checked_add(b).map_err(|e| {
                            OxidbError::Execution(format!("SUM decimal error: {e}"))
                        })?)
                    }
                    (SumAcc::Dec(a), DataType::Integer(b)) => {
                        let bd = Decimal::from_coefficient(i128::from(b), 0)
                            .map_err(|e| OxidbError::Execution(e.to_string()))?;
                        SumAcc::Dec(a.checked_add(bd).map_err(|e| {
                            OxidbError::Execution(format!("SUM decimal error: {e}"))
                        })?)
                    }
                    (SumAcc::Int(a), DataType::Decimal(b)) => {
                        let ad = Decimal::from_coefficient(a, 0)
                            .map_err(|e| OxidbError::Execution(e.to_string()))?;
                        SumAcc::Dec(ad.checked_add(b).map_err(|e| {
                            OxidbError::Execution(format!("SUM decimal error: {e}"))
                        })?)
                    }
                    _ => {
                        return Err(OxidbError::Type("SUM/AVG require numeric values".into()));
                    }
                };
            }
            AggKind::Min | AggKind::Max => {
                extreme = match extreme {
                    None => Some(val),
                    Some(cur) => {
                        let ord = values_order(&val, &cur, "MIN/MAX")?;
                        let take_new =
                            if call.kind == AggKind::Min { ord.is_lt() } else { ord.is_gt() };
                        Some(if take_new { val } else { cur })
                    }
                };
            }
        }
    }

    match call.kind {
        AggKind::ArrayAgg if array.is_empty() => Ok(DataType::Null),
        AggKind::ArrayAgg => {
            Ok(DataType::JsonBlob(crate::core::types::JsonValue(serde_json::Value::Array(array))))
        }
        AggKind::Count => Ok(DataType::Integer(count)),
        AggKind::Sum => match sum {
            SumAcc::Empty => Ok(DataType::Null),
            SumAcc::Int(v) => finish_integer(call.kind, v, count),
            SumAcc::Float(f) => Ok(DataType::Float(OrderedFloat(f))),
            SumAcc::Dec(d) => Ok(DataType::Decimal(d)),
        },
        AggKind::Avg => match sum {
            SumAcc::Empty => Ok(DataType::Null),
            SumAcc::Int(v) => finish_integer(call.kind, v, count),
            SumAcc::Float(f) => Ok(DataType::Float(OrderedFloat(f / count as f64))),
            SumAcc::Dec(d) => {
                let denom = Decimal::from_coefficient(i128::from(count), 0)
                    .map_err(|e| OxidbError::Execution(e.to_string()))?;
                let target_scale = d.scale().max(6);
                d.checked_div_scaled(denom, target_scale)
                    .map(DataType::Decimal)
                    .map_err(|e| OxidbError::Execution(format!("AVG decimal error: {e}")))
            }
        },
        AggKind::Min | AggKind::Max => Ok(extreme.unwrap_or(DataType::Null)),
        AggKind::StringAgg => {
            if joined.is_empty() {
                Ok(DataType::Null)
            } else {
                Ok(DataType::String(joined.join(delim_str.as_deref().unwrap_or(","))))
            }
        }
    }
}
