//! Hash join (O(N + M)) for equi-joins with nested-loop fallback for non-equi/theta joins.

use super::ast::{BinOp, EvalRow, JoinKind, ScalarExpr};
use super::engine::TableData;
use super::eval::{eval_expr, eval_predicate, resolve_column_index, ColInfo, EvalCtx};
use crate::core::common::types::Decimal;
use crate::core::common::OxidbError;
use crate::core::types::{DataType, JsonValue};
use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum CanonicalJoinKey<'a> {
    Int(i128),
    Dec(i128, u8),
    Float(u64),
    Str(Cow<'a, str>),
    Bool(bool),
    Bytes(Cow<'a, [u8]>),
    Date(i32),
    Time(i64),
    Ts(i64),
    TsTz(i64),
    Interval(i32, i32, i64),
    Uuid([u8; 16]),
    Json(JsonKey<'a>),
}

// A computed JSON key owns its evaluated value without a subtree clone.
// Box just the root in that uncommon case to keep scalar key slots compact.
#[derive(Debug, Clone)]
pub(super) enum JsonKey<'a> {
    Borrowed(&'a JsonValue),
    Owned(Box<JsonValue>),
}

impl JsonKey<'_> {
    fn value(&self) -> &JsonValue {
        match self {
            Self::Borrowed(value) => value,
            Self::Owned(value) => value,
        }
    }
}

impl PartialEq for JsonKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.value() == other.value()
    }
}

impl Eq for JsonKey<'_> {}

impl Hash for JsonKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.value().hash(state);
    }
}

fn canonicalize_decimal(d: Decimal) -> CanonicalJoinKey<'static> {
    let mut coeff = d.coefficient();
    let mut scale = d.scale();
    while scale > 0 && coeff != 0 && coeff % 10 == 0 {
        coeff /= 10;
        scale -= 1;
    }
    if scale == 0 || coeff == 0 {
        CanonicalJoinKey::Int(coeff)
    } else {
        CanonicalJoinKey::Dec(coeff, scale)
    }
}

fn canonicalize_scalar(val: &DataType) -> Option<CanonicalJoinKey<'static>> {
    match val {
        DataType::Null => None,
        DataType::Integer(i) => Some(CanonicalJoinKey::Int(i128::from(*i))),
        DataType::Decimal(d) => Some(canonicalize_decimal(*d)),
        DataType::Float(f) => {
            if f.0.is_nan() {
                return None;
            }
            let normalized = if f.0 == 0.0 { 0.0 } else { f.0 };
            if normalized.fract() == 0.0
                && normalized >= (i128::MIN as f64)
                && normalized < (i128::MAX as f64)
            {
                let i = normalized as i128;
                if (i as f64) == normalized {
                    return Some(CanonicalJoinKey::Int(i));
                }
            }
            Some(CanonicalJoinKey::Float(normalized.to_bits()))
        }
        DataType::Boolean(b) => Some(CanonicalJoinKey::Bool(*b)),
        DataType::Date(d) => Some(CanonicalJoinKey::Date(d.days_since_epoch())),
        DataType::Time(t) => Some(CanonicalJoinKey::Time(t.micros_since_midnight())),
        DataType::Timestamp(ts) => Some(CanonicalJoinKey::Ts(ts.micros_since_epoch())),
        DataType::TimestampTz(ts) => Some(CanonicalJoinKey::TsTz(ts.utc_micros())),
        DataType::Interval(iv) => Some(CanonicalJoinKey::Interval(iv.months, iv.days, iv.micros)),
        DataType::Uuid(u) => Some(CanonicalJoinKey::Uuid(*u)),
        _ => None,
    }
}

// Direct column keys borrow their row payloads. Computed keys already
// own their payload, so move it into the same structural key representation.
pub(super) fn canonicalize_value(val: &DataType) -> Option<CanonicalJoinKey<'_>> {
    match val {
        DataType::String(value) => Some(CanonicalJoinKey::Str(Cow::Borrowed(value))),
        DataType::RawBytes(value) => Some(CanonicalJoinKey::Bytes(Cow::Borrowed(value))),
        DataType::JsonBlob(value) => Some(CanonicalJoinKey::Json(JsonKey::Borrowed(value))),
        other => canonicalize_scalar(other),
    }
}

