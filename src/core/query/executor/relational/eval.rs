//! Scalar expression evaluator and 3VL semantics for the relational engine.

use super::ast::{BinOp, ExtQuery, ScalarExpr, UnOp};
use super::engine::TableData;
use super::eval_arith::eval_arith;
use super::eval_ext::eval_ext_binop;
use super::eval_funcs::{cast_value, eval_func};
use super::subquery::{eval_exists, eval_in_subquery, eval_scalar_subquery, OuterScope};
use crate::core::common::types::Decimal;
use crate::core::common::OxidbError;
use crate::core::execution::operators::filter::{equal, like_match, order, Tribool};
use crate::core::types::{DataType, OrderedFloat};

pub(crate) type SubqueryRunner<'a> =
    dyn Fn(&ExtQuery, Option<&OuterScope<'_>>) -> Result<TableData, OxidbError> + 'a;

/// Column metadata for a row produced by a scan or join.
#[derive(Debug, Clone)]
pub(crate) struct ColInfo {
    pub(super) table: Option<String>,
    pub(super) name: String,
    pub(super) qualified_only: bool,
}

impl ColInfo {
    pub(crate) fn new(table: Option<String>, name: String) -> Self {
        Self { table, name, qualified_only: false }
    }
}

/// Evaluation context for a single row.
pub(crate) struct EvalCtx<'a> {
    pub(crate) layout: &'a [ColInfo],
    pub(crate) row: &'a [DataType],
    pub(crate) params: &'a [DataType],
    pub(super) grouping: Option<&'a [(usize, bool)]>,
    pub(crate) agg_values: Option<&'a [DataType]>,
    pub(crate) window_values: Option<&'a [DataType]>,
    pub(crate) outer: Option<&'a OuterScope<'a>>,
    pub(crate) subquery_runner: Option<&'a SubqueryRunner<'a>>,
}

impl<'a> EvalCtx<'a> {
    pub(crate) const fn new(
        layout: &'a [ColInfo],
        row: &'a [DataType],
        params: &'a [DataType],
    ) -> Self {
        Self {
            layout,
            row,
            params,
            agg_values: None,
            grouping: None,
            window_values: None,
            outer: None,
            subquery_runner: None,
        }
    }
}

pub(super) fn resolve_column_index(
    layout: &[ColInfo],
    table: Option<&str>,
    name: &str,
) -> Result<usize, OxidbError> {
    let mut matches = layout.iter().enumerate().filter(|(_, c)| {
        c.name.eq_ignore_ascii_case(name)
            && match table {
                Some(t) => c.table.as_deref().is_some_and(|ct| ct.eq_ignore_ascii_case(t)),
                None => !c.qualified_only,
            }
    });
    match (matches.next(), matches.next()) {
        (Some((idx, _)), None) => Ok(idx),
        (None, _) => {
            let label = table.map_or_else(|| name.to_owned(), |t| format!("{t}.{name}"));
            Err(OxidbError::InvalidInput { message: format!("Column '{label}' not found") })
        }
        _ => {
            let label = table.map_or_else(|| name.to_owned(), |t| format!("{t}.{name}"));
            Err(OxidbError::InvalidInput {
                message: format!("Ambiguous column reference '{label}'"),
            })
        }
    }
}

pub(super) fn format_data_type_text(val: &DataType) -> String {
    match val {
        DataType::Null => String::new(),
        DataType::Integer(i) => i.to_string(),
        DataType::Float(f) => f.0.to_string(),
        DataType::Decimal(d) => d.to_string(),
        DataType::String(s) => s.clone(),
        DataType::Boolean(b) => if *b { "true" } else { "false" }.to_string(),
        DataType::Date(d) => d.to_string(),
        DataType::Time(t) => t.to_string(),
        DataType::Timestamp(ts) => ts.to_string(),
        DataType::TimestampTz(ts) => ts.to_string(),
        DataType::Interval(iv) => iv.to_string(),
        DataType::Uuid(bytes) => uuid::Uuid::from_bytes(*bytes).to_string(),
        DataType::JsonBlob(j) => j.0.to_string(),
        DataType::RawBytes(b) => format!("\\x{}", crate::core::common::hex::encode(b)),
        other => format!("{other:?}"),
    }
}

