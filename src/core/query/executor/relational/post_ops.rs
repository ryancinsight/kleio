//! Post-projection relational operations: set ops, ORDER BY, OFFSET, and LIMIT.

use super::ast::{EvalRow, NullsOrder, OrderItem, ScalarExpr, SetOpKind};
use super::engine::TableData;
use super::eval::{eval_expr, values_order, EvalCtx};
use crate::core::common::OxidbError;
use crate::core::types::DataType;
use std::collections::{HashMap, HashSet};

pub(super) fn apply_set_op(
    kind: SetOpKind,
    lhs: TableData,
    rhs: TableData,
) -> Result<TableData, OxidbError> {
    if lhs.layout.len() != rhs.layout.len() {
        return Err(OxidbError::SqlParsing(format!(
            "Set operation column count mismatch: {} vs {}",
            lhs.layout.len(),
            rhs.layout.len()
        )));
    }
    let rows = match kind {
        SetOpKind::UnionAll => {
            let mut v = lhs.rows;
            v.extend(rhs.rows);
            v
        }
        SetOpKind::Union => {
            let mut seen = HashSet::new();
            lhs.rows.into_iter().chain(rhs.rows).filter(|r| seen.insert(r.clone())).collect()
        }
        SetOpKind::Intersect => {
            let rset: HashSet<_> = rhs.rows.into_iter().collect();
            let mut seen = HashSet::new();
            lhs.rows.into_iter().filter(|r| rset.contains(r) && seen.insert(r.clone())).collect()
        }
        SetOpKind::IntersectAll => {
            let mut counts: HashMap<EvalRow, usize> = HashMap::new();
            for r in rhs.rows {
                *counts.entry(r).or_insert(0) += 1;
            }
            lhs.rows
                .into_iter()
                .filter(|r| {
                    if let Some(c) = counts.get_mut(r) {
                        if *c > 0 {
                            *c -= 1;
                            return true;
                        }
                    }
                    false
                })
                .collect()
        }
        SetOpKind::Except => {
            let rset: HashSet<_> = rhs.rows.into_iter().collect();
            let mut seen = HashSet::new();
            lhs.rows.into_iter().filter(|r| !rset.contains(r) && seen.insert(r.clone())).collect()
        }
        SetOpKind::ExceptAll => {
            let mut counts: HashMap<EvalRow, usize> = HashMap::new();
            for r in rhs.rows {
                *counts.entry(r).or_insert(0) += 1;
            }
            lhs.rows
                .into_iter()
                .filter(|r| {
                    if let Some(c) = counts.get_mut(r) {
                        if *c > 0 {
                            *c -= 1;
                            return false;
                        }
                    }
                    true
                })
                .collect()
        }
    };
    Ok(TableData { layout: lhs.layout, rows })
}

pub(super) fn sort_rows(
    data: &mut TableData,
    order_by: &[OrderItem],
    params: &[DataType],
) -> Result<(), OxidbError> {
    let mut keys: Vec<EvalRow> = Vec::with_capacity(data.rows.len());
    for row in &data.rows {
        let ctx = EvalCtx { layout: &data.layout, row: row.cells(), params, agg_values: None };
        let mut row_keys = Vec::with_capacity(order_by.len());
        for item in order_by {
            let val = match item.expr {
                ScalarExpr::Int(pos) if pos >= 1 && (pos as usize) <= data.layout.len() => {
                    row.cells()[pos as usize - 1].clone()
                }
                ref expr => {
                    let mut cursor = 0;
                    eval_expr(expr, &ctx, &mut cursor)?
                }
            };
            row_keys.push(val);
        }
        keys.push(EvalRow::new(row_keys));
    }
    sort_rows_with_keys(&mut data.rows, keys, order_by)
}

pub(super) fn sort_rows_with_keys(
    rows: &mut Vec<EvalRow>,
    keys: Vec<EvalRow>,
    order_by: &[OrderItem],
) -> Result<(), OxidbError> {
    let mut order_idx: Vec<usize> = (0..rows.len()).collect();
    let mut sort_err: Option<OxidbError> = None;
    order_idx.sort_by(|&ai, &bi| {
        if sort_err.is_some() {
            return std::cmp::Ordering::Equal;
        }
        for (ki, item) in order_by.iter().enumerate() {
            let a = &keys[ai].cells()[ki];
            let b = &keys[bi].cells()[ki];
            let nulls_last = match item.nulls {
                Some(NullsOrder::First) => false,
                Some(NullsOrder::Last) => true,
                None => !item.descending,
            };
            let cmp = match (a, b) {
                (DataType::Null, DataType::Null) => std::cmp::Ordering::Equal,
                (DataType::Null, _) => {
                    if nulls_last {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Less
                    }
                }
                (_, DataType::Null) => {
                    if nulls_last {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    }
                }
                (x, y) => match values_order(x, y, "ORDER BY") {
                    Ok(o) => {
                        if item.descending {
                            o.reverse()
                        } else {
                            o
                        }
                    }
                    Err(e) => {
                        sort_err = Some(e);
                        return std::cmp::Ordering::Equal;
                    }
                },
            };
            if !cmp.is_eq() {
                return cmp;
            }
        }
        std::cmp::Ordering::Equal
    });
    if let Some(err) = sort_err {
        return Err(err);
    }
    let orig = std::mem::take(rows);
    let mut slots: Vec<Option<EvalRow>> = orig.into_iter().map(Some).collect();
    *rows = order_idx.into_iter().filter_map(|i| slots[i].take()).collect();
    Ok(())
}

pub(super) fn apply_offset_limit(
    rows: &mut Vec<EvalRow>,
    offset_expr: Option<&ScalarExpr>,
    limit_expr: Option<&ScalarExpr>,
    params: &[DataType],
) -> Result<(), OxidbError> {
    let empty_ctx = EvalCtx { layout: &[], row: &[], params, agg_values: None };
    if let Some(expr) = offset_expr {
        let mut cursor = 0;
        let val = eval_expr(expr, &empty_ctx, &mut cursor)?;
        let n = match val {
            DataType::Integer(i) if i >= 0 => i as usize,
            _ => {
                return Err(OxidbError::InvalidInput {
                    message: "OFFSET must be a non-negative integer".into(),
                })
            }
        };
        if n >= rows.len() {
            rows.clear();
            return Ok(());
        }
        rows.drain(..n);
    }
    if let Some(expr) = limit_expr {
        let mut cursor = 0;
        let val = eval_expr(expr, &empty_ctx, &mut cursor)?;
        let n = match val {
            DataType::Integer(i) if i >= 0 => i as usize,
            _ => {
                return Err(OxidbError::InvalidInput {
                    message: "LIMIT must be a non-negative integer".into(),
                })
            }
        };
        rows.truncate(n);
    }
    Ok(())
}
