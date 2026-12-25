//! Flat and grouped projection plus PG-style `ORDER BY` key resolution.

use super::agg::{collect_agg_calls, eval_group_aggs, partition_groups, AggCall};
use super::ast::{EvalRow, OrderItem, ScalarExpr, SelectItem, SelectStmt};
use super::engine::TableData;
use super::eval::{eval_expr, eval_predicate, ColInfo, EvalCtx};
use super::post_ops::sort_rows_with_keys;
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
    let out_ctx = EvalCtx { layout: out_layout, row: projected, params, agg_values: None };
    let in_ctx = EvalCtx { layout: input_layout, row: input_row, params, agg_values: order_agg };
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

pub(super) fn project_flat(
    data: &TableData,
    items: &[SelectItem],
    params: &[DataType],
    order_by: &[OrderItem],
) -> Result<TableData, OxidbError> {
    let out_layout = build_output_layout(&data.layout, items)?;
    let mut out_rows = Vec::with_capacity(data.rows.len());
    let mut sort_keys = Vec::with_capacity(if order_by.is_empty() { 0 } else { data.rows.len() });
    for row in &data.rows {
        let ctx = EvalCtx { layout: &data.layout, row: row.cells(), params, agg_values: None };
        let mut cells = Vec::with_capacity(out_layout.len());
        for item in items {
            match item {
                SelectItem::Wildcard => cells.extend_from_slice(row.cells()),
                SelectItem::QualifiedWildcard(tbl) => {
                    for (i, c) in data.layout.iter().enumerate() {
                        if c.table.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(tbl)) {
                            cells.push(row.cells()[i].clone());
                        }
                    }
                }
                SelectItem::Expr { expr, .. } => {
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
) -> Result<TableData, OxidbError> {
    let groups = partition_groups(&data.rows, &stmt.group_by, &data.layout, params)?;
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
    for (rep, indices) in &groups {
        let agg_vals = eval_group_aggs(&data.rows, indices, &calls, &data.layout, params)?;
        if let Some(having) = &stmt.having {
            let ctx = EvalCtx {
                layout: &data.layout,
                row: rep.cells(),
                params,
                agg_values: Some(&agg_vals[having_start..order_start]),
            };
            if !eval_predicate(having, &ctx)? {
                continue;
            }
        }
        let mut cells = Vec::with_capacity(out_layout.len());
        for (item, (s, e)) in stmt.items.iter().zip(&item_ranges) {
            match item {
                SelectItem::Wildcard => cells.extend_from_slice(rep.cells()),
                SelectItem::QualifiedWildcard(tbl) => {
                    for (i, c) in data.layout.iter().enumerate() {
                        if c.table.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(tbl)) {
                            cells.push(rep.cells()[i].clone());
                        }
                    }
                }
                SelectItem::Expr { expr, .. } => {
                    let ctx = EvalCtx {
                        layout: &data.layout,
                        row: rep.cells(),
                        params,
                        agg_values: Some(&agg_vals[*s..*e]),
                    };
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
            SelectItem::Wildcard => out.extend(layout.iter().cloned()),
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
                out.extend(matched);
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
