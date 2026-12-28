//! Streaming JSONL row decoding and batched v4 ingestion for vendor import v2.

use super::manifest::{
    reject, LogicalTypeV2, PreparedManifestV2, PreparedTableV2, MAX_BATCH_ROWS_V2,
    MAX_PROJECTION_BYTES_V2,
};
use crate::api::connection::Connection;
use crate::api::types::QueryResult;
use crate::core::common::types::{
    Decimal, DecimalType, SqlDate, SqlInterval, SqlTime, SqlTimestamp, SqlTimestampTz, Value,
};
use crate::core::common::{hex, OxidbError};
use crate::core::query::executor::constraints::{
    exec_create_table, insert_batch_with_constraints, write_seq,
};
use crate::core::types::{DataType, JsonValue, OrderedFloat};
use serde_json::Value as Json;
use std::io::BufRead;

fn decode_bytes(text: &str) -> Result<Vec<u8>, OxidbError> {
    let trimmed = text.trim();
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
            trimmed
        };
    if hex_body.len() % 2 != 0 {
        return Err(reject(format!("Invalid odd-length hex bytes '{text}'")));
    }
    hex::decode(hex_body).map_err(|_| reject(format!("Invalid hex bytes '{text}'")))
}

fn decode_json_cell(
    value: Json,
    kind: LogicalTypeV2,
    table: &str,
    column: &str,
) -> Result<DataType, OxidbError> {
    if value.is_null() {
        return Ok(DataType::Null);
    }
    let bad = |msg: &str| reject(format!("Invalid value for {table}.{column}: {msg}"));
    match kind {
        LogicalTypeV2::Int64 => {
            value.as_i64().map(DataType::Integer).ok_or_else(|| bad("expected int64"))
        }
        LogicalTypeV2::Float64 => {
            let f = value.as_f64().ok_or_else(|| bad("expected finite float64"))?;
            if !f.is_finite() {
                return Err(bad("non-finite float64 is not allowed"));
            }
            Ok(DataType::Float(OrderedFloat(f)))
        }
        LogicalTypeV2::Boolean => {
            value.as_bool().map(DataType::Boolean).ok_or_else(|| bad("expected boolean"))
        }
        LogicalTypeV2::Utf8 => value
            .as_str()
            .map(|s| DataType::String(s.to_owned()))
            .ok_or_else(|| bad("expected string")),
        LogicalTypeV2::Varchar { max_len } => {
            let s = value.as_str().ok_or_else(|| bad("expected varchar string"))?;
            if s.chars().count() > max_len as usize {
                return Err(bad(&format!("length exceeds VARCHAR({max_len})")));
            }
            Ok(DataType::String(s.to_owned()))
        }
        LogicalTypeV2::Decimal { precision, scale } => {
            let s = value.as_str().ok_or_else(|| bad("expected canonical decimal string"))?;
            let spec = DecimalType::new(precision, scale).map_err(|e| reject(e.to_string()))?;
            let dec = spec.parse_exact(s).map_err(|e| bad(&e.to_string()))?;
            if dec.to_string() != s {
                return Err(bad("noncanonical exact decimal string"));
            }
            Ok(DataType::Decimal(dec))
        }
        LogicalTypeV2::Numeric => {
            let s = value.as_str().ok_or_else(|| bad("expected numeric string"))?;
            Decimal::parse_literal(s).map(DataType::Decimal).map_err(|e| bad(&e.to_string()))
        }
        LogicalTypeV2::Bytes => {
            let s = value.as_str().ok_or_else(|| bad("expected hex bytes string"))?;
            decode_bytes(s).map(DataType::RawBytes)
        }
        LogicalTypeV2::Date => {
            let s = value.as_str().ok_or_else(|| bad("expected ISO date string"))?;
            SqlDate::parse(s).map(DataType::Date).map_err(|e| bad(&e))
        }
        LogicalTypeV2::Time => {
            let s = value.as_str().ok_or_else(|| bad("expected ISO time string"))?;
            SqlTime::parse(s).map(DataType::Time).map_err(|e| bad(&e))
        }
        LogicalTypeV2::Timestamp => {
            let s = value.as_str().ok_or_else(|| bad("expected ISO timestamp string"))?;
            SqlTimestamp::parse(s).map(DataType::Timestamp).map_err(|e| bad(&e))
        }
        LogicalTypeV2::TimestampTz => {
            let s = value.as_str().ok_or_else(|| bad("expected ISO timestamptz string"))?;
            SqlTimestampTz::parse(s).map(DataType::TimestampTz).map_err(|e| bad(&e))
        }
        LogicalTypeV2::Interval => {
            let s = value.as_str().ok_or_else(|| bad("expected interval string"))?;
            SqlInterval::parse(s).map(DataType::Interval).map_err(|e| bad(&e))
        }
        LogicalTypeV2::Uuid => {
            let s = value.as_str().ok_or_else(|| bad("expected UUID string"))?;
            uuid::Uuid::parse_str(s.trim())
                .map(|u| DataType::Uuid(*u.as_bytes()))
                .map_err(|e| bad(&e.to_string()))
        }
        LogicalTypeV2::Json | LogicalTypeV2::Jsonb => Ok(DataType::JsonBlob(JsonValue(value))),
    }
}

