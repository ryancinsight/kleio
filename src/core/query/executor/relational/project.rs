//! Flat and grouped projection plus PG-style `ORDER BY` key resolution.

use super::agg::{collect_agg_calls, eval_group_aggs, partition_groups, AggCall};
use super::ast::{EvalRow, OrderItem, ScalarExpr, SelectItem, SelectStmt};
use super::engine::TableData;
use super::eval::{eval_expr, eval_predicate, ColInfo, EvalCtx, SubqueryRunner};
use super::post_ops::sort_rows_with_keys;
use super::subquery::OuterScope;
use super::window::{collect_window_calls, eval_windows, WindowCall};
use crate::core::common::OxidbError;
use crate::core::types::DataType;

fn eval_order_keys(
    out_layout: &[ColInfo],
    projected: &[DataType],
    input_layout: &[ColInfo],
    input_row: &[DataType],
    params: &[DataType],
    order_agg: Option<&[DataType]>,
    order_by: &[OrderItem],
) -> Result<EvalRow, OxidbError> {
    let out_ctx = EvalCtx::new(out_layout, projected, params);
    let mut in_ctx = EvalCtx::new(input_layout, input_row, params);
    in_ctx.agg_values = order_agg;
    let mut keys = Vec::with_capacity(order_by.len());
    for item in order_by {
        let val = match &item.expr {
            ScalarExpr::Int(pos) if *pos >= 1 && (*pos as usize) <= out_layout.len() => {
                projected[*pos as usize - 1].clone()
            }
            expr => {
                let mut c1 = 0;
                match eval_expr(expr, &out_ctx, &mut c1) {
                    Ok(v) => v,
                    Err(OxidbError::InvalidInput { .. } | OxidbError::Execution(_)) => {
                        let mut c2 = 0;
                        eval_expr(expr, &in_ctx, &mut c2)?
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        keys.push(val);
    }
    Ok(EvalRow::new(keys))
}

fn projection_windows(items: &[SelectItem]) -> (Vec<WindowCall>, Vec<(usize, usize)>) {
    let mut calls = Vec::new();
    let mut ranges = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let start = calls.len();
        if let SelectItem::Expr { expr, .. } = item {
            collect_window_calls(expr, &mut calls);
        }
        if !calls.is_empty() {
            // Ordinary projections never allocate window ranges. If a later
            // item introduces a window, preserve the empty preceding spans.
            if ranges.is_empty() {
                ranges = Vec::with_capacity(items.len());
                ranges.resize(index, (0, 0));
            }
            ranges.push((start, calls.len()));
        }
    }
    (calls, ranges)
}

pub(super) fn project_flat(
    data: &TableData,
    items: &[SelectItem],
    params: &[DataType],
    order_by: &[OrderItem],
    outer: Option<&OuterScope<'_>>,
    subquery_runner: Option<&SubqueryRunner<'_>>,
) -> Result<TableData, OxidbError> {
    let (win_calls, win_ranges) = projection_windows(items);
    let win_matrix = if win_calls.is_empty() {
        None
    } else {
        Some(eval_windows(&data.rows, &data.layout, params, &win_calls)?)
    };
    let out_layout = build_output_layout(&data.layout, items)?;
    let mut out_rows = Vec::with_capacity(data.rows.len());
    let mut sort_keys = Vec::with_capacity(if order_by.is_empty() { 0 } else { data.rows.len() });
    for (row_idx, row) in data.rows.iter().enumerate() {
        let mut cells = Vec::with_capacity(out_layout.len());
        for (item_idx, item) in items.iter().enumerate() {
            match item {
                SelectItem::Wildcard => {
                    for (c, value) in data.layout.iter().zip(row.cells()) {
                        if !c.qualified_only {
                            cells.push(value.clone());
                        }
                    }
                }
                SelectItem::QualifiedWildcard(tbl) => {
                    for (i, c) in data.layout.iter().enumerate() {
                        if c.table.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(tbl)) {
                            cells.push(row.cells()[i].clone());
                        }
                    }
                }
                SelectItem::Expr { expr, .. } => {
                    let mut ctx = EvalCtx::new(&data.layout, row.cells(), params);
                    ctx.outer = outer;
                    ctx.subquery_runner = subquery_runner;
                    if let Some(matrix) = &win_matrix {
                        let (ws, we) = win_ranges[item_idx];
                        ctx.window_values = Some(&matrix[row_idx][ws..we]);
                    }
                    let mut cursor = 0;
                    cells.push(eval_expr(expr, &ctx, &mut cursor)?);
                }
            }
        }
        if !order_by.is_empty() {
            sort_keys.push(eval_order_keys(
                &out_layout,
                &cells,
                &data.layout,
                row.cells(),
                params,
                None,
                order_by,
            )?);
        }
        out_rows.push(EvalRow::new(cells));
    }
    if !order_by.is_empty() {
        sort_rows_with_keys(&mut out_rows, sort_keys, order_by)?;
    }
    Ok(TableData { layout: out_layout, rows: out_rows })
}

pub(super) fn project_grouped(
    data: &TableData,
    stmt: &SelectStmt,
    params: &[DataType],
    order_by: &[OrderItem],
    outer: Option<&OuterScope<'_>>,
    subquery_runner: Option<&SubqueryRunner<'_>>,
) -> Result<TableData, OxidbError> {
    let mut calls: Vec<AggCall> = Vec::new();
    let mut item_ranges: Vec<(usize, usize)> = Vec::with_capacity(stmt.items.len());
    for item in &stmt.items {
        let start = calls.len();
        if let SelectItem::Expr { expr, .. } = item {
            collect_agg_calls(expr, &mut calls);
        }
        item_ranges.push((start, calls.len()));
    }
    let having_start = calls.len();
    if let Some(h) = &stmt.having {
        collect_agg_calls(h, &mut calls);
    }
    let order_start = calls.len();
    for item in order_by {
        collect_agg_calls(&item.expr, &mut calls);
    }
    let out_layout = build_output_layout(&data.layout, &stmt.items)?;
    let mut out_rows = Vec::new();
    let mut sort_keys = Vec::new();
    for &mask in stmt.grouping_sets.as_deref().unwrap_or(&[0]) {
        let mut selected = Vec::new();
        let mut membership = Vec::new();
        let group_by = if stmt.grouping_sets.is_some() {
            for (i, expr) in stmt.group_by.iter().enumerate() {
                let absent = mask & (1u64 << i) == 0;
                membership.push((super::grouping::slot(expr, &data.layout)?, absent));
                if !absent {
                    selected.push(expr.clone());
                }
            }
            &selected
        } else {
            &stmt.group_by
        };
        let groups = partition_groups(&data.rows, group_by, &data.layout, params)?;
        for (mut rep, indices) in groups {
            for &(slot, absent) in &membership {
                if absent {
                    rep.0[slot] = DataType::Null;
                }
            }
            let agg_vals = eval_group_aggs(&data.rows, &indices, &calls, &data.layout, params)?;
            if let Some(having) = &stmt.having {
                let mut ctx = EvalCtx::new(&data.layout, rep.cells(), params);
                ctx.grouping = Some(&membership);
                ctx.agg_values = Some(&agg_vals[having_start..order_start]);
                ctx.outer = outer;
                ctx.subquery_runner = subquery_runner;
                if !eval_predicate(having, &ctx)? {
                    continue;
                }
            }
            let mut cells = Vec::with_capacity(out_layout.len());
            for (item, (s, e)) in stmt.items.iter().zip(&item_ranges) {
                match item {
                    SelectItem::Wildcard => {
                        for (c, value) in data.layout.iter().zip(rep.cells()) {
                            if !c.qualified_only {
                                cells.push(value.clone());
                            }
                        }
                    }
                    SelectItem::QualifiedWildcard(tbl) => {
                        for (i, c) in data.layout.iter().enumerate() {
                            if c.table.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(tbl)) {
                                cells.push(rep.cells()[i].clone());
                            }
                        }
                    }
                    SelectItem::Expr { expr, .. } => {
                        let mut ctx = EvalCtx::new(&data.layout, rep.cells(), params);
                        ctx.grouping = Some(&membership);
                        ctx.agg_values = Some(&agg_vals[*s..*e]);
                        ctx.outer = outer;
                        ctx.subquery_runner = subquery_runner;
                        let mut cursor = 0;
                        cells.push(eval_expr(expr, &ctx, &mut cursor)?);
                    }
                }
            }
            if !order_by.is_empty() {
                sort_keys.push(eval_order_keys(
                    &out_layout,
                    &cells,
                    &data.layout,
                    rep.cells(),
                    params,
                    Some(&agg_vals[order_start..]),
                    order_by,
                )?);
            }
            out_rows.push(EvalRow::new(cells));
        }
    }
    if !order_by.is_empty() {
        sort_rows_with_keys(&mut out_rows, sort_keys, order_by)?;
    }
    Ok(TableData { layout: out_layout, rows: out_rows })
}

fn build_output_layout(
    layout: &[ColInfo],
    items: &[SelectItem],
) -> Result<Vec<ColInfo>, OxidbError> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard => {
                out.extend(layout.iter().filter(|c| !c.qualified_only).cloned())
            }
            SelectItem::QualifiedWildcard(tbl) => {
                let matched: Vec<_> = layout
                    .iter()
                    .filter(|c| c.table.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(tbl)))
                    .cloned()
                    .collect();
                if matched.is_empty() {
                    return Err(OxidbError::InvalidInput {
                        message: format!("Unknown table or alias '{tbl}' in '{tbl}.*'"),
                    });
                }
                out.extend(matched.into_iter().map(|mut c| {
                    c.qualified_only = false;
                    c
                }));
            }
            SelectItem::Expr { expr, alias } => {
                let name = alias.clone().unwrap_or_else(|| match expr {
                    ScalarExpr::Column { name, .. } => name.clone(),
                    ScalarExpr::Aggregate { kind, .. } => format!("{kind:?}").to_ascii_lowercase(),
                    _ => "?column?".into(),
                });
                out.push(ColInfo::new(None, name));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::ast::{WindowFunc, WindowSpec};
    use super::*;

    fn scalar(n: i64) -> SelectItem {
        SelectItem::Expr { expr: ScalarExpr::Int(n), alias: None }
    }

    fn window() -> SelectItem {
        SelectItem::Expr {
            expr: ScalarExpr::Window {
                func: Box::new(WindowFunc::RowNumber),
                over: WindowSpec { partition_by: Box::new([]), order_by: Vec::new(), frame: None },
            },
            alias: None,
        }
    }

    #[test]
    fn ordinary_projection_has_no_window_allocation() {
        let items = [SelectItem::Wildcard, scalar(1), SelectItem::QualifiedWildcard("w".into())];
        let (calls, ranges) = projection_windows(&items);
        assert_eq!((calls.capacity(), ranges.capacity()), (0, 0));
    }

    #[test]
    fn later_windows_preserve_every_projection_span() {
        let items = [scalar(1), SelectItem::Wildcard, window(), scalar(2), window(), scalar(3)];
        let (calls, ranges) = projection_windows(&items);
        assert_eq!(calls.len(), 2);
        assert_eq!(ranges, [(0, 0), (0, 0), (0, 1), (1, 1), (1, 2), (2, 2)]);
        let (calls, ranges) = projection_windows(&[window(), scalar(1)]);
        assert_eq!(calls.len(), 1);
        assert_eq!(ranges, [(0, 1), (1, 1)]);
    }
}
