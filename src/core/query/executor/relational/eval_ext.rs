//! Extended SQL operators and functions: JSONB (`->`, `->>`, `@>`, path extraction),
//! temporal (`NOW`, `CURRENT_DATE`, `EXTRACT`, `DATE_TRUNC`), and bounded regex matching.

use super::eval::format_data_type_text;
use crate::core::common::types::{SqlDate, SqlTimestamp, SqlTimestampTz};
use crate::core::common::OxidbError;
use crate::core::types::{DataType, JsonValue};
use std::time::{SystemTime, UNIX_EPOCH};

const MICROS_PER_SEC: i64 = 1_000_000;
const MICROS_PER_MIN: i64 = 60 * MICROS_PER_SEC;
const MICROS_PER_HOUR: i64 = 60 * MICROS_PER_MIN;
const MICROS_PER_DAY: i64 = 24 * MICROS_PER_HOUR;

fn parse_json(val: &DataType) -> Result<Option<serde_json::Value>, OxidbError> {
    match val {
        DataType::Null => Ok(None),
        DataType::JsonBlob(j) => Ok(Some(j.0.clone())),
        DataType::String(s) => serde_json::from_str(s)
            .map(Some)
            .map_err(|e| OxidbError::Type(format!("Invalid JSON input: {e}"))),
        other => Err(OxidbError::Type(format!("Expected JSON operand, got {}", other.type_name()))),
    }
}

fn json_step<'a>(cur: &'a serde_json::Value, key: &DataType) -> Option<&'a serde_json::Value> {
    match (cur, key) {
        (serde_json::Value::Object(map), DataType::String(k)) => map.get(k),
        (serde_json::Value::Array(arr), DataType::Integer(i)) => {
            if *i < 0 {
                let rev = (-*i) as usize;
                arr.len().checked_sub(rev).and_then(|idx| arr.get(idx))
            } else {
                arr.get(*i as usize)
            }
        }
        _ => None,
    }
}

pub(super) fn eval_json_arrow(lhs: &DataType, rhs: &DataType) -> Result<DataType, OxidbError> {
    if matches!(rhs, DataType::Null) {
        return Ok(DataType::Null);
    }
    let Some(doc) = parse_json(lhs)? else {
        return Ok(DataType::Null);
    };
    Ok(json_step(&doc, rhs).cloned().map_or(DataType::Null, |v| DataType::JsonBlob(JsonValue(v))))
}

pub(super) fn eval_json_arrow_text(lhs: &DataType, rhs: &DataType) -> Result<DataType, OxidbError> {
    if matches!(rhs, DataType::Null) {
        return Ok(DataType::Null);
    }
    let Some(doc) = parse_json(lhs)? else {
        return Ok(DataType::Null);
    };
    Ok(json_step(&doc, rhs).map_or(DataType::Null, json_to_text))
}

fn json_to_text(v: &serde_json::Value) -> DataType {
    match v {
        serde_json::Value::Null => DataType::Null,
        serde_json::Value::String(s) => DataType::String(s.clone()),
        other => DataType::String(other.to_string()),
    }
}

pub(super) fn eval_json_contains(lhs: &DataType, rhs: &DataType) -> Result<DataType, OxidbError> {
    let (Some(a), Some(b)) = (parse_json(lhs)?, parse_json(rhs)?) else {
        return Ok(DataType::Null);
    };
    Ok(DataType::Boolean(json_contains_value(&a, &b)))
}

fn json_contains_value(container: &serde_json::Value, item: &serde_json::Value) -> bool {
    match (container, item) {
        (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
            b.iter().all(|(k, v)| a.get(k).is_some_and(|av| json_contains_value(av, v)))
        }
        (serde_json::Value::Array(a), serde_json::Value::Array(b)) => {
            b.iter().all(|bv| a.iter().any(|av| json_contains_value(av, bv)))
        }
        _ => container == item,
    }
}

