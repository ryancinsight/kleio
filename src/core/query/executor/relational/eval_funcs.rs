//! Scalar functions (`LOWER`, `UPPER`, `LENGTH`, `SUBSTRING`, `TRIM`, `CONCAT`,
//! `REPLACE`, `POSITION`, `LEFT`, `RIGHT`, `ABS`, `ROUND`, `FLOOR`, `CEIL`, ...)
//! and `CAST` conversions for the relational engine.

use super::ast::CastType;
use super::eval::format_data_type_text;
use crate::core::common::types::{
    Decimal, SqlDate, SqlInterval, SqlTime, SqlTimestamp, SqlTimestampTz,
};
use crate::core::common::OxidbError;
use crate::core::types::{DataType, JsonValue, OrderedFloat};

pub(super) fn cast_value(val: DataType, target: &CastType) -> Result<DataType, OxidbError> {
    if matches!(val, DataType::Null) {
        return Ok(DataType::Null);
    }
    match target {
        CastType::Integer => match val {
            DataType::Integer(i) => Ok(DataType::Integer(i)),
            DataType::Float(f) => Ok(DataType::Integer(f.0.round() as i64)),
            DataType::Decimal(d) => {
                let r = d.round_scaled(0).map_err(|e| OxidbError::Execution(e.to_string()))?;
                i64::try_from(r.coefficient())
                    .map(DataType::Integer)
                    .map_err(|_| OxidbError::Execution("DECIMAL out of INTEGER range".into()))
            }
            DataType::Boolean(b) => Ok(DataType::Integer(i64::from(b))),
            DataType::String(s) => s
                .trim()
                .parse::<i64>()
                .map(DataType::Integer)
                .map_err(|_| OxidbError::Type(format!("Cannot cast '{s}' to INTEGER"))),
            other => Err(OxidbError::Type(format!("Cannot cast {} to INTEGER", other.type_name()))),
        },
        CastType::Float => match val {
            DataType::Float(f) => Ok(DataType::Float(f)),
            DataType::Integer(i) => Ok(DataType::Float(OrderedFloat(i as f64))),
            DataType::Decimal(d) => d
                .to_string()
                .parse::<f64>()
                .map(|f| DataType::Float(OrderedFloat(f)))
                .map_err(|_| OxidbError::Type("Cannot cast DECIMAL to FLOAT".into())),
            DataType::String(s) => s
                .trim()
                .parse::<f64>()
                .map(|f| DataType::Float(OrderedFloat(f)))
                .map_err(|_| OxidbError::Type(format!("Cannot cast '{s}' to FLOAT"))),
            other => Err(OxidbError::Type(format!("Cannot cast {} to FLOAT", other.type_name()))),
        },
        CastType::Decimal { precision, scale } => {
            let dec = match val {
                DataType::Decimal(d) => d,
                DataType::Integer(i) => Decimal::from_coefficient(i128::from(i), 0)
                    .map_err(|e| OxidbError::Execution(e.to_string()))?,
                DataType::Float(f) if f.0.is_finite() => {
                    Decimal::parse_literal(&f.0.to_string())
                        .map_err(|e| OxidbError::Type(e.to_string()))?
                }
                DataType::String(s) => {
                    Decimal::parse_literal(s.trim()).map_err(|e| OxidbError::Type(e.to_string()))?
                }
                other => {
                    return Err(OxidbError::Type(format!(
                        "Cannot cast {} to DECIMAL",
                        other.type_name()
                    )))
                }
            };
            let adjusted = match scale {
                Some(s) => {
                    dec.round_scaled(*s).map_err(|e| OxidbError::Execution(e.to_string()))?
                }
                None => dec,
            };
            if let (Some(p), Some(s)) = (precision, scale) {
                let spec = crate::core::common::types::DecimalType::new(*p, *s)
                    .map_err(|e| OxidbError::Type(e.to_string()))?;
                spec.validate(adjusted).map_err(|e| OxidbError::Execution(e.to_string()))?;
            }
            Ok(DataType::Decimal(adjusted))
        }
        CastType::Text => Ok(DataType::String(format_data_type_text(&val))),
        CastType::Varchar(max_len) => {
            let s = format_data_type_text(&val);
            if let Some(limit) = max_len {
                let truncated: String = s.chars().take(*limit as usize).collect();
                Ok(DataType::String(truncated))
            } else {
                Ok(DataType::String(s))
            }
        }
        CastType::Boolean => match val {
            DataType::Boolean(b) => Ok(DataType::Boolean(b)),
            DataType::Integer(i) => Ok(DataType::Boolean(i != 0)),
            DataType::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" | "y" => Ok(DataType::Boolean(true)),
                "false" | "f" | "0" | "no" | "n" => Ok(DataType::Boolean(false)),
                _ => Err(OxidbError::Type(format!("Cannot cast '{s}' to BOOLEAN"))),
            },
            other => Err(OxidbError::Type(format!("Cannot cast {} to BOOLEAN", other.type_name()))),
        },
        CastType::Blob => match val {
            DataType::RawBytes(b) => Ok(DataType::RawBytes(b)),
            DataType::String(s) => Ok(DataType::RawBytes(s.into_bytes())),
            other => Err(OxidbError::Type(format!("Cannot cast {} to BYTEA", other.type_name()))),
        },
        CastType::Date => match val {
            DataType::Date(d) => Ok(DataType::Date(d)),
            DataType::String(s) => SqlDate::parse(&s).map(DataType::Date).map_err(OxidbError::Type),
            other => Err(OxidbError::Type(format!("Cannot cast {} to DATE", other.type_name()))),
        },
        CastType::Time => match val {
            DataType::Time(t) => Ok(DataType::Time(t)),
            DataType::String(s) => SqlTime::parse(&s).map(DataType::Time).map_err(OxidbError::Type),
            other => Err(OxidbError::Type(format!("Cannot cast {} to TIME", other.type_name()))),
        },
        CastType::Timestamp => match val {
            DataType::Timestamp(ts) => Ok(DataType::Timestamp(ts)),
            DataType::String(s) => {
                SqlTimestamp::parse(&s).map(DataType::Timestamp).map_err(OxidbError::Type)
            }
            other => {
                Err(OxidbError::Type(format!("Cannot cast {} to TIMESTAMP", other.type_name())))
            }
        },
        CastType::TimestampTz => match val {
            DataType::TimestampTz(ts) => Ok(DataType::TimestampTz(ts)),
            DataType::String(s) => {
                SqlTimestampTz::parse(&s).map(DataType::TimestampTz).map_err(OxidbError::Type)
            }
            other => {
                Err(OxidbError::Type(format!("Cannot cast {} to TIMESTAMPTZ", other.type_name())))
            }
        },
        CastType::Interval => match val {
            DataType::Interval(iv) => Ok(DataType::Interval(iv)),
            DataType::String(s) => {
                SqlInterval::parse(&s).map(DataType::Interval).map_err(OxidbError::Type)
            }
            other => {
                Err(OxidbError::Type(format!("Cannot cast {} to INTERVAL", other.type_name())))
            }
        },
        CastType::Uuid => match val {
            DataType::Uuid(u) => Ok(DataType::Uuid(u)),
            DataType::String(s) => uuid::Uuid::parse_str(s.trim())
                .map(|u| DataType::Uuid(*u.as_bytes()))
                .map_err(|e| OxidbError::Type(format!("Invalid UUID '{s}': {e}"))),
            other => Err(OxidbError::Type(format!("Cannot cast {} to UUID", other.type_name()))),
        },
        CastType::Json => match val {
            DataType::JsonBlob(j) => Ok(DataType::JsonBlob(j)),
            DataType::String(s) => serde_json::from_str(&s)
                .map(|v| DataType::JsonBlob(JsonValue(v)))
                .map_err(|e| OxidbError::Type(format!("Invalid JSON '{s}': {e}"))),
            other => Err(OxidbError::Type(format!("Cannot cast {} to JSON", other.type_name()))),
        },
    }
}