fn canonicalize_owned(val: DataType) -> Option<CanonicalJoinKey<'static>> {
    match val {
        DataType::String(value) => Some(CanonicalJoinKey::Str(Cow::Owned(value))),
        DataType::RawBytes(value) => Some(CanonicalJoinKey::Bytes(Cow::Owned(value))),
        DataType::JsonBlob(value) => Some(CanonicalJoinKey::Json(JsonKey::Owned(Box::new(value)))),
        other => canonicalize_scalar(&other),
    }
}

fn side_of_expr(
    expr: &ScalarExpr,
    left_layout: &[ColInfo],
    right_layout: &[ColInfo],
) -> Option<(bool, bool)> {
    match expr {
        ScalarExpr::Column { table, name } => {
            let in_left = resolve_column_index(left_layout, table.as_deref(), name).is_ok();
            let in_right = resolve_column_index(right_layout, table.as_deref(), name).is_ok();
            if in_left == in_right {
                None
            } else {
                Some((in_left, in_right))
            }
        }
        ScalarExpr::Null
        | ScalarExpr::Bool(_)
        | ScalarExpr::Int(_)
        | ScalarExpr::Float(_)
        | ScalarExpr::Decimal(_)
        | ScalarExpr::Str(_)
        | ScalarExpr::Param(_) => Some((false, false)),
        ScalarExpr::Unary { expr, .. } | ScalarExpr::Cast { expr, .. } => {
            side_of_expr(expr, left_layout, right_layout)
        }
        ScalarExpr::Binary { left, right, .. } => {
            let (ll, lr) = side_of_expr(left, left_layout, right_layout)?;
            let (rl, rr) = side_of_expr(right, left_layout, right_layout)?;
            Some((ll || rl, lr || rr))
        }
        _ => None,
    }
}

fn extract_equi_pairs<'a>(
    on: &'a ScalarExpr,
    left_layout: &[ColInfo],
    right_layout: &[ColInfo],
    out: &mut Vec<(&'a ScalarExpr, &'a ScalarExpr)>,
) {
    match on {
        ScalarExpr::Binary { op: BinOp::And, left, right } => {
            extract_equi_pairs(left, left_layout, right_layout, out);
            extract_equi_pairs(right, left_layout, right_layout, out);
        }
        ScalarExpr::Binary { op: BinOp::Eq, left, right } => {
            let Some((ll, lr)) = side_of_expr(left, left_layout, right_layout) else {
                return;
            };
            let Some((rl, rr)) = side_of_expr(right, left_layout, right_layout) else {
                return;
            };
            if ll && !lr && !rl && rr {
                out.push((left, right));
            } else if !ll && lr && rl && !rr {
                out.push((right, left));
            }
        }
        _ => {}
    }
}

fn eval_key_tuple<'a>(
    exprs: &[&ScalarExpr],
    layout: &[ColInfo],
    row: &'a [DataType],
    params: &[DataType],
) -> Result<Option<Vec<CanonicalJoinKey<'a>>>, OxidbError> {
    let ctx = EvalCtx::new(layout, row, params);
    let mut keys = Vec::with_capacity(exprs.len());
    for expr in exprs {
        let key = if let ScalarExpr::Column { table, name } = expr {
            let idx = resolve_column_index(layout, table.as_deref(), name)?;
            row.get(idx).and_then(canonicalize_value)
        } else {
            let mut cursor = 0;
            canonicalize_owned(eval_expr(expr, &ctx, &mut cursor)?)
        };
        let Some(ck) = key else {
            return Ok(None);
        };
        keys.push(ck);
    }
    Ok(Some(keys))
}

pub(super) fn execute_join(
    kind: JoinKind,
    left: TableData,
    right: TableData,
    on: Option<&ScalarExpr>,
    params: &[DataType],
) -> Result<TableData, OxidbError> {
    if kind != JoinKind::Cross {
        if let Some(cond) = on {
            let mut pairs = Vec::new();
            extract_equi_pairs(cond, &left.layout, &right.layout, &mut pairs);
            if !pairs.is_empty() {
                return execute_hash_join(kind, left, right, cond, &pairs, params);
            }
        }
    }
    execute_nested_loop_join(kind, left, right, on, params)
}

