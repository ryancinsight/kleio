//! Window function evaluation (`OVER (PARTITION BY ... ORDER BY ...)`):
//! `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`,
//! and aggregate windows (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `STRING_AGG`).

mod frames;
mod moving;

use super::agg::AggCall;
use super::ast::{EvalRow, OrderItem, ScalarExpr, WindowFunc, WindowSpec};
use super::eval::{eval_expr, resolve_column_index, values_order, ColInfo, EvalCtx};
use super::frame::Frame;
use crate::core::common::OxidbError;
use crate::core::query::row_batch::RectangularRows;
use crate::core::types::DataType;
use std::borrow::Cow;
use std::collections::HashMap;

type OrderKey<'a> = (usize, Cow<'a, [DataType]>);

fn column_slot(expr: &ScalarExpr, layout: &[ColInfo]) -> Result<Option<usize>, OxidbError> {
    match expr {
        ScalarExpr::Column { table, name } => {
            Ok(Some(resolve_column_index(layout, table.as_deref(), name)?))
        }
        _ => Ok(None),
    }
}

#[derive(Debug, Clone)]
pub(super) struct WindowCall {
    pub(super) func: WindowFunc,
    pub(super) over: WindowSpec,
}

pub(super) fn collect_window_calls(expr: &ScalarExpr, out: &mut Vec<WindowCall>) {
    match expr {
        ScalarExpr::Window { func, over } => {
            out.push(WindowCall { func: (**func).clone(), over: over.clone() });
        }
        ScalarExpr::Unary { expr, .. }
        | ScalarExpr::IsNull { expr, .. }
        | ScalarExpr::IsBool { expr, .. }
        | ScalarExpr::Cast { expr, .. } => collect_window_calls(expr, out),
        ScalarExpr::Binary { left, right, .. }
        | ScalarExpr::IsDistinctFrom { left, right, .. }
        | ScalarExpr::NullIf(left, right) => {
            collect_window_calls(left, out);
            collect_window_calls(right, out);
        }
        ScalarExpr::Between { expr, low, high, .. } => {
            collect_window_calls(expr, out);
            collect_window_calls(low, out);
            collect_window_calls(high, out);
        }
        ScalarExpr::InList { expr, list, .. } => {
            collect_window_calls(expr, out);
            for item in list {
                collect_window_calls(item, out);
            }
        }
        ScalarExpr::Like { expr, pattern, .. } => {
            collect_window_calls(expr, out);
            collect_window_calls(pattern, out);
        }
        ScalarExpr::Case { operand, when_then, else_expr } => {
            if let Some(op) = operand {
                collect_window_calls(op, out);
            }
            for (w, t) in when_then {
                collect_window_calls(w, out);
                collect_window_calls(t, out);
            }
            if let Some(e) = else_expr {
                collect_window_calls(e, out);
            }
        }
        ScalarExpr::Coalesce(args)
        | ScalarExpr::Routine { args, .. }
        | ScalarExpr::Func { args, .. } => {
            for arg in args {
                collect_window_calls(arg, out);
            }
        }
        _ => {}
    }
}

/// Evaluate all `calls` across `rows`, returning `[row_idx][call_idx]`.
pub(super) fn eval_windows(
    rows: &[EvalRow],
    layout: &[ColInfo],
    params: &[DataType],
    calls: &[WindowCall],
) -> Result<RectangularRows<DataType>, OxidbError> {
    let mut matrix = RectangularRows::try_filled(rows.len(), calls.len(), DataType::Null)
        .map_err(|err| OxidbError::Execution(format!("window result allocation: {err:?}")))?;
    for (call_idx, call) in calls.iter().enumerate() {
        let frame = match &call.over.frame {
            Some(spec) => spec.resolve(params)?,
            None => Frame::default(),
        };
        if rows.is_empty() {
            continue;
        }
        let partitions = partition_indices(rows, layout, params, &call.over.partition_by)?;
        // Borrow the common single-column key from immutable input rows.
        let slot = match call.over.order_by.as_slice() {
            [item] => column_slot(&item.expr, layout)?,
            _ => None,
        };
        for mut part in partitions {
            let order_keys = if call.over.order_by.is_empty() {
                None
            } else {
                let mut keys: Vec<OrderKey<'_>> = Vec::with_capacity(part.len());
                for &ri in &part {
                    let row = rows[ri].cells();
                    if let Some(cell) = slot.and_then(|idx| row.get(idx)) {
                        keys.push((ri, Cow::Borrowed(std::slice::from_ref(cell))));
                        continue;
                    }
                    let ctx = EvalCtx::new(layout, row, params);
                    let mut kv = Vec::with_capacity(call.over.order_by.len());
                    for item in &call.over.order_by {
                        let mut c = 0;
                        kv.push(eval_expr(&item.expr, &ctx, &mut c)?);
                    }
                    keys.push((ri, Cow::Owned(kv)));
                }
                sort_partition(&mut keys, &call.over.order_by)?;
                for (index, (ri, _)) in part.iter_mut().zip(&keys) {
                    *index = *ri;
                }
                Some(keys)
            };
            let pctx = PartitionCtx {
                rows,
                layout,
                params,
                part: &part,
                order_keys: order_keys.as_deref(),
                frame: &frame,
            };
            compute_partition(&mut matrix, call_idx, &pctx, &call.func)?;
        }
    }
    Ok(matrix)
}