pub(super) fn eval_func(name: &str, args: Vec<DataType>) -> Result<DataType, OxidbError> {
    match name {
        "LOWER" => unary_text(name, args, str::to_lowercase),
        "UPPER" => unary_text(name, args, str::to_uppercase),
        "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" => {
            expect_arity(name, &args, 1)?;
            match &args[0] {
                DataType::Null => Ok(DataType::Null),
                DataType::String(s) => Ok(DataType::Integer(s.chars().count() as i64)),
                other => {
                    Err(OxidbError::Type(format!("{name} expects text, got {}", other.type_name())))
                }
            }
        }
        "OCTET_LENGTH" => {
            expect_arity(name, &args, 1)?;
            match &args[0] {
                DataType::Null => Ok(DataType::Null),
                DataType::String(s) => Ok(DataType::Integer(s.len() as i64)),
                DataType::RawBytes(b) => Ok(DataType::Integer(b.len() as i64)),
                other => {
                    Err(OxidbError::Type(format!("{name} unsupported for {}", other.type_name())))
                }
            }
        }
        "TRIM" => unary_text(name, args, |s| s.trim().to_owned()),
        "LTRIM" => unary_text(name, args, |s| s.trim_start().to_owned()),
        "RTRIM" => unary_text(name, args, |s| s.trim_end().to_owned()),
        "REVERSE" => unary_text(name, args, |s| s.chars().rev().collect()),
        "CONCAT" => {
            let mut out = String::new();
            for val in &args {
                if !matches!(val, DataType::Null) {
                    out.push_str(&format_data_type_text(val));
                }
            }
            Ok(DataType::String(out))
        }
        "CONCAT_WS" => {
            if args.is_empty() {
                return Err(OxidbError::SqlParsing("CONCAT_WS requires separator".into()));
            }
            if matches!(args[0], DataType::Null) {
                return Ok(DataType::Null);
            }
            let sep = format_data_type_text(&args[0]);
            let parts: Vec<String> = args[1..]
                .iter()
                .filter(|v| !matches!(v, DataType::Null))
                .map(format_data_type_text)
                .collect();
            Ok(DataType::String(parts.join(&sep)))
        }
        "SUBSTRING" | "SUBSTR" => eval_substring(args),
        "REPLACE" => {
            expect_arity(name, &args, 3)?;
            if args.iter().any(|v| matches!(v, DataType::Null)) {
                return Ok(DataType::Null);
            }
            let (s, from, to) = (
                format_data_type_text(&args[0]),
                format_data_type_text(&args[1]),
                format_data_type_text(&args[2]),
            );
            Ok(DataType::String(s.replace(&from, &to)))
        }
        "POSITION" | "STRPOS" => {
            expect_arity(name, &args, 2)?;
            if matches!(args[0], DataType::Null) || matches!(args[1], DataType::Null) {
                return Ok(DataType::Null);
            }
            let (needle, hay) = match name {
                "STRPOS" => (format_data_type_text(&args[1]), format_data_type_text(&args[0])),
                _ => (format_data_type_text(&args[0]), format_data_type_text(&args[1])),
            };
            let pos =
                hay.find(&needle).map_or(0, |byte_idx| hay[..byte_idx].chars().count() as i64 + 1);
            Ok(DataType::Integer(pos))
        }
        "LEFT" | "RIGHT" => {
            expect_arity(name, &args, 2)?;
            if matches!(args[0], DataType::Null) || matches!(args[1], DataType::Null) {
                return Ok(DataType::Null);
            }
            let s = format_data_type_text(&args[0]);
            let DataType::Integer(n) = args[1] else {
                return Err(OxidbError::Type(format!("{name} length must be INTEGER")));
            };
            if n <= 0 {
                return Ok(DataType::String(String::new()));
            }
            let n = n as usize;
            let chars: Vec<char> = s.chars().collect();
            let slice = if name == "LEFT" {
                &chars[..chars.len().min(n)]
            } else {
                &chars[chars.len().saturating_sub(n)..]
            };
            Ok(DataType::String(slice.iter().collect()))
        }
        "ABS" => eval_abs(args),
        "ROUND" => eval_round(args),
        "FLOOR" => eval_floor_ceil(name, args, true),
        "CEIL" | "CEILING" => eval_floor_ceil(name, args, false),
        "SIGN" => eval_sign(args),
        "NOW" | "CURRENT_TIMESTAMP" => {
            expect_arity(name, &args, 0)?;
            super::eval_ext::eval_now()
        }
        "CURRENT_DATE" => {
            expect_arity(name, &args, 0)?;
            super::eval_ext::eval_current_date()
        }
        "DATE_PART" => {
            let fraction = if let [DataType::String(field), operand] = args.as_slice() {
                let instant = match operand {
                    DataType::Timestamp(t) => t.micros_since_epoch(),
                    DataType::TimestampTz(t) => t.utc_micros(),
                    DataType::Time(t) => t.micros_since_midnight(),
                    _ => 0,
                };
                if field.eq_ignore_ascii_case("second") || field.eq_ignore_ascii_case("epoch") {
                    instant.rem_euclid(1_000_000) as f64 / 1_000_000.0
                } else {
                    0.0
                }
            } else {
                0.0
            };
            match super::eval_ext::eval_extract(args)? {
                DataType::Integer(v) => Ok(DataType::Float(OrderedFloat(v as f64 + fraction))),
                value => Ok(value),
            }
        }
        "SIMILAR TO" => {
            expect_arity(name, &args, 2)?;
            if args.iter().any(|a| matches!(a, DataType::Null)) {
                return Ok(DataType::Null);
            }
            let [DataType::String(text), DataType::String(pattern)] = args.as_slice() else {
                return Err(OxidbError::Type("SIMILAR TO requires text".into()));
            };
            super::regex::similar(text, pattern).map(DataType::Boolean)
        }
        "EXTRACT" => super::eval_ext::eval_extract(args),
        "DATE_TRUNC" => super::eval_ext::eval_date_trunc(args),
        "JSONB_EXTRACT_PATH" => super::eval_ext::eval_json_extract_path(args, false),
        "JSONB_EXTRACT_PATH_TEXT" => super::eval_ext::eval_json_extract_path(args, true),
        _ => Err(OxidbError::NotImplemented { feature: format!("Scalar function '{name}'") }),
    }
}