pub(super) fn eval_json_extract_path(
    args: Vec<DataType>,
    as_text: bool,
) -> Result<DataType, OxidbError> {
    if args.is_empty() {
        return Err(OxidbError::SqlParsing("JSONB_EXTRACT_PATH requires JSON argument".into()));
    }
    if args.iter().any(|a| matches!(a, DataType::Null)) {
        return Ok(DataType::Null);
    }
    let Some(mut cur) = parse_json(&args[0])? else {
        return Ok(DataType::Null);
    };
    for part in &args[1..] {
        let key = format_data_type_text(part);
        let next = match cur {
            serde_json::Value::Object(mut map) => map.remove(&key),
            serde_json::Value::Array(mut arr) => {
                key.parse::<usize>().ok().filter(|&idx| idx < arr.len()).map(|idx| arr.remove(idx))
            }
            _ => None,
        };
        match next {
            Some(v) => cur = v,
            None => return Ok(DataType::Null),
        }
    }
    Ok(if as_text { json_to_text(&cur) } else { DataType::JsonBlob(JsonValue(cur)) })
}

fn now_utc_micros() -> Result<i64, OxidbError> {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| OxidbError::Execution(format!("System clock error: {e}")))?;
    i64::try_from(dur.as_micros()).map_err(|_| OxidbError::Execution("Timestamp overflow".into()))
}

fn civil_from_days(days: i32) -> (i32, u32, u32) {
    let z = i64::from(days) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((y + i64::from(m <= 2)) as i32, m as u32, d as u32)
}

fn format_date(year: i32, month: u32, day: u32) -> String {
    format!("{year:04}-{month:02}-{day:02}")
}

fn split_micros(micros: i64) -> (i32, u32, u32, u32, u32, u32, i64) {
    let days = micros.div_euclid(MICROS_PER_DAY) as i32;
    let tod = micros.rem_euclid(MICROS_PER_DAY);
    let (y, m, d) = civil_from_days(days);
    let h = (tod / MICROS_PER_HOUR) as u32;
    let rem = tod % MICROS_PER_HOUR;
    let min = (rem / MICROS_PER_MIN) as u32;
    let rem = rem % MICROS_PER_MIN;
    let sec = (rem / MICROS_PER_SEC) as u32;
    let us = rem % MICROS_PER_SEC;
    (y, m, d, h, min, sec, us)
}

pub(super) fn eval_now() -> Result<DataType, OxidbError> {
    let us = now_utc_micros()?;
    let (y, m, d, h, min, sec, frac) = split_micros(us);
    let text = format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{sec:02}.{frac:06}Z");
    SqlTimestampTz::parse(&text).map(DataType::TimestampTz).map_err(OxidbError::Execution)
}

pub(super) fn eval_current_date() -> Result<DataType, OxidbError> {
    let us = now_utc_micros()?;
    let (y, m, d, _, _, _, _) = split_micros(us);
    SqlDate::parse(&format_date(y, m, d)).map(DataType::Date).map_err(OxidbError::Execution)
}

pub(super) fn eval_extract(args: Vec<DataType>) -> Result<DataType, OxidbError> {
    if args.len() != 2 {
        return Err(OxidbError::SqlParsing("EXTRACT requires field and temporal operand".into()));
    }
    if matches!(args[0], DataType::Null) || matches!(args[1], DataType::Null) {
        return Ok(DataType::Null);
    }
    let field = format_data_type_text(&args[0]).to_ascii_uppercase();
    let (y, m, d, h, min, sec, epoch, days) = match &args[1] {
        DataType::Date(dt) => {
            let days = dt.days_since_epoch();
            let (y, m, d) = civil_from_days(days);
            (y, m, d, 0, 0, 0, i64::from(days) * 86_400, days)
        }
        DataType::Time(tm) => {
            let (_, _, _, h, min, sec, _) = split_micros(tm.micros_since_midnight());
            (0, 0, 0, h, min, sec, tm.micros_since_midnight() / MICROS_PER_SEC, 0)
        }
        DataType::Timestamp(ts) => {
            let us = ts.micros_since_epoch();
            let (y, m, d, h, min, sec, _) = split_micros(us);
            (
                y,
                m,
                d,
                h,
                min,
                sec,
                us.div_euclid(MICROS_PER_SEC),
                us.div_euclid(MICROS_PER_DAY) as i32,
            )
        }
        DataType::TimestampTz(ts) => {
            let us = ts.utc_micros();
            let (y, m, d, h, min, sec, _) = split_micros(us);
            (
                y,
                m,
                d,
                h,
                min,
                sec,
                us.div_euclid(MICROS_PER_SEC),
                us.div_euclid(MICROS_PER_DAY) as i32,
            )
        }
        other => {
            return Err(OxidbError::Type(format!("EXTRACT unsupported for {}", other.type_name())));
        }
    };
    let val = match field.as_str() {
        "YEAR" => i64::from(y),
        "MONTH" => i64::from(m),
        "DAY" => i64::from(d),
        "HOUR" => i64::from(h),
        "MINUTE" => i64::from(min),
        "SECOND" => i64::from(sec),
        "DOW" => (i64::from(days) + 4).rem_euclid(7),
        "EPOCH" => epoch,
        other => {
            return Err(OxidbError::SqlParsing(format!("Unsupported EXTRACT field '{other}'")))
        }
    };
    Ok(DataType::Integer(val))
}