fn partition_indices(
    rows: &[EvalRow],
    layout: &[ColInfo],
    params: &[DataType],
    partition_by: &[ScalarExpr],
) -> Result<Vec<Vec<usize>>, OxidbError> {
    if partition_by.is_empty() {
        return Ok(vec![(0..rows.len()).collect()]);
    }
    let mut map: HashMap<EvalRow, usize> = HashMap::new();
    let mut parts: Vec<Vec<usize>> = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        let ctx = EvalCtx::new(layout, row.cells(), params);
        let mut cells = Vec::with_capacity(partition_by.len());
        for expr in partition_by {
            let mut c = 0;
            cells.push(eval_expr(expr, &ctx, &mut c)?);
        }
        let key = EvalRow::new(cells);
        if let Some(&pid) = map.get(&key) {
            parts[pid].push(ri);
        } else {
            let pid = parts.len();
            map.insert(key, pid);
            parts.push(vec![ri]);
        }
    }
    Ok(parts)
}

fn sort_partition(keys: &mut [OrderKey<'_>], order_by: &[OrderItem]) -> Result<(), OxidbError> {
    let mut sort_err: Option<OxidbError> = None;
    // The input index breaks all remaining ties. An unstable sort needs no scratch array.
    keys.sort_unstable_by(|a, b| {
        if sort_err.is_some() {
            return std::cmp::Ordering::Equal;
        }
        for (i, item) in order_by.iter().enumerate() {
            let ord = match cmp_order_val(&a.1[i], &b.1[i], item.descending, item.nulls) {
                Ok(o) => o,
                Err(e) => {
                    sort_err = Some(e);
                    return std::cmp::Ordering::Equal;
                }
            };
            if !ord.is_eq() {
                return ord;
            }
        }
        a.0.cmp(&b.0)
    });
    match sort_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn cmp_order_val(
    a: &DataType,
    b: &DataType,
    desc: bool,
    nulls: Option<super::ast::NullsOrder>,
) -> Result<std::cmp::Ordering, OxidbError> {
    use super::ast::NullsOrder;
    use std::cmp::Ordering;
    let nulls_first = matches!(nulls, Some(NullsOrder::First)) || (nulls.is_none() && desc);
    match (a, b) {
        (DataType::Null, DataType::Null) => Ok(Ordering::Equal),
        (DataType::Null, _) => Ok(if nulls_first { Ordering::Less } else { Ordering::Greater }),
        (_, DataType::Null) => Ok(if nulls_first { Ordering::Greater } else { Ordering::Less }),
        _ => {
            let o = values_order(a, b, "ORDER BY")?;
            Ok(if desc { o.reverse() } else { o })
        }
    }
}

struct PartitionCtx<'a> {
    rows: &'a [EvalRow],
    layout: &'a [ColInfo],
    params: &'a [DataType],
    part: &'a [usize],
    order_keys: Option<&'a [OrderKey<'a>]>,
    frame: &'a Frame<DataType>,
}