fn expect_arity(name: &str, args: &[DataType], expected: usize) -> Result<(), OxidbError> {
    if args.len() != expected {
        return Err(OxidbError::SqlParsing(format!(
            "{name} expects {expected} argument(s), got {}",
            args.len()
        )));
    }
    Ok(())
}

fn unary_text(
    name: &str,
    args: Vec<DataType>,
    f: impl FnOnce(&str) -> String,
) -> Result<DataType, OxidbError> {
    expect_arity(name, &args, 1)?;
    match &args[0] {
        DataType::Null => Ok(DataType::Null),
        DataType::String(s) => Ok(DataType::String(f(s))),
        other => Err(OxidbError::Type(format!("{name} expects text, got {}", other.type_name()))),
    }
}

fn eval_substring(args: Vec<DataType>) -> Result<DataType, OxidbError> {
    if args.len() < 2 || args.len() > 3 {
        return Err(OxidbError::SqlParsing("SUBSTRING expects 2 or 3 arguments".into()));
    }
    if args.iter().any(|v| matches!(v, DataType::Null)) {
        return Ok(DataType::Null);
    }
    let chars: Vec<char> = format_data_type_text(&args[0]).chars().collect();
    let DataType::Integer(start_1) = args[1] else {
        return Err(OxidbError::Type("SUBSTRING start must be INTEGER".into()));
    };
    let start_idx = (start_1 - 1).max(0) as usize;
    if start_idx >= chars.len() {
        return Ok(DataType::String(String::new()));
    }
    let end_idx = if let Some(len_val) = args.get(2) {
        let DataType::Integer(len) = len_val else {
            return Err(OxidbError::Type("SUBSTRING length must be INTEGER".into()));
        };
        if *len <= 0 {
            return Ok(DataType::String(String::new()));
        }
        start_idx.saturating_add(*len as usize).min(chars.len())
    } else {
        chars.len()
    };
    Ok(DataType::String(chars[start_idx..end_idx].iter().collect()))
}

