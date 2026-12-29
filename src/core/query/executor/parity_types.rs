//! Strict type validation and canonical coercion for expanded PG/MariaDB types
//! across leased `v4` and legacy `INSERT`/`UPDATE` paths.

use crate::core::common::types::{
    ColumnType, Decimal, SqlDate, SqlInterval, SqlTime, SqlTimestamp, SqlTimestampTz,
};
use crate::core::common::{hex, OxidbError};
use crate::core::types::{DataType, JsonValue, OrderedFloat, Schema};

fn decode_hex_blob(text: &str) -> Result<Vec<u8>, OxidbError> {
    let trimmed = text.trim();
    // Accept both SQL-standard hex strings and the escaped prefix emitted
    // by clients configured for backslash escapes.
    let trimmed = trimmed.strip_prefix(r"\\x").map_or(trimmed, |_| &trimmed[1..]);
    let hex_body =
        if let Some(rest) = trimmed.strip_prefix("\\x").or_else(|| trimmed.strip_prefix("\\X")) {
            rest
        } else if let Some(rest) = trimmed
            .strip_prefix("X'")
            .or_else(|| trimmed.strip_prefix("x'"))
            .and_then(|s| s.strip_suffix('\''))
        {
            rest
        } else {
            return Err(OxidbError::ConstraintViolation(format!(
                "Invalid BYTEA/BLOB literal '{text}'; expected hex bytes"
            )));
        };
    if hex_body.len() % 2 != 0 {
        return Err(OxidbError::ConstraintViolation(
            "Hex BYTEA/BLOB literal must have even length".into(),
        ));
    }
    hex::decode(hex_body)
        .map_err(|_| OxidbError::ConstraintViolation(format!("Invalid hex bytes in '{text}'")))
}