pub(crate) fn eval_expr(
    expr: &ScalarExpr,
    ctx: &EvalCtx<'_>,
    agg_cursor: &mut usize,
) -> Result<DataType, OxidbError> {
    match expr {
        ScalarExpr::Null => Ok(DataType::Null),
        ScalarExpr::Bool(b) => Ok(DataType::Boolean(*b)),
        ScalarExpr::Int(i) => Ok(DataType::Integer(*i)),
        ScalarExpr::Float(f) => Ok(DataType::Float(OrderedFloat(*f))),
        ScalarExpr::Decimal(d) => Ok(DataType::Decimal(*d)),
        ScalarExpr::Str(s) => Ok(DataType::String(s.clone())),
        ScalarExpr::Param(idx) => ctx
            .params
            .get(*idx)
            .cloned()
            .ok_or(OxidbError::ParameterIndexOutOfBounds { index: *idx, max: ctx.params.len() }),
        ScalarExpr::Column { table, name } => {
            if let Ok(idx) = resolve_column_index(ctx.layout, table.as_deref(), name) {
                return Ok(ctx.row.get(idx).cloned().unwrap_or(DataType::Null));
            }
            if let Some(outer) = ctx.outer {
                if let Ok(idx) = resolve_column_index(outer.layout, table.as_deref(), name) {
                    return Ok(outer.row.get(idx).cloned().unwrap_or(DataType::Null));
                }
            }
            let err = resolve_column_index(ctx.layout, table.as_deref(), name);
            Err(err.err().unwrap_or_else(|| OxidbError::InvalidInput {
                message: format!("Column '{name}' not found"),
            }))
        }
        ScalarExpr::Aggregate { .. } => {
            let values = ctx.agg_values.ok_or_else(|| {
                OxidbError::Execution("Aggregate function not allowed in this context".into())
            })?;
            let pos = *agg_cursor;
            *agg_cursor += 1;
            values
                .get(pos)
                .cloned()
                .ok_or_else(|| OxidbError::Internal("Aggregate slot out of range".into()))
        }
        ScalarExpr::Window { .. } => {
            let values = ctx.window_values.ok_or_else(|| {
                OxidbError::Execution("Window function not allowed in this context".into())
            })?;
            let pos = *agg_cursor;
            *agg_cursor += 1;
            values
                .get(pos)
                .cloned()
                .ok_or_else(|| OxidbError::Internal("Window slot out of range".into()))
        }
        ScalarExpr::Exists { query, negated } => {
            let runner = ctx.subquery_runner.ok_or_else(|| {
                OxidbError::Execution("Subquery not allowed in this context".into())
            })?;
            let scope = OuterScope { layout: ctx.layout, row: ctx.row };
            eval_exists(query, *negated, &|q| runner(q, Some(&scope)))
        }
        ScalarExpr::InSubquery { expr, query, negated } => {
            let runner = ctx.subquery_runner.ok_or_else(|| {
                OxidbError::Execution("Subquery not allowed in this context".into())
            })?;
            let scope = OuterScope { layout: ctx.layout, row: ctx.row };
            eval_in_subquery(expr, query, *negated, ctx, agg_cursor, &|q| runner(q, Some(&scope)))
        }
        ScalarExpr::ScalarSubquery(query) => {
            let runner = ctx.subquery_runner.ok_or_else(|| {
                OxidbError::Execution("Subquery not allowed in this context".into())
            })?;
            let scope = OuterScope { layout: ctx.layout, row: ctx.row };
            eval_scalar_subquery(query, &|q| runner(q, Some(&scope)))
        }
        ScalarExpr::Unary { op, expr } => eval_unary(*op, expr, ctx, agg_cursor),
        ScalarExpr::Binary { op, left, right } => eval_binary(*op, left, right, ctx, agg_cursor),
        ScalarExpr::IsNull { expr, negated } => {
            let val = eval_expr(expr, ctx, agg_cursor)?;
            let is_null = matches!(val, DataType::Null);
            Ok(DataType::Boolean(if *negated { !is_null } else { is_null }))
        }
        ScalarExpr::IsBool { expr, value, negated } => {
            let val = eval_expr(expr, ctx, agg_cursor)?;
            let matches_val = matches!(val, DataType::Boolean(b) if b == *value);
            Ok(DataType::Boolean(if *negated { !matches_val } else { matches_val }))
        }
        ScalarExpr::IsDistinctFrom { left, right, negated } => {
            let lhs = eval_expr(left, ctx, agg_cursor)?;
            let rhs = eval_expr(right, ctx, agg_cursor)?;
            let distinct = match (&lhs, &rhs) {
                (DataType::Null, DataType::Null) => false,
                (DataType::Null, _) | (_, DataType::Null) => true,
                (a, b) => !values_equal(a, b, "IS DISTINCT FROM")?,
            };
            Ok(DataType::Boolean(if *negated { !distinct } else { distinct }))
        }
        ScalarExpr::Between { expr, low, high, negated } => {
            let val = eval_expr(expr, ctx, agg_cursor)?;
            let lo = eval_expr(low, ctx, agg_cursor)?;
            let hi = eval_expr(high, ctx, agg_cursor)?;
            let ge = tri_cmp(&val, &lo, |o| o.is_ge(), "BETWEEN")?;
            let le = tri_cmp(&val, &hi, |o| o.is_le(), "BETWEEN")?;
            let res = ge.and(le);
            Ok(tri_to_data(if *negated { res.not() } else { res }))
        }
        ScalarExpr::InList { expr, list, negated } => {
            let lhs = eval_expr(expr, ctx, agg_cursor)?;
            let mut saw_null = matches!(lhs, DataType::Null);
            let mut found = false;
            for item in list {
                let rhs = eval_expr(item, ctx, agg_cursor)?;
                if matches!(lhs, DataType::Null) || matches!(rhs, DataType::Null) {
                    saw_null = true;
                    continue;
                }
                if values_equal(&lhs, &rhs, "IN")? {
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
            Ok(tri_to_data(if *negated { res.not() } else { res }))
        }
        ScalarExpr::Like { expr, pattern, case_insensitive, negated } => {
            let lhs = eval_expr(expr, ctx, agg_cursor)?;
            let pat = eval_expr(pattern, ctx, agg_cursor)?;
            let res = match (&lhs, &pat) {
                (DataType::Null, _) | (_, DataType::Null) => Tribool::Unknown,
                (DataType::String(s), DataType::String(p)) => {
                    Tribool::from_bool(like_match(s, p, *case_insensitive))
                }
                _ => {
                    return Err(OxidbError::Type(
                        "LIKE/ILIKE operands must be text or NULL".into(),
                    ));
                }
            };
            Ok(tri_to_data(if *negated { res.not() } else { res }))
        }
        ScalarExpr::Case { operand, when_then, else_expr } => {
            let base = operand.as_ref().map(|e| eval_expr(e, ctx, agg_cursor)).transpose()?;
            for (when_e, then_e) in when_then {
                let w = eval_expr(when_e, ctx, agg_cursor)?;
                let matched = match &base {
                    None => matches!(w, DataType::Boolean(true)),
                    Some(DataType::Null) => false,
                    Some(_) if matches!(w, DataType::Null) => false,
                    Some(b) => values_equal(b, &w, "CASE")?,
                };
                if matched {
                    return eval_expr(then_e, ctx, agg_cursor);
                }
            }
            match else_expr {
                Some(e) => eval_expr(e, ctx, agg_cursor),
                None => Ok(DataType::Null),
            }
        }
        ScalarExpr::Cast { expr, target } => {
            let val = eval_expr(expr, ctx, agg_cursor)?;
            cast_value(val, target)
        }
        ScalarExpr::Coalesce(args) => {
            for arg in args {
                let val = eval_expr(arg, ctx, agg_cursor)?;
                if !matches!(val, DataType::Null) {
                    return Ok(val);
                }
            }
            Ok(DataType::Null)
        }
        ScalarExpr::NullIf(left, right) => {
            let a = eval_expr(left, ctx, agg_cursor)?;
            let b = eval_expr(right, ctx, agg_cursor)?;
            if matches!(a, DataType::Null) || matches!(b, DataType::Null) {
                return Ok(a);
            }
            if values_equal(&a, &b, "NULLIF")? {
                Ok(DataType::Null)
            } else {
                Ok(a)
            }
        }
        ScalarExpr::Func { name, args } if name.eq_ignore_ascii_case("GROUPING") => {
            let keys = ctx
                .grouping
                .ok_or_else(|| OxidbError::SqlParsing("GROUPING outside grouping sets".into()))?;
            if args.is_empty() || args.len() > 63 {
                return Err(OxidbError::SqlParsing("Invalid GROUPING arity".into()));
            }
            let mut result = 0;
            for arg in args {
                let slot = super::grouping::slot(arg, ctx.layout)?;
                let (_, absent) = keys
                    .iter()
                    .find(|(i, _)| *i == slot)
                    .ok_or_else(|| OxidbError::SqlParsing("Unknown grouping key".into()))?;
                result = 2 * result + i64::from(*absent);
            }
            Ok(DataType::Integer(result))
        }
        ScalarExpr::Func { name, args } => {
            let mut vals = Vec::with_capacity(args.len());
            for arg in args {
                vals.push(eval_expr(arg, ctx, agg_cursor)?);
            }
            eval_func(name, vals)
        }
    }
}

pub(crate) fn eval_predicate(expr: &ScalarExpr, ctx: &EvalCtx<'_>) -> Result<bool, OxidbError> {
    let mut cursor = 0;
    match eval_expr(expr, ctx, &mut cursor)? {
        DataType::Boolean(b) => Ok(b),
        DataType::Null => Ok(false),
        other => Err(OxidbError::Type(format!(
            "Expected BOOLEAN predicate, found {}",
            other.type_name()
        ))),
    }
}

pub(super) fn values_equal(lhs: &DataType, rhs: &DataType, op: &str) -> Result<bool, OxidbError> {
    match (lhs, rhs) {
        (DataType::Decimal(a), DataType::Integer(b)) => {
            let bd = Decimal::from_coefficient(i128::from(*b), 0)
                .map_err(|e| OxidbError::Execution(e.to_string()))?;
            Ok(a.cmp(&bd).is_eq())
        }
        (DataType::Integer(a), DataType::Decimal(b)) => {
            let ad = Decimal::from_coefficient(i128::from(*a), 0)
                .map_err(|e| OxidbError::Execution(e.to_string()))?;
            Ok(ad.cmp(b).is_eq())
        }
        _ => equal(lhs, rhs, op),
    }
}

pub(super) fn values_order(
    lhs: &DataType,
    rhs: &DataType,
    op: &str,
) -> Result<std::cmp::Ordering, OxidbError> {
    match (lhs, rhs) {
        (DataType::Decimal(a), DataType::Integer(b)) => {
            let bd = Decimal::from_coefficient(i128::from(*b), 0)
                .map_err(|e| OxidbError::Execution(e.to_string()))?;
            Ok(a.cmp(&bd))
        }
        (DataType::Integer(a), DataType::Decimal(b)) => {
            let ad = Decimal::from_coefficient(i128::from(*a), 0)
                .map_err(|e| OxidbError::Execution(e.to_string()))?;
            Ok(ad.cmp(b))
        }
        _ => order(lhs, rhs, op),
    }
}

fn tri_cmp(
    lhs: &DataType,
    rhs: &DataType,
    pred: impl FnOnce(std::cmp::Ordering) -> bool,
    op: &str,
) -> Result<Tribool, OxidbError> {
    if matches!(lhs, DataType::Null) || matches!(rhs, DataType::Null) {
        return Ok(Tribool::Unknown);
    }
    Ok(Tribool::from_bool(pred(values_order(lhs, rhs, op)?)))
}

const fn tri_to_data(tri: Tribool) -> DataType {
    match tri {
        Tribool::True => DataType::Boolean(true),
        Tribool::False => DataType::Boolean(false),
        Tribool::Unknown => DataType::Null,
    }
}

fn data_to_tri(val: &DataType, op: &str) -> Result<Tribool, OxidbError> {
    match val {
        DataType::Boolean(true) => Ok(Tribool::True),
        DataType::Boolean(false) => Ok(Tribool::False),
        DataType::Null => Ok(Tribool::Unknown),
        other => Err(OxidbError::Type(format!(
            "Expected BOOLEAN operand for {op}, found {}",
            other.type_name()
        ))),
    }
}

fn eval_unary(
    op: UnOp,
    expr: &ScalarExpr,
    ctx: &EvalCtx<'_>,
    agg_cursor: &mut usize,
) -> Result<DataType, OxidbError> {
    let val = eval_expr(expr, ctx, agg_cursor)?;
    match op {
        UnOp::Not => Ok(tri_to_data(data_to_tri(&val, "NOT")?.not())),
        UnOp::Pos => match val {
            DataType::Null | DataType::Integer(_) | DataType::Float(_) | DataType::Decimal(_) => {
                Ok(val)
            }
            other => {
                Err(OxidbError::Type(format!("Unary '+' unsupported on {}", other.type_name())))
            }
        },
        UnOp::Neg => match val {
            DataType::Null => Ok(DataType::Null),
            DataType::Integer(i) => i
                .checked_neg()
                .map(DataType::Integer)
                .ok_or_else(|| OxidbError::Execution("Integer negation overflow".into())),
            DataType::Float(f) => Ok(DataType::Float(OrderedFloat(-f.0))),
            DataType::Decimal(d) => d
                .checked_neg()
                .map(DataType::Decimal)
                .map_err(|e| OxidbError::Execution(format!("Decimal negation error: {e}"))),
            other => {
                Err(OxidbError::Type(format!("Unary '-' unsupported on {}", other.type_name())))
            }
        },
    }
}

fn eval_binary(
    op: BinOp,
    left: &ScalarExpr,
    right: &ScalarExpr,
    ctx: &EvalCtx<'_>,
    agg_cursor: &mut usize,
) -> Result<DataType, OxidbError> {
    match op {
        BinOp::And => {
            let l = data_to_tri(&eval_expr(left, ctx, agg_cursor)?, "AND")?;
            let r = data_to_tri(&eval_expr(right, ctx, agg_cursor)?, "AND")?;
            Ok(tri_to_data(l.and(r)))
        }
        BinOp::Or => {
            let l = data_to_tri(&eval_expr(left, ctx, agg_cursor)?, "OR")?;
            let r = data_to_tri(&eval_expr(right, ctx, agg_cursor)?, "OR")?;
            Ok(tri_to_data(l.or(r)))
        }
        BinOp::Concat => {
            let l = eval_expr(left, ctx, agg_cursor)?;
            let r = eval_expr(right, ctx, agg_cursor)?;
            if matches!(l, DataType::Null) || matches!(r, DataType::Null) {
                return Ok(DataType::Null);
            }
            Ok(DataType::String(format!(
                "{}{}",
                format_data_type_text(&l),
                format_data_type_text(&r)
            )))
        }
        BinOp::NullSafeEq => {
            let l = eval_expr(left, ctx, agg_cursor)?;
            let r = eval_expr(right, ctx, agg_cursor)?;
            let eq = match (&l, &r) {
                (DataType::Null, DataType::Null) => true,
                (DataType::Null, _) | (_, DataType::Null) => false,
                (a, b) => values_equal(a, b, "<=>")?,
            };
            Ok(DataType::Boolean(eq))
        }
        BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
            let l = eval_expr(left, ctx, agg_cursor)?;
            let r = eval_expr(right, ctx, agg_cursor)?;
            if matches!(l, DataType::Null) || matches!(r, DataType::Null) {
                return Ok(DataType::Null);
            }
            let b = match op {
                BinOp::Eq => values_equal(&l, &r, "=")?,
                BinOp::NotEq => !values_equal(&l, &r, "<>")?,
                BinOp::Lt => values_order(&l, &r, "<")?.is_lt(),
                BinOp::Le => values_order(&l, &r, "<=")?.is_le(),
                BinOp::Gt => values_order(&l, &r, ">")?.is_gt(),
                BinOp::Ge => values_order(&l, &r, ">=")?.is_ge(),
                _ => unreachable!(),
            };
            Ok(DataType::Boolean(b))
        }
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
            let l = eval_expr(left, ctx, agg_cursor)?;
            let r = eval_expr(right, ctx, agg_cursor)?;
            eval_arith(op, l, r)
        }
        BinOp::JsonArrow
        | BinOp::JsonArrowText
        | BinOp::JsonContains
        | BinOp::RegexMatch
        | BinOp::RegexNotMatch
        | BinOp::RegexIMatch
        | BinOp::RegexNotIMatch => {
            let l = eval_expr(left, ctx, agg_cursor)?;
            let r = eval_expr(right, ctx, agg_cursor)?;
            eval_ext_binop(op, &l, &r)
        }
    }
}
