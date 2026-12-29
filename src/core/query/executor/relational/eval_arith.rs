//! Arithmetic and date-arithmetic evaluation helpers for the relational engine.

use super::ast::BinOp;
use crate::core::common::types::{Decimal, SqlDate};
use crate::core::common::OxidbError;
use crate::core::types::{DataType, OrderedFloat};

pub(super) fn eval_arith(op: BinOp, lhs: DataType, rhs: DataType) -> Result<DataType, OxidbError> {
    if matches!(lhs, DataType::Null) || matches!(rhs, DataType::Null) {
        return Ok(DataType::Null);
    }
    match (op, &lhs, &rhs) {
        (
            BinOp::Add,
            DataType::Interval(_),
            DataType::Date(_) | DataType::Timestamp(_) | DataType::TimestampTz(_),
        ) => eval_arith(op, rhs, lhs),
        (
            BinOp::Add | BinOp::Sub,
            DataType::Date(_) | DataType::Timestamp(_) | DataType::TimestampTz(_),
            DataType::Interval(delta),
        ) => {
            use crate::core::common::types::{SqlTimestamp, SqlTimestampTz};
            let us = match &lhs {
                DataType::Date(d) => i64::from(d.days_since_epoch()) * 86_400_000_000,
                DataType::Timestamp(t) => t.micros_since_epoch(),
                DataType::TimestampTz(t) => t.utc_micros(),
                _ => unreachable!(),
            };
            delta
                .shift_micros(us, op == BinOp::Add)
                .and_then(|value| {
                    if matches!(lhs, DataType::TimestampTz(_)) {
                        SqlTimestampTz::checked_utc(value).map(DataType::TimestampTz)
                    } else {
                        SqlTimestamp::checked_micros(value).map(DataType::Timestamp)
                    }
                })
                .ok_or_else(|| OxidbError::Execution("Timestamp overflow".into()))
        }
        (BinOp::Sub, DataType::Date(_), DataType::Integer(n)) => {
            let neg = n
                .checked_neg()
                .ok_or_else(|| OxidbError::Execution("DATE subtraction overflow".into()))?;
            eval_arith(BinOp::Add, lhs, DataType::Integer(neg))
        }
        (BinOp::Add, DataType::Date(d), DataType::Integer(days)) => {
            let delta = i32::try_from(*days)
                .map_err(|_| OxidbError::Execution("DATE addition overflow".into()))?;
            let shifted = d
                .days_since_epoch()
                .checked_add(delta)
                .ok_or_else(|| OxidbError::Execution("DATE addition overflow".into()))?;
            let text = SqlDate::parse(&format_days(shifted)).map_err(OxidbError::Execution)?;
            Ok(DataType::Date(text))
        }
        (BinOp::Sub, DataType::Date(d1), DataType::Date(d2)) => Ok(DataType::Integer(
            i64::from(d1.days_since_epoch()) - i64::from(d2.days_since_epoch()),
        )),
        (
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod,
            DataType::Integer(a),
            DataType::Integer(b),
        ) => match op {
            BinOp::Add => a
                .checked_add(*b)
                .map(DataType::Integer)
                .ok_or_else(|| OxidbError::Execution("Integer overflow".into())),
            BinOp::Sub => a
                .checked_sub(*b)
                .map(DataType::Integer)
                .ok_or_else(|| OxidbError::Execution("Integer overflow".into())),
            BinOp::Mul => a
                .checked_mul(*b)
                .map(DataType::Integer)
                .ok_or_else(|| OxidbError::Execution("Integer overflow".into())),
            BinOp::Div => {
                if *b == 0 {
                    return Err(OxidbError::Execution("Division by zero".into()));
                }
                a.checked_div(*b)
                    .map(DataType::Integer)
                    .ok_or_else(|| OxidbError::Execution("Integer overflow".into()))
            }
            BinOp::Mod => {
                if *b == 0 {
                    return Err(OxidbError::Execution("Division by zero".into()));
                }
                a.checked_rem(*b)
                    .map(DataType::Integer)
                    .ok_or_else(|| OxidbError::Execution("Integer overflow".into()))
            }
            _ => unreachable!(),
        },
        (_, DataType::Decimal(_), DataType::Decimal(_) | DataType::Integer(_))
        | (_, DataType::Integer(_), DataType::Decimal(_)) => {
            let a = to_decimal(&lhs)?;
            let b = to_decimal(&rhs)?;
            let res = match op {
                BinOp::Add => a.checked_add(b),
                BinOp::Sub => a.checked_sub(b),
                BinOp::Mul => a.checked_mul(b),
                BinOp::Div => {
                    if b.coefficient() == 0 {
                        return Err(OxidbError::Execution("Division by zero".into()));
                    }
                    let target = a.scale().max(b.scale()).max(6);
                    a.checked_div_scaled(b, target)
                }
                BinOp::Mod => {
                    if b.coefficient() == 0 {
                        return Err(OxidbError::Execution("Division by zero".into()));
                    }
                    a.checked_rem(b)
                }
                _ => unreachable!(),
            }
            .map_err(|e| OxidbError::Execution(format!("Decimal arithmetic error: {e}")))?;
            Ok(DataType::Decimal(res))
        }
        (
            _,
            DataType::Float(_) | DataType::Integer(_),
            DataType::Float(_) | DataType::Integer(_),
        ) => {
            let a = to_f64(&lhs)?;
            let b = to_f64(&rhs)?;
            let res = match op {
                BinOp::Add => a + b,
                BinOp::Sub => a - b,
                BinOp::Mul => a * b,
                BinOp::Div => {
                    if b == 0.0 {
                        return Err(OxidbError::Execution("Division by zero".into()));
                    }
                    a / b
                }
                BinOp::Mod => {
                    if b == 0.0 {
                        return Err(OxidbError::Execution("Division by zero".into()));
                    }
                    a % b
                }
                _ => unreachable!(),
            };
            Ok(DataType::Float(OrderedFloat(res)))
        }
        _ => Err(OxidbError::Type(format!(
            "Unsupported arithmetic between {} and {}",
            lhs.type_name(),
            rhs.type_name()
        ))),
    }
}

fn to_decimal(val: &DataType) -> Result<Decimal, OxidbError> {
    match val {
        DataType::Decimal(d) => Ok(*d),
        DataType::Integer(i) => Decimal::from_coefficient(i128::from(*i), 0)
            .map_err(|e| OxidbError::Execution(e.to_string())),
        other => Err(OxidbError::Type(format!("Cannot convert {} to DECIMAL", other.type_name()))),
    }
}

fn to_f64(val: &DataType) -> Result<f64, OxidbError> {
    match val {
        DataType::Float(f) => Ok(f.0),
        DataType::Integer(i) => Ok(*i as f64),
        DataType::Decimal(d) => {
            d.to_string().parse::<f64>().map_err(|e| OxidbError::Execution(e.to_string()))
        }
        other => Err(OxidbError::Type(format!("Cannot convert {} to FLOAT", other.type_name()))),
    }
}

fn format_days(days: i32) -> String {
    let z = i64::from(days) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
}