impl PartitionCtx<'_> {
    // Compare SQL keys only. The row index used to stabilize sorting is not a key.
    // Direction and null placement affect order but cannot change equality.
    fn peers(&self, i: usize, j: usize) -> Result<bool, OxidbError> {
        let Some(keys) = self.order_keys else {
            return Ok(true);
        };
        for (a, b) in keys[i].1.iter().zip(keys[j].1.iter()) {
            if !cmp_order_val(a, b, false, None)?.is_eq() {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn compute_partition(
    matrix: &mut RectangularRows<DataType>,
    call_idx: usize,
    pctx: &PartitionCtx<'_>,
    func: &WindowFunc,
) -> Result<(), OxidbError> {
    let PartitionCtx { rows, layout, params, part, .. } = *pctx;
    match func {
        WindowFunc::RowNumber => {
            for (pos, &ri) in part.iter().enumerate() {
                matrix.set(ri, call_idx, DataType::Integer(pos as i64 + 1));
            }
        }
        WindowFunc::Rank => {
            let mut rank = 1i64;
            for (pos, &ri) in part.iter().enumerate() {
                if pos > 0 && !pctx.peers(pos - 1, pos)? {
                    rank = pos as i64 + 1;
                }
                matrix.set(ri, call_idx, DataType::Integer(rank));
            }
        }
        WindowFunc::DenseRank => {
            let mut dense = 1i64;
            for (pos, &ri) in part.iter().enumerate() {
                if pos > 0 && !pctx.peers(pos - 1, pos)? {
                    dense += 1;
                }
                matrix.set(ri, call_idx, DataType::Integer(dense));
            }
        }
        WindowFunc::Lag { expr, offset, default } => {
            for (pos, &ri) in part.iter().enumerate() {
                let target = pos as isize - *offset as isize;
                matrix.set(
                    ri,
                    call_idx,
                    eval_neighbor(pctx, ri, target, expr, default.as_deref())?,
                );
            }
        }
        WindowFunc::Lead { expr, offset, default } => {
            for (pos, &ri) in part.iter().enumerate() {
                let target = pos as isize + *offset as isize;
                matrix.set(
                    ri,
                    call_idx,
                    eval_neighbor(pctx, ri, target, expr, default.as_deref())?,
                );
            }
        }
        WindowFunc::FirstValue(expr) | WindowFunc::LastValue(expr) => {
            let column = column_slot(expr, layout)?;
            let first = matches!(func, WindowFunc::FirstValue(_));
            frames::fill_frames(matrix, call_idx, pctx, |view| {
                let mut indices = view.runs.into_iter().flatten();
                let endpoint = if first { indices.next() } else { indices.next_back() };
                let Some(&ri) = endpoint else {
                    return Ok(DataType::Null);
                };
                let row = rows[ri].cells();
                if let Some(idx) = column {
                    return Ok(row.get(idx).cloned().unwrap_or(DataType::Null));
                }
                let ctx = EvalCtx::new(layout, row, params);
                eval_expr(expr, &ctx, &mut 0)
            })?;
        }
        WindowFunc::Agg { kind, distinct, arg, delim, filter } => {
            let call = AggCall {
                kind: *kind,
                distinct: *distinct,
                arg: arg.as_deref().cloned(),
                delim: delim.as_deref().cloned(),
                filter: filter.as_deref().cloned(),
            };
            moving::aggregate(matrix, call_idx, pctx, &call)?;
        }
    }
    Ok(())
}

fn eval_neighbor(
    pctx: &PartitionCtx<'_>,
    cur_ri: usize,
    target: isize,
    expr: &ScalarExpr,
    default: Option<&ScalarExpr>,
) -> Result<DataType, OxidbError> {
    if target >= 0 && (target as usize) < pctx.part.len() {
        let ctx =
            EvalCtx::new(pctx.layout, pctx.rows[pctx.part[target as usize]].cells(), pctx.params);
        let mut c = 0;
        eval_expr(expr, &ctx, &mut c)
    } else if let Some(def) = default {
        let ctx = EvalCtx::new(pctx.layout, pctx.rows[cur_ri].cells(), pctx.params);
        let mut c = 0;
        eval_expr(def, &ctx, &mut c)
    } else {
        Ok(DataType::Null)
    }
}

// Use physical positions directly. SQL does not prescribe an order within a tie.
#[cfg(test)]
mod frame_tests {
    use super::*;
    use crate::core::types::OrderedFloat;

    #[test]
    fn evaluates_once_per_peer_group_even_for_owned_results() {
        use DataType::{Integer, Null, String as Text};
        let keys = [
            (0, Cow::Owned(vec![Null])),
            (1, Cow::Owned(vec![Null])),
            (2, Cow::Owned(vec![Integer(1)])),
        ];
        let mut ctx = PartitionCtx {
            rows: &[],
            layout: &[],
            params: &[],
            part: &[0, 1, 2],
            order_keys: Some(&keys),
            frame: &Frame::default(),
        };
        let mut matrix = RectangularRows::try_filled(3, 1, Null).unwrap();
        let mut ends = Vec::new();
        frames::fill_frames(&mut matrix, 0, &ctx, |view| {
            let end = view.span.end;
            ends.push(end);
            Ok(Text(end.to_string()))
        })
        .unwrap();
        assert_eq!(ends, [2, 3]);
        assert_eq!(matrix.cells(), ["2", "2", "3"].map(|s| Text(s.into())));

        ctx.order_keys = None;
        ends.clear();
        frames::fill_frames(&mut matrix, 0, &ctx, |view| {
            let end = view.span.end;
            ends.push(end);
            Ok(Null)
        })
        .unwrap();
        assert_eq!(ends, [3]);
        ctx.part = &[];
        frames::fill_frames(&mut matrix, 0, &ctx, |_| panic!("empty partition")).unwrap();
    }

    #[test]
    fn frame_tails_use_sorted_positions_and_preserve_unordered_input() {
        use DataType::{Float, Integer, Null};
        let rows = [Integer(7), Integer(8), Null, Integer(9)].map(|v| EvalRow::new(vec![v]));
        let layout = [ColInfo::new(None, "v".into())];
        let column = ScalarExpr::Column { table: None, name: "v".into() };
        let func = WindowFunc::LastValue(Box::new(column));
        let keys = [
            (1, Cow::Owned(vec![Integer(1)])),
            (2, Cow::Owned(vec![Float(OrderedFloat(1.0))])),
            (0, Cow::Owned(vec![Integer(2)])),
            (3, Cow::Owned(vec![Integer(2)])),
        ];
        let mut ctx = PartitionCtx {
            rows: &rows,
            layout: &layout,
            params: &[],
            part: &[1, 2, 0, 3],
            order_keys: Some(&keys),
            frame: &Frame::default(),
        };
        let mut matrix = RectangularRows::try_filled(4, 1, Null).unwrap();
        compute_partition(&mut matrix, 0, &ctx, &func).unwrap();
        assert_eq!(matrix.cells(), [Integer(9), Null, Null, Integer(9)]);

        compute_partition(&mut matrix, 0, &ctx, &WindowFunc::Rank).unwrap();
        assert_eq!(matrix.cells(), [3, 1, 1, 3].map(Integer));
        compute_partition(&mut matrix, 0, &ctx, &WindowFunc::DenseRank).unwrap();
        assert_eq!(matrix.cells(), [2, 1, 1, 2].map(Integer));

        ctx.order_keys = None;
        ctx.part = &[3, 2, 0, 1];
        compute_partition(&mut matrix, 0, &ctx, &func).unwrap();
        assert_eq!(matrix.cells(), [8; 4].map(Integer));
    }

    #[test]
    fn endpoints_follow_sorted_positions_and_scatter_to_original_rows() {
        let part = [2_usize, 0, 3, 1];
        let keys = part.map(|ri| (ri, Cow::Owned(vec![DataType::Integer((ri % 2) as i64)])));
        let mut ctx = PartitionCtx {
            rows: &[],
            layout: &[],
            params: &[],
            part: &part,
            order_keys: Some(&keys),
            frame: &Frame::default(),
        };
        let mut matrix = RectangularRows::try_filled(4, 1, DataType::Null).unwrap();
        let mut ends = Vec::new();
        frames::fill_frames(&mut matrix, 0, &ctx, |view| {
            let end = view.span.end;
            ends.push(end);
            Ok(DataType::Integer(part[end - 1] as i64))
        })
        .unwrap();
        assert_eq!(ends, [2, 4]);
        assert_eq!(matrix.cells(), [0, 1, 0, 1].map(DataType::Integer));

        ctx.order_keys = None;
        ends.clear();
        frames::fill_frames(&mut matrix, 0, &ctx, |view| {
            let end = view.span.end;
            ends.push(end);
            Ok(DataType::Integer(part[end - 1] as i64))
        })
        .unwrap();
        assert_eq!(ends, [4]);
        assert_eq!(matrix.cells(), [1; 4].map(DataType::Integer));
    }
}
