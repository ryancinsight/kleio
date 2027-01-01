//! Subquery expression detection and correlated evaluation helpers
//! (`EXISTS`, `NOT EXISTS`, `IN (SELECT ...)`, `NOT IN (SELECT ...)`, scalar subqueries).

use super::ast::{ExtQuery, ScalarExpr};
use super::eval::{eval_expr, values_equal, ColInfo, EvalCtx};
use crate::core::common::OxidbError;
use crate::core::execution::operators::filter::Tribool;
use crate::core::types::DataType;

/// Outer row scope threaded into correlated subqueries.
pub(crate) struct OuterScope<'a> {
    pub(crate) layout: &'a [ColInfo],
    pub(crate) row: &'a [DataType],
}

/// Returns `true` when `expr` contains any subquery node requiring query execution.
pub(super) fn expr_has_subquery(expr: &ScalarExpr) -> bool {
    match expr {
        ScalarExpr::Exists { .. }
        | ScalarExpr::InSubquery { .. }
        | ScalarExpr::ScalarSubquery(_) => true,
        ScalarExpr::Unary { expr, .. }
        | ScalarExpr::IsNull { expr, .. }
        | ScalarExpr::IsBool { expr, .. }
        | ScalarExpr::Cast { expr, .. } => expr_has_subquery(expr),
        ScalarExpr::Binary { left, right, .. }
        | ScalarExpr::IsDistinctFrom { left, right, .. }
        | ScalarExpr::NullIf(left, right) => expr_has_subquery(left) || expr_has_subquery(right),
        ScalarExpr::Between { expr, low, high, .. } => {
            expr_has_subquery(expr) || expr_has_subquery(low) || expr_has_subquery(high)
        }
        ScalarExpr::InList { expr, list, .. } => {
            expr_has_subquery(expr) || list.iter().any(expr_has_subquery)
        }
        ScalarExpr::Like { expr, pattern, .. } => {
            expr_has_subquery(expr) || expr_has_subquery(pattern)
        }
        ScalarExpr::Case { operand, when_then, else_expr } => {
            operand.as_deref().is_some_and(expr_has_subquery)
                || when_then.iter().any(|(w, t)| expr_has_subquery(w) || expr_has_subquery(t))
                || else_expr.as_deref().is_some_and(expr_has_subquery)
        }
        ScalarExpr::Coalesce(args)
        | ScalarExpr::Routine { args, .. }
        | ScalarExpr::Func { args, .. } => args.iter().any(expr_has_subquery),
        ScalarExpr::Aggregate { arg, filter, .. } => {
            arg.as_deref().is_some_and(expr_has_subquery)
                || filter.as_deref().is_some_and(expr_has_subquery)
        }
        _ => false,
    }
}

pub(super) fn eval_exists<'q>(
    query: &'q ExtQuery,
    negated: bool,
    run_subquery: impl FnOnce(&'q ExtQuery) -> Result<super::engine::TableData, OxidbError>,
) -> Result<DataType, OxidbError> {
    let data = run_subquery(query)?;
    let exists = !data.rows.is_empty();
    Ok(DataType::Boolean(if negated { !exists } else { exists }))
}

pub(super) fn eval_in_subquery<'q>(
    expr: &ScalarExpr,
    query: &'q ExtQuery,
    negated: bool,
    ctx: &EvalCtx<'_>,
    agg_cursor: &mut usize,
    run_subquery: impl FnOnce(&'q ExtQuery) -> Result<super::engine::TableData, OxidbError>,
) -> Result<DataType, OxidbError> {
    let lhs = eval_expr(expr, ctx, agg_cursor)?;
    let data = run_subquery(query)?;
    if data.layout.len() != 1 {
        return Err(OxidbError::SqlParsing("IN subquery must return exactly one column".into()));
    }
    let mut saw_null = matches!(lhs, DataType::Null) && !data.rows.is_empty();
    let mut found = false;
    for row in &data.rows {
        let rhs = row.cells().first().unwrap_or(&DataType::Null);
        if matches!(lhs, DataType::Null) || matches!(rhs, DataType::Null) {
            saw_null = true;
            continue;
        }
        if values_equal(&lhs, rhs, "IN")? {
            found = true;
            break;
        }
    }
    let res = if found {
        Tribool::True
    } else if saw_null {
        Tribool::Unknown
    } else {
        Tribool::False
    };
    let final_tri = if negated { res.not() } else { res };
    Ok(match final_tri {
        Tribool::True => DataType::Boolean(true),
        Tribool::False => DataType::Boolean(false),
        Tribool::Unknown => DataType::Null,
    })
}

pub(super) fn eval_scalar_subquery<'q>(
    query: &'q ExtQuery,
    run_subquery: impl FnOnce(&'q ExtQuery) -> Result<super::engine::TableData, OxidbError>,
) -> Result<DataType, OxidbError> {
    let data = run_subquery(query)?;
    if data.layout.len() != 1 {
        return Err(OxidbError::SqlParsing(
            "Scalar subquery must return exactly one column".into(),
        ));
    }
    match data.rows.as_slice() {
        [] => Ok(DataType::Null),
        [one] => Ok(one.cells().first().cloned().unwrap_or(DataType::Null)),
        _ => Err(OxidbError::Execution("Scalar subquery returned more than one row".into())),
    }
}
