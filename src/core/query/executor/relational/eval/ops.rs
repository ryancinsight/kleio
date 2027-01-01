//! Unary and binary operators over scalar expressions and shared SQL 3VL.

use super::super::ast::{BinOp, ScalarExpr, UnOp};
use super::super::eval_arith::eval_arith;
use super::super::eval_ext::eval_ext_binop;
use super::{eval_expr, format_data_type_text, tri_to_data, values_equal, values_order, EvalCtx};
use crate::core::common::OxidbError;
use crate::core::execution::operators::filter::Tribool;
use crate::core::types::{DataType, OrderedFloat};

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

pub(super) fn eval_unary(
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

pub(super) fn eval_binary(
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