fn eval_abs(args: Vec<DataType>) -> Result<DataType, OxidbError> {
    expect_arity("ABS", &args, 1)?;
    match &args[0] {
        DataType::Null => Ok(DataType::Null),
        DataType::Integer(i) => i
            .checked_abs()
            .map(DataType::Integer)
            .ok_or_else(|| OxidbError::Execution("ABS integer overflow".into())),
        DataType::Float(f) => Ok(DataType::Float(OrderedFloat(f.0.abs()))),
        DataType::Decimal(d) => {
            d.checked_abs().map(DataType::Decimal).map_err(|e| OxidbError::Execution(e.to_string()))
        }
        other => Err(OxidbError::Type(format!("ABS expects numeric, got {}", other.type_name()))),
    }
}

fn eval_round(args: Vec<DataType>) -> Result<DataType, OxidbError> {
    if args.is_empty() || args.len() > 2 {
        return Err(OxidbError::SqlParsing("ROUND expects 1 or 2 arguments".into()));
    }
    if matches!(args[0], DataType::Null) || args.get(1).is_some_and(|v| matches!(v, DataType::Null))
    {
        return Ok(DataType::Null);
    }
    let scale = match args.get(1) {
        None => 0u8,
        Some(DataType::Integer(n)) if (0..=38).contains(n) => *n as u8,
        Some(_) => return Err(OxidbError::Type("ROUND scale must be an integer 0..=38".into())),
    };
    match &args[0] {
        DataType::Integer(i) => Ok(DataType::Integer(*i)),
        DataType::Decimal(d) => d
            .round_scaled(scale)
            .map(DataType::Decimal)
            .map_err(|e| OxidbError::Execution(e.to_string())),
        DataType::Float(f) => {
            let factor = 10_f64.powi(i32::from(scale));
            Ok(DataType::Float(OrderedFloat((f.0 * factor).round() / factor)))
        }
        other => Err(OxidbError::Type(format!("ROUND expects numeric, got {}", other.type_name()))),
    }
}