/// Coerce and strictly validate `value` against `expected` column type.
/// Allows standard SQL numeric widening (`Integer -> Float`, `Integer -> Numeric`)
/// and canonical string parsing for temporal, UUID, JSON/JSONB, and hex BLOB inputs.
pub(crate) fn coerce_and_validate(
    expected: &ColumnType,
    value: DataType,
    table: &str,
    column: &str,
) -> Result<DataType, OxidbError> {
    if matches!(value, DataType::Null) {
        return Ok(DataType::Null);
    }
    let mismatch = |msg: String| {
        OxidbError::ConstraintViolation(format!("Type error for {table}.{column}: {msg}"))
    };
    match (expected, value) {
        (ColumnType::Integer, DataType::Integer(i)) => Ok(DataType::Integer(i)),
        (ColumnType::Float, DataType::Float(f)) => Ok(DataType::Float(f)),
        (ColumnType::Float, DataType::Integer(i)) => Ok(DataType::Float(OrderedFloat(i as f64))),
        (ColumnType::Float, DataType::Decimal(d)) => d
            .to_string()
            .parse::<f64>()
            .map(|f| DataType::Float(OrderedFloat(f)))
            .map_err(|e| mismatch(format!("invalid float literal '{d}': {e}"))),
        (ColumnType::Text, DataType::String(s)) => Ok(DataType::String(s)),
        (ColumnType::Varchar(max_chars), DataType::String(s)) => {
            let count = s.chars().count();
            if count > *max_chars as usize {
                return Err(mismatch(format!("value length {count} exceeds VARCHAR({max_chars})")));
            }
            Ok(DataType::String(s))
        }
        (ColumnType::Boolean, DataType::Boolean(b)) => Ok(DataType::Boolean(b)),
        (ColumnType::Blob, DataType::RawBytes(bytes)) => Ok(DataType::RawBytes(bytes)),
        (ColumnType::Blob, DataType::String(text)) => {
            decode_hex_blob(&text).map(DataType::RawBytes)
        }
        // The unified expression parser preserves literal scale. Normalize
        // exactly at assignment, just as the deferred SQL binder does.
        (ColumnType::Decimal(spec), DataType::Decimal(d)) => {
            spec.rescale_exact(d).map(DataType::Decimal).map_err(|e| mismatch(e.to_string()))
        }
        (ColumnType::Decimal(spec), DataType::Integer(i)) => {
            Decimal::from_coefficient(i128::from(i), 0)
                .and_then(|d| spec.rescale_exact(d))
                .map(DataType::Decimal)
                .map_err(|e| mismatch(e.to_string()))
        }
        (ColumnType::Numeric, DataType::Decimal(d)) => Ok(DataType::Decimal(d)),
        (ColumnType::Numeric, DataType::Integer(i)) => Decimal::from_coefficient(i128::from(i), 0)
            .map(DataType::Decimal)
            .map_err(|e| mismatch(e.to_string())),
        (ColumnType::Numeric, DataType::Float(f)) if f.0.is_finite() => {
            Decimal::parse_literal(&f.0.to_string())
                .map(DataType::Decimal)
                .map_err(|e| mismatch(e.to_string()))
        }
        (ColumnType::Date, DataType::Date(d)) => Ok(DataType::Date(d)),
        (ColumnType::Date, DataType::String(s)) => {
            SqlDate::parse(&s).map(DataType::Date).map_err(mismatch)
        }
        (ColumnType::Time, DataType::Time(t)) => Ok(DataType::Time(t)),
        (ColumnType::Time, DataType::String(s)) => {
            SqlTime::parse(&s).map(DataType::Time).map_err(mismatch)
        }
        (ColumnType::Timestamp, DataType::Timestamp(ts)) => Ok(DataType::Timestamp(ts)),
        (ColumnType::Timestamp, DataType::String(s)) => {
            SqlTimestamp::parse(&s).map(DataType::Timestamp).map_err(mismatch)
        }
        (ColumnType::TimestampTz, DataType::TimestampTz(ts)) => Ok(DataType::TimestampTz(ts)),
        (ColumnType::TimestampTz, DataType::String(s)) => {
            SqlTimestampTz::parse(&s).map(DataType::TimestampTz).map_err(mismatch)
        }
        (ColumnType::Interval, DataType::Interval(iv)) => Ok(DataType::Interval(iv)),
        (ColumnType::Interval, DataType::String(s)) => {
            SqlInterval::parse(&s).map(DataType::Interval).map_err(mismatch)
        }
        (ColumnType::Uuid, DataType::Uuid(bytes)) => Ok(DataType::Uuid(bytes)),
        (ColumnType::Uuid, DataType::String(s)) => uuid::Uuid::parse_str(s.trim())
            .map(|u| DataType::Uuid(*u.as_bytes()))
            .map_err(|e| mismatch(format!("invalid UUID '{s}': {e}"))),
        (ColumnType::Json | ColumnType::Jsonb, DataType::JsonBlob(j)) => Ok(DataType::JsonBlob(j)),
        (ColumnType::Json | ColumnType::Jsonb, DataType::String(s)) => serde_json::from_str(&s)
            .map(|val| DataType::JsonBlob(JsonValue(val)))
            .map_err(|e| mismatch(format!("invalid JSON '{s}': {e}"))),
        (ColumnType::Vector(_), DataType::Vector(v)) => Ok(DataType::Vector(v)),
        (ColumnType::Null, other) => Ok(other),
        (exp, got) => Err(mismatch(format!("expected {exp:?}, got {}", got.type_name()))),
    }
}

/// Whether `value` is already in its canonical stored representation for `kind`.
pub(crate) fn canonical_parity_value_matches(kind: &ColumnType, value: &DataType) -> bool {
    match (kind, value) {
        (_, DataType::Null) => true,
        (ColumnType::Integer, DataType::Integer(_)) => true,
        (ColumnType::Float, DataType::Float(_)) => true,
        (ColumnType::Text, DataType::String(_)) => true,
        (ColumnType::Varchar(n), DataType::String(s)) => s.chars().count() <= *n as usize,
        (ColumnType::Boolean, DataType::Boolean(_)) => true,
        (ColumnType::Blob, DataType::RawBytes(_)) => true,
        (ColumnType::Decimal(spec), DataType::Decimal(d)) => spec.validate(*d).is_ok(),
        (ColumnType::Numeric, DataType::Decimal(_)) => true,
        (ColumnType::Date, DataType::Date(_)) => true,
        (ColumnType::Time, DataType::Time(_)) => true,
        (ColumnType::Timestamp, DataType::Timestamp(_)) => true,
        (ColumnType::TimestampTz, DataType::TimestampTz(_)) => true,
        (ColumnType::Interval, DataType::Interval(_)) => true,
        (ColumnType::Uuid, DataType::Uuid(_)) => true,
        (ColumnType::Json | ColumnType::Jsonb, DataType::JsonBlob(_)) => true,
        (ColumnType::Vector(_), DataType::Vector(_)) => true,
        _ => false,
    }
}