fn execute_hash_join(
    kind: JoinKind,
    left: TableData,
    right: TableData,
    cond: &ScalarExpr,
    pairs: &[(&ScalarExpr, &ScalarExpr)],
    params: &[DataType],
) -> Result<TableData, OxidbError> {
    let left_exprs: Vec<&ScalarExpr> = pairs.iter().map(|(l, _)| *l).collect();
    let right_exprs: Vec<&ScalarExpr> = pairs.iter().map(|(_, r)| *r).collect();

    let mut table: HashMap<Vec<CanonicalJoinKey<'_>>, Vec<usize>> =
        HashMap::with_capacity(right.rows.len());
    for (ri, rrow) in right.rows.iter().enumerate() {
        if let Some(key) = eval_key_tuple(&right_exprs, &right.layout, rrow.cells(), params)? {
            table.entry(key).or_default().push(ri);
        }
    }

    let mut layout = left.layout.clone();
    layout.extend(right.layout.clone());
    let left_len = left.layout.len();
    let right_len = right.layout.len();
    let mut rows = Vec::new();
    let mut right_matched = vec![false; right.rows.len()];

    for lrow in &left.rows {
        let mut l_matched = false;
        if let Some(lkey) = eval_key_tuple(&left_exprs, &left.layout, lrow.cells(), params)? {
            if let Some(matches) = table.get(&lkey) {
                for &ri in matches {
                    let rrow = &right.rows[ri];
                    let mut combined = Vec::with_capacity(left_len + right_len);
                    combined.extend_from_slice(lrow.cells());
                    combined.extend_from_slice(rrow.cells());
                    let ctx = EvalCtx::new(&layout, &combined, params);
                    if eval_predicate(cond, &ctx)? {
                        l_matched = true;
                        right_matched[ri] = true;
                        rows.push(EvalRow::new(combined));
                    }
                }
            }
        }
        if !l_matched && matches!(kind, JoinKind::Left | JoinKind::Full) {
            let mut combined = Vec::with_capacity(left_len + right_len);
            combined.extend_from_slice(lrow.cells());
            combined.resize(left_len + right_len, DataType::Null);
            rows.push(EvalRow::new(combined));
        }
    }
    if matches!(kind, JoinKind::Right | JoinKind::Full) {
        for (ri, rrow) in right.rows.iter().enumerate() {
            if !right_matched[ri] {
                let mut combined = vec![DataType::Null; left_len];
                combined.extend_from_slice(rrow.cells());
                rows.push(EvalRow::new(combined));
            }
        }
    }
    Ok(TableData { layout, rows })
}

fn execute_nested_loop_join(
    kind: JoinKind,
    left: TableData,
    right: TableData,
    on: Option<&ScalarExpr>,
    params: &[DataType],
) -> Result<TableData, OxidbError> {
    let mut layout = left.layout.clone();
    layout.extend(right.layout.clone());
    let left_len = left.layout.len();
    let right_len = right.layout.len();
    let mut rows = Vec::new();
    let mut right_matched = vec![false; right.rows.len()];

    for lrow in &left.rows {
        let mut l_matched = false;
        for (ri, rrow) in right.rows.iter().enumerate() {
            let mut combined = Vec::with_capacity(left_len + right_len);
            combined.extend_from_slice(lrow.cells());
            combined.extend_from_slice(rrow.cells());
            let matches = match (kind, on) {
                (JoinKind::Cross, _) => true,
                (_, Some(cond)) => {
                    let ctx = EvalCtx::new(&layout, &combined, params);
                    eval_predicate(cond, &ctx)?
                }
                (_, None) => true,
            };
            if matches {
                l_matched = true;
                right_matched[ri] = true;
                rows.push(EvalRow::new(combined));
            }
        }
        if !l_matched && matches!(kind, JoinKind::Left | JoinKind::Full) {
            let mut combined = Vec::with_capacity(left_len + right_len);
            combined.extend_from_slice(lrow.cells());
            combined.resize(left_len + right_len, DataType::Null);
            rows.push(EvalRow::new(combined));
        }
    }
    if matches!(kind, JoinKind::Right | JoinKind::Full) {
        for (ri, rrow) in right.rows.iter().enumerate() {
            if !right_matched[ri] {
                let mut combined = vec![DataType::Null; left_len];
                combined.extend_from_slice(rrow.cells());
                rows.push(EvalRow::new(combined));
            }
        }
    }
    Ok(TableData { layout, rows })
}