fn eval_floor_ceil(
    name: &str,
    args: Vec<DataType>,
    is_floor: bool,
) -> Result<DataType, OxidbError> {
    expect_arity(name, &args, 1)?;
    match &args[0] {
        DataType::Null => Ok(DataType::Null),
        DataType::Integer(i) => Ok(DataType::Integer(*i)),
        DataType::Float(f) => {
            let v = if is_floor { f.0.floor() } else { f.0.ceil() };
            Ok(DataType::Float(OrderedFloat(v)))
        }
        DataType::Decimal(d) => {
            let mut r = d.round_scaled(0).map_err(|e| OxidbError::Execution(e.to_string()))?;
            let cmp = r.cmp(d);
            if is_floor && cmp.is_gt() {
                let one = Decimal::from_coefficient(1, 0)
                    .map_err(|e| OxidbError::Execution(e.to_string()))?;
                r = r.checked_sub(one).map_err(|e| OxidbError::Execution(e.to_string()))?;
            } else if !is_floor && cmp.is_lt() {
                let one = Decimal::from_coefficient(1, 0)
                    .map_err(|e| OxidbError::Execution(e.to_string()))?;
                r = r.checked_add(one).map_err(|e| OxidbError::Execution(e.to_string()))?;
            }
            Ok(DataType::Decimal(r))
        }
        other => {
            Err(OxidbError::Type(format!("{name} expects numeric, got {}", other.type_name())))
        }
    }
}

fn eval_sign(args: Vec<DataType>) -> Result<DataType, OxidbError> {
    expect_arity("SIGN", &args, 1)?;
    match &args[0] {
        DataType::Null => Ok(DataType::Null),
        DataType::Integer(i) => Ok(DataType::Integer(i.signum())),
        DataType::Float(f) => Ok(DataType::Integer(if f.0 > 0.0 {
            1
        } else if f.0 < 0.0 {
            -1
        } else {
            0
        })),
        DataType::Decimal(d) => Ok(DataType::Integer(d.coefficient().signum() as i64)),
        other => Err(OxidbError::Type(format!("SIGN expects numeric, got {}", other.type_name()))),
    }
}