/// Validate and coerce every cell of a command targeting `table` (used by `v4` and legacy).
pub(crate) fn coerce_insert_batch(
    table: &str,
    schema: &Schema,
    columns: Option<&[String]>,
    values: &mut crate::core::query::row_batch::RowBatch<DataType>,
) -> Result<(), OxidbError> {
    let col_defs: Vec<_> = match columns {
        Some(names) => names
            .iter()
            .map(|name| {
                schema.columns.iter().find(|c| c.name == *name).ok_or_else(|| {
                    OxidbError::ConstraintViolation(format!("Unknown column '{name}' in {table}"))
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
        None => schema.columns.iter().collect(),
    };
    for row in values.iter_mut() {
        if row.len() != col_defs.len() {
            return Err(OxidbError::ConstraintViolation(format!(
                "INSERT value count {} does not match column count {} for {table}",
                row.len(),
                col_defs.len()
            )));
        }
        for (cell, col) in row.iter_mut().zip(&col_defs) {
            let owned = std::mem::replace(cell, DataType::Null);
            *cell = coerce_and_validate(&col.data_type, owned, table, &col.name)?;
        }
    }
    Ok(())
}

/// Validate and coerce `UPDATE` assignments against `schema`.
pub(crate) fn coerce_update_assignments(
    table: &str,
    schema: &Schema,
    assignments: &mut [crate::core::query::commands::SqlAssignment],
) -> Result<(), OxidbError> {
    for assignment in assignments {
        let col = schema.columns.iter().find(|c| c.name == assignment.column).ok_or_else(|| {
            OxidbError::ConstraintViolation(format!(
                "Unknown column '{}' in {table}",
                assignment.column
            ))
        })?;
        let owned = std::mem::replace(&mut assignment.value, DataType::Null);
        assignment.value = coerce_and_validate(&col.data_type, owned, table, &col.name)?;
    }
    Ok(())
}

/// Validate and coerce command cells against table schemas for `v4` and legacy.
pub(crate) fn coerce_command<
    S: crate::core::storage::engine::traits::KeyValueStore<Vec<u8>, Vec<u8>>,
>(
    executor: &super::QueryExecutor<S>,
    command: &mut crate::core::query::commands::Command,
) -> Result<(), OxidbError> {
    use crate::core::query::commands::Command;
    match command {
        Command::SqlInsert { table_name, columns, values } => {
            if let Some(schema) = executor.get_table_schema(table_name)? {
                coerce_insert_batch(table_name, &schema, columns.as_deref(), values)?;
            }
        }
        Command::Update { source, assignments, .. } => {
            if let Some(schema) = executor.get_table_schema(source)? {
                coerce_update_assignments(source, &schema, assignments)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Resolve an exact numeric literal for a `ColumnType::Numeric` (bare DECIMAL/NUMERIC)
/// or `ColumnType::Decimal(spec)` column inside `bind_decimal_literals`.
pub(crate) fn bind_numeric_ast_value(
    value: &mut crate::core::query::sql::ast::AstExpressionValue,
    kind: &ColumnType,
) -> Result<(), OxidbError> {
    use crate::core::query::sql::ast::{AstExpressionValue, AstLiteralValue};
    if let (ColumnType::Numeric, AstExpressionValue::Literal(AstLiteralValue::Number(text))) =
        (kind, &*value)
    {
        let exact = Decimal::parse_literal(text)
            .map_err(|e| OxidbError::ConstraintViolation(e.to_string()))?;
        *value = AstExpressionValue::Literal(AstLiteralValue::Decimal(exact));
    }
    Ok(())
}