fn decode_row_object(
    line: &str,
    table: &PreparedTableV2,
) -> Result<(Vec<String>, Vec<DataType>), OxidbError> {
    let parsed: Json = serde_json::from_str(line).map_err(OxidbError::Json)?;
    let Json::Object(map) = parsed else {
        return Err(reject(format!("Each JSONL row for '{}' must be an object", table.table_name)));
    };
    let mut col_names = Vec::with_capacity(map.len());
    let mut values = Vec::with_capacity(map.len());
    for (key, value) in map {
        let Some(&kind) = table.logical_types.get(&key) else {
            return Err(reject(format!(
                "Unknown column '{key}' in row for '{}'",
                table.table_name
            )));
        };
        let dt = decode_json_cell(value, kind, &table.table_name, &key)?;
        col_names.push(key);
        values.push(dt);
    }
    Ok((col_names, values))
}

fn flush_batch(
    db: &mut Connection,
    table: &PreparedTableV2,
    rows: Vec<(Vec<String>, Vec<DataType>)>,
) -> Result<(), OxidbError> {
    if rows.is_empty() {
        return Ok(());
    }
    let schema = db
        .executor
        .get_table_schema(&table.table_name)?
        .ok_or_else(|| OxidbError::TableNotFound(table.table_name.clone()))?;
    db.execute("BEGIN")?;
    let outcome = (|| -> Result<(), OxidbError> {
        for (cols, vals) in rows {
            insert_batch_with_constraints(
                &mut db.executor,
                &table.table_name,
                &schema,
                Some(&cols),
                vec![vals],
                true,
            )?;
        }
        Ok(())
    })();
    if let Err(err) = outcome {
        let _ = db.execute("ROLLBACK");
        return Err(err);
    }
    db.execute("COMMIT")?;
    Ok(())
}

pub(super) fn create_all_tables(
    db: &mut Connection,
    manifest: &PreparedManifestV2,
) -> Result<(), OxidbError> {
    db.execute("BEGIN")?;
    let outcome = (|| -> Result<(), OxidbError> {
        for table in &manifest.tables {
            exec_create_table(
                &mut db.executor,
                table.table_name.clone(),
                false,
                table.columns.clone(),
                table.constraints.clone(),
            )?;
        }
        Ok(())
    })();
    if let Err(err) = outcome {
        let _ = db.execute("ROLLBACK");
        return Err(err);
    }
    db.execute("COMMIT")?;
    Ok(())
}

pub(super) fn stream_table_rows(
    db: &mut Connection,
    table: &PreparedTableV2,
    reader: &mut dyn BufRead,
) -> Result<usize, OxidbError> {
    let mut line = String::new();
    let mut total_bytes = 0usize;
    let mut total_rows = 0usize;
    let mut batch = Vec::with_capacity(MAX_BATCH_ROWS_V2);

    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes
            .checked_add(read)
            .ok_or_else(|| reject("Projection byte count overflow"))?;
        if total_bytes > MAX_PROJECTION_BYTES_V2 {
            return Err(reject(format!(
                "Projection for '{}' exceeds MAX_PROJECTION_BYTES_V2",
                table.table_name
            )));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if total_rows >= table.row_count {
            return Err(reject(format!(
                "Projection for '{}' has more rows than declared ({})",
                table.table_name, table.row_count
            )));
        }
        let row = decode_row_object(trimmed, table)?;
        batch.push(row);
        total_rows += 1;
        if batch.len() >= MAX_BATCH_ROWS_V2 {
            let chunk = std::mem::take(&mut batch);
            flush_batch(db, table, chunk)?;
        }
    }
    if total_rows != table.row_count {
        return Err(reject(format!(
            "Projection for '{}' has {total_rows} rows, expected {}",
            table.table_name, table.row_count
        )));
    }
    flush_batch(db, table, batch)?;
    Ok(total_rows)
}

pub(super) fn restore_sequences(
    db: &mut Connection,
    manifest: &PreparedManifestV2,
) -> Result<(), OxidbError> {
    if manifest.sequences.is_empty() {
        return Ok(());
    }
    db.execute("BEGIN")?;
    let outcome = (|| -> Result<(), OxidbError> {
        for seq in &manifest.sequences {
            write_seq(&mut db.executor, &seq.table, &seq.column, seq.current_value)?;
        }
        Ok(())
    })();
    if let Err(err) = outcome {
        let _ = db.execute("ROLLBACK");
        return Err(err);
    }
    db.execute("COMMIT")?;
    Ok(())
}

pub(super) fn verify_reopened(
    profile_dir: &std::path::Path,
    manifest: &PreparedManifestV2,
) -> Result<(), OxidbError> {
    let mut reopened = Connection::open_sql_transactional(profile_dir)?;
    for table in &manifest.tables {
        if reopened.executor.get_table_schema(&table.table_name)?.is_none() {
            return Err(OxidbError::Storage(format!(
                "Reopened v4 profile missing table '{}'",
                table.table_name
            )));
        }
        let sql = format!("SELECT COUNT(*) FROM {}", table.table_name);
        let count = match reopened.query(&sql)? {
            QueryResult::Data(ds) => match ds.rows.first().and_then(|r| r.values.first()) {
                Some(Value::Integer(n)) if *n >= 0 => *n as usize,
                _ => {
                    return Err(OxidbError::Storage(format!(
                        "Invalid row count returned for '{}'",
                        table.table_name
                    )));
                }
            },
            _ => {
                return Err(OxidbError::Storage(format!(
                    "Expected dataset counting rows in '{}'",
                    table.table_name
                )));
            }
        };
        if count != table.row_count {
            return Err(OxidbError::Storage(format!(
                "Reopened row count mismatch for '{}': got {count}, expected {}",
                table.table_name, table.row_count
            )));
        }
    }
    drop(reopened);
    Ok(())
}
