//! Hash join (O(N + M)) for equi-joins with nested-loop fallback for non-equi/theta joins.

use super::ast::{BinOp, EvalRow, JoinKind, ScalarExpr};
use super::engine::TableData;
use super::eval::{eval_expr, eval_predicate, resolve_column_index, ColInfo, EvalCtx};
use crate::core::common::types::Decimal;
use crate::core::common::OxidbError;
use crate::core::types::{DataType, HashableVectorData, JsonSafeMap, JsonValue};
use std::collections::hash_map::Entry;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum CanonicalJoinKey {
    Int(i128),
    Dec(i128, u8),
    Float(u64),
    Str(String),
    Bool(bool),
    Bytes(Vec<u8>),
    Date(i32),
    Time(i64),
    Ts(i64),
    TsTz(i64),
    Interval(i32, i32, i64),
    Uuid([u8; 16]),
    Json(Box<JsonValue>),
    Vector(Box<HashableVectorData>),
    Map(Box<JsonSafeMap>),
}

const _: () = assert!(std::mem::size_of::<CanonicalJoinKey>() <= 32);

enum RowMatches {
    One(usize),
    Many(Vec<usize>),
}

const _: () = assert!(std::mem::size_of::<RowMatches>() <= 24);

impl RowMatches {
    #[inline]
    fn push(&mut self, idx: usize) {
        match self {
            Self::One(first) => {
                let prev = *first;
                *self = Self::Many(vec![prev, idx]);
            }
            Self::Many(list) => list.push(idx),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[usize] {
        match self {
            Self::One(idx) => std::slice::from_ref(idx),
            Self::Many(list) => list.as_slice(),
        }
    }
}

#[derive(Clone, Copy)]
enum KeySource<'a> {
    Column(usize),
    Expr(&'a ScalarExpr),
}

impl<'a> KeySource<'a> {
    fn resolve(expr: &'a ScalarExpr, layout: &[ColInfo]) -> Self {
        if let ScalarExpr::Column { table, name } = expr {
            if let Ok(idx) = resolve_column_index(layout, table.as_deref(), name) {
                return Self::Column(idx);
            }
        }
        Self::Expr(expr)
    }

    #[inline]
    fn eval(
        self,
        layout: &[ColInfo],
        row: &[DataType],
        params: &[DataType],
    ) -> Result<Option<CanonicalJoinKey>, OxidbError> {
        match self {
            Self::Column(idx) => Ok(canonicalize_value(row.get(idx).unwrap_or(&DataType::Null))),
            Self::Expr(expr) => {
                let ctx = EvalCtx::new(layout, row, params);
                let mut cursor = 0;
                let val = eval_expr(expr, &ctx, &mut cursor)?;
                Ok(canonicalize_value(&val))
            }
        }
    }
}

fn canonicalize_decimal(d: Decimal) -> CanonicalJoinKey {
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

pub(super) fn canonicalize_value(val: &DataType) -> Option<CanonicalJoinKey> {
    match val {
        DataType::Null => None,
        DataType::Integer(i) => Some(CanonicalJoinKey::Int(i128::from(*i))),
        DataType::Decimal(d) => Some(canonicalize_decimal(*d)),
        DataType::Float(f) => {
            if f.0.is_nan() {
                return Some(CanonicalJoinKey::Float(f64::NAN.to_bits()));
            }
            let normalized = if f.0 == 0.0 { 0.0 } else { f.0 };
            if !normalized.is_finite() {
                return Some(CanonicalJoinKey::Float(normalized.to_bits()));
            }
            if normalized == 0.0 {
                return Some(CanonicalJoinKey::Int(0));
            }
            // Decompose finite non-zero f64 as `sign * m * 2^e` with odd `m`.
            // Exact integers canonicalize to `Int(i128)` and exact dyadic fractions
            // representable within Decimal precision/scale (<= 38) canonicalize to
            // `Dec(coeff, scale)` (already stripped of trailing zeros since `m` is odd),
            // matching `canonicalize_decimal` and `values_equal` across all numeric types.
            let neg = normalized.is_sign_negative();
            let bits = normalized.abs().to_bits();
            let exp_bits = ((bits >> 52) & 0x7ff) as i32;
            let frac = bits & ((1u64 << 52) - 1);
            let (mut m, mut e) = if exp_bits == 0 {
                (frac, -1074i32)
            } else {
                ((1u64 << 52) | frac, exp_bits - 1075)
            };
            let tz = m.trailing_zeros();
            m >>= tz;
            e += tz as i32;
            if e >= 0 {
                let e_u32 = e as u32;
                let m_bits = 64 - m.leading_zeros();
                // Any positive integer with `e + m_bits <= 127` satisfies
                // `m * 2^e <= 2^127 - 1 = i128::MAX`, covering all Decimal(38, 0)
                // integers (`|coeff| < 10^38 < 2^127`), including `[2^126, 2^127)`.
                if e_u32.checked_add(m_bits).is_some_and(|total_bits| total_bits <= 127) {
                    let abs = u128::from(m) << e_u32;
                    let signed = if neg { -(abs as i128) } else { abs as i128 };
                    return Some(CanonicalJoinKey::Int(signed));
                } else if neg && m == 1 && e == 127 {
                    return Some(CanonicalJoinKey::Int(i128::MIN));
                }
            } else {
                let s = (-e) as u32;
                if s <= u32::from(crate::core::common::types::MAX_DECIMAL_PRECISION) {
                    if let Some(abs) = u128::from(m).checked_mul(5u128.pow(s)) {
                        if abs
                            < 10u128
                                .pow(u32::from(crate::core::common::types::MAX_DECIMAL_PRECISION))
                        {
                            let signed = if neg { -(abs as i128) } else { abs as i128 };
                            return Some(CanonicalJoinKey::Dec(signed, s as u8));
                        }
                    }
                }
            }
            Some(CanonicalJoinKey::Float(normalized.to_bits()))
        }
        DataType::String(s) => Some(CanonicalJoinKey::Str(s.clone())),
        DataType::Boolean(b) => Some(CanonicalJoinKey::Bool(*b)),
        DataType::RawBytes(b) => Some(CanonicalJoinKey::Bytes(b.clone())),
        DataType::Date(d) => Some(CanonicalJoinKey::Date(d.days_since_epoch())),
        DataType::Time(t) => Some(CanonicalJoinKey::Time(t.micros_since_midnight())),
        DataType::Timestamp(ts) => Some(CanonicalJoinKey::Ts(ts.micros_since_epoch())),
        DataType::TimestampTz(ts) => Some(CanonicalJoinKey::TsTz(ts.utc_micros())),
        DataType::Interval(iv) => Some(CanonicalJoinKey::Interval(iv.months, iv.days, iv.micros)),
        DataType::Uuid(u) => Some(CanonicalJoinKey::Uuid(*u)),
        DataType::JsonBlob(j) => Some(CanonicalJoinKey::Json(Box::new(j.clone()))),
        DataType::Vector(v) => Some(CanonicalJoinKey::Vector(Box::new(v.clone()))),
        DataType::Map(m) => Some(CanonicalJoinKey::Map(Box::new(m.clone()))),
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

fn eval_key_tuple_into(
    sources: &[KeySource<'_>],
    layout: &[ColInfo],
    row: &[DataType],
    params: &[DataType],
    out: &mut Vec<CanonicalJoinKey>,
) -> Result<bool, OxidbError> {
    out.clear();
    for &src in sources {
        let Some(ck) = src.eval(layout, row, params)? else {
            return Ok(false);
        };
        out.push(ck);
    }
    Ok(true)
}

pub(super) fn execute_join(
    kind: JoinKind,
    left: TableData,
    right: TableData,
    on: Option<&ScalarExpr>,
    params: &[DataType],
) -> Result<TableData, OxidbError> {
    // When either input side is empty, no row pair exists to evaluate the join predicate:
    // delegate directly to nested-loop join so we avoid building a hash table and never
    // trigger spurious key-expression errors (e.g. division by zero on unmatched rows).
    if left.rows.is_empty() || right.rows.is_empty() {
        return execute_nested_loop_join(kind, left, right, on, params);
    }
    if kind != JoinKind::Cross {
        if let Some(cond) = on {
            let mut pairs = Vec::new();
            extract_equi_pairs(cond, &left.layout, &right.layout, &mut pairs);
            if let &[(left_expr, right_expr)] = pairs.as_slice() {
                return execute_hash_join_single(
                    kind, left, right, cond, left_expr, right_expr, params,
                );
            }
            if !pairs.is_empty() {
                return execute_hash_join_multi(kind, left, right, cond, &pairs, params);
            }
        }
    }
    execute_nested_loop_join(kind, left, right, on, params)
}

#[inline]
fn insert_match<K: Eq + std::hash::Hash>(
    table: &mut HashMap<K, RowMatches>,
    key: K,
    row_idx: usize,
) {
    match table.entry(key) {
        Entry::Vacant(v) => {
            v.insert(RowMatches::One(row_idx));
        }
        Entry::Occupied(mut o) => o.get_mut().push(row_idx),
    }
}

fn execute_hash_join_single(
    kind: JoinKind,
    left: TableData,
    right: TableData,
    cond: &ScalarExpr,
    left_expr: &ScalarExpr,
    right_expr: &ScalarExpr,
    params: &[DataType],
) -> Result<TableData, OxidbError> {
    let left_src = KeySource::resolve(left_expr, &left.layout);
    let right_src = KeySource::resolve(right_expr, &right.layout);

    let mut table: HashMap<CanonicalJoinKey, RowMatches> = HashMap::with_capacity(right.rows.len());
    for (ri, rrow) in right.rows.iter().enumerate() {
        if let Some(key) = right_src.eval(&right.layout, rrow.cells(), params)? {
            insert_match(&mut table, key, ri);
        }
    }

    let mut layout = left.layout.clone();
    layout.extend(right.layout.clone());
    let left_len = left.layout.len();
    let right_len = right.layout.len();
    let mut rows = Vec::new();
    let track_right = matches!(kind, JoinKind::Right | JoinKind::Full);
    let mut right_matched = if track_right { vec![false; right.rows.len()] } else { Vec::new() };

    for lrow in &left.rows {
        let mut l_matched = false;
        if let Some(lkey) = left_src.eval(&left.layout, lrow.cells(), params)? {
            if let Some(matches) = table.get(&lkey) {
                for &ri in matches.as_slice() {
                    let rrow = &right.rows[ri];
                    let mut combined = Vec::with_capacity(left_len + right_len);
                    combined.extend_from_slice(lrow.cells());
                    combined.extend_from_slice(rrow.cells());
                    let ctx = EvalCtx::new(&layout, &combined, params);
                    if eval_predicate(cond, &ctx)? {
                        l_matched = true;
                        if track_right {
                            right_matched[ri] = true;
                        }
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
    if track_right {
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

fn execute_hash_join_multi(
    kind: JoinKind,
    left: TableData,
    right: TableData,
    cond: &ScalarExpr,
    pairs: &[(&ScalarExpr, &ScalarExpr)],
    params: &[DataType],
) -> Result<TableData, OxidbError> {
    let left_sources: Vec<KeySource<'_>> =
        pairs.iter().map(|(l, _)| KeySource::resolve(l, &left.layout)).collect();
    let right_sources: Vec<KeySource<'_>> =
        pairs.iter().map(|(_, r)| KeySource::resolve(r, &right.layout)).collect();

    let mut table: HashMap<Box<[CanonicalJoinKey]>, RowMatches> =
        HashMap::with_capacity(right.rows.len());
    let mut key_buf = Vec::with_capacity(right_sources.len());
    for (ri, rrow) in right.rows.iter().enumerate() {
        if eval_key_tuple_into(&right_sources, &right.layout, rrow.cells(), params, &mut key_buf)? {
            if let Some(matches) = table.get_mut(key_buf.as_slice()) {
                matches.push(ri);
            } else {
                let key = key_buf.as_slice().to_vec().into_boxed_slice();
                table.insert(key, RowMatches::One(ri));
            }
        }
    }

    let mut layout = left.layout.clone();
    layout.extend(right.layout.clone());
    let left_len = left.layout.len();
    let right_len = right.layout.len();
    let mut rows = Vec::new();
    let track_right = matches!(kind, JoinKind::Right | JoinKind::Full);
    let mut right_matched = if track_right { vec![false; right.rows.len()] } else { Vec::new() };

    for lrow in &left.rows {
        let mut l_matched = false;
        if eval_key_tuple_into(&left_sources, &left.layout, lrow.cells(), params, &mut key_buf)? {
            if let Some(matches) = table.get(key_buf.as_slice()) {
                for &ri in matches.as_slice() {
                    let rrow = &right.rows[ri];
                    let mut combined = Vec::with_capacity(left_len + right_len);
                    combined.extend_from_slice(lrow.cells());
                    combined.extend_from_slice(rrow.cells());
                    let ctx = EvalCtx::new(&layout, &combined, params);
                    if eval_predicate(cond, &ctx)? {
                        l_matched = true;
                        if track_right {
                            right_matched[ri] = true;
                        }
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
    if track_right {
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
    let track_right = matches!(kind, JoinKind::Right | JoinKind::Full);
    let mut right_matched = if track_right { vec![false; right.rows.len()] } else { Vec::new() };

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
                if track_right {
                    right_matched[ri] = true;
                }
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
    if track_right {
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