pub(super) fn eval_date_trunc(args: Vec<DataType>) -> Result<DataType, OxidbError> {
    if args.len() != 2 {
        return Err(OxidbError::SqlParsing("DATE_TRUNC expects 2 arguments".into()));
    }
    if matches!(args[0], DataType::Null) || matches!(args[1], DataType::Null) {
        return Ok(DataType::Null);
    }
    let unit = format_data_type_text(&args[0]).to_ascii_lowercase();
    let (y, m, d, h, min, sec, tz) = match &args[1] {
        DataType::Date(dt) => {
            let (y, m, d) = civil_from_days(dt.days_since_epoch());
            (y, m, d, 0, 0, 0, false)
        }
        DataType::Timestamp(ts) => {
            let (y, m, d, h, min, sec, _) = split_micros(ts.micros_since_epoch());
            (y, m, d, h, min, sec, false)
        }
        DataType::TimestampTz(ts) => {
            let (y, m, d, h, min, sec, _) = split_micros(ts.utc_micros());
            (y, m, d, h, min, sec, true)
        }
        other => {
            return Err(OxidbError::Type(format!(
                "DATE_TRUNC unsupported for {}",
                other.type_name()
            )));
        }
    };
    let (ty, tm, td, th, tmin, tsec) = match unit.as_str() {
        "year" => (y, 1, 1, 0, 0, 0),
        "month" => (y, m, 1, 0, 0, 0),
        "day" => (y, m, d, 0, 0, 0),
        "hour" => (y, m, d, h, 0, 0),
        "minute" => (y, m, d, h, min, 0),
        "second" => (y, m, d, h, min, sec),
        other => {
            return Err(OxidbError::SqlParsing(format!("Unsupported DATE_TRUNC unit '{other}'")))
        }
    };
    if tz {
        let text = format!("{ty:04}-{tm:02}-{td:02}T{th:02}:{tmin:02}:{tsec:02}Z");
        SqlTimestampTz::parse(&text).map(DataType::TimestampTz).map_err(OxidbError::Execution)
    } else if matches!(args[1], DataType::Date(_)) {
        SqlDate::parse(&format_date(ty, tm, td)).map(DataType::Date).map_err(OxidbError::Execution)
    } else {
        let text = format!("{ty:04}-{tm:02}-{td:02}T{th:02}:{tmin:02}:{tsec:02}");
        SqlTimestamp::parse(&text).map(DataType::Timestamp).map_err(OxidbError::Execution)
    }
}

pub(super) fn eval_ext_binop(
    op: super::ast::BinOp,
    l: &DataType,
    r: &DataType,
) -> Result<DataType, OxidbError> {
    use super::ast::BinOp;
    match op {
        BinOp::JsonArrow => eval_json_arrow(l, r),
        BinOp::JsonArrowText => eval_json_arrow_text(l, r),
        BinOp::JsonContains => eval_json_contains(l, r),
        BinOp::RegexMatch | BinOp::RegexNotMatch | BinOp::RegexIMatch | BinOp::RegexNotIMatch => {
            if matches!(l, DataType::Null) || matches!(r, DataType::Null) {
                return Ok(DataType::Null);
            }
            let (DataType::String(s), DataType::String(p)) = (l, r) else {
                return Err(OxidbError::Type("Regex operands must be text or NULL".into()));
            };
            let ci = matches!(op, BinOp::RegexIMatch | BinOp::RegexNotIMatch);
            let neg = matches!(op, BinOp::RegexNotMatch | BinOp::RegexNotIMatch);
            let matched = super::regex::regex_match(s, p, ci)?;
            Ok(DataType::Boolean(if neg { !matched } else { matched }))
        }
        _ => Err(OxidbError::Internal("Unexpected extended binary operator".into())),
    }
}
