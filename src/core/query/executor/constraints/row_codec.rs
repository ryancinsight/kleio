//! Canonical row locator encoding and decoding for single-column, non-integer,
//! composite-PK, and keyless parity tables.

use crate::core::common::hex;
use crate::core::common::OxidbError;
use crate::core::types::{DataType, JsonSafeMap, Schema};
use std::collections::BTreeMap;

/// Compute the deterministic KV key for a row of `table`.
pub(crate) fn encode_row_key(
    table: &str,
    schema: &Schema,
    row_map: &std::collections::HashMap<Vec<u8>, DataType>,
) -> Result<Vec<u8>, OxidbError> {
    let pk_cols = schema.primary_key_columns();
    match pk_cols.as_slice() {
        [] => Ok(format!("{table}_{}", uuid::Uuid::new_v4()).into_bytes()),
        [single] => {
            let val = row_map.get(single.as_bytes()).ok_or_else(|| {
                OxidbError::ConstraintViolation(format!("Missing PRIMARY KEY '{single}'"))
            })?;
            if matches!(val, DataType::Null) {
                return Err(OxidbError::ConstraintViolation(format!(
                    "PRIMARY KEY '{single}' cannot be NULL"
                )));
            }
            if matches!(val, DataType::Integer(_)) {
                Ok(super::super::utils::legacy_sql_primary_key(table, single, val))
            } else {
                let raw = serde_json::to_vec(val).map_err(OxidbError::Json)?;
                Ok(format!("{table}_pk_{single}_{}", hex::encode(&raw)).into_bytes())
            }
        }
        many => {
            let mut parts = Vec::with_capacity(many.len());
            for col in many {
                let val = row_map.get(col.as_bytes()).ok_or_else(|| {
                    OxidbError::ConstraintViolation(format!("Missing PRIMARY KEY column '{col}'"))
                })?;
                if matches!(val, DataType::Null) {
                    return Err(OxidbError::ConstraintViolation(format!(
                        "PRIMARY KEY column '{col}' cannot be NULL"
                    )));
                }
                parts.push(val.clone());
            }
            let raw = serde_json::to_vec(&parts).map_err(OxidbError::Json)?;
            Ok(format!("{table}_cpk_{}", hex::encode(&raw)).into_bytes())
        }
    }
}

/// Extract table name from a stored row key if it belongs to one of `schemas`.
pub(super) fn match_row_table<'a>(
    key: &'a [u8],
    schemas: &'a BTreeMap<String, Schema>,
) -> Option<&'a str> {
    let text = std::str::from_utf8(key).ok()?;
    if let Some((table, _)) = text.split_once("_cpk_") {
        return schemas.get_key_value(table).map(|(k, _)| k.as_str());
    }
    if let Some((table, _)) = text.split_once("_pk_") {
        return schemas.get_key_value(table).map(|(k, _)| k.as_str());
    }
    for table in schemas.keys() {
        let prefix = format!("{table}_");
        if let Some(rest) = text.strip_prefix(&prefix) {
            if uuid::Uuid::parse_str(rest).is_ok() {
                return Some(table.as_str());
            }
        }
    }
    None
}

/// Decode a parity row for recovery/rebuild/scanning.
pub(crate) fn decode_parity_row<'a>(
    key: &'a [u8],
    bytes: &[u8],
    schemas: &'a BTreeMap<String, Schema>,
) -> Result<Option<(&'a str, Vec<DataType>)>, OxidbError> {
    let Some(table) = match_row_table(key, schemas) else {
        return Ok(None);
    };
    let schema = &schemas[table];
    let map = decode_row_map(bytes)?;
    let mut values = Vec::with_capacity(schema.columns.len());
    for col in &schema.columns {
        values.push(map.get(col.name.as_bytes()).cloned().unwrap_or(DataType::Null));
    }
    Ok(Some((table, values)))
}

/// Decode a serialized row (`JsonSafeMap` JSON) into its raw field map.
pub(super) fn decode_row_map(
    bytes: &[u8],
) -> Result<std::collections::HashMap<Vec<u8>, DataType>, OxidbError> {
    let val = crate::core::common::serialization::deserialize_data_type(bytes)?;
    match val {
        DataType::Map(JsonSafeMap(map)) => Ok(map),
        _ => Err(OxidbError::Storage("Expected row map payload".into())),
    }
}

/// Serialize a row field map back into canonical bytes.
pub(super) fn encode_row_map(
    map: std::collections::HashMap<Vec<u8>, DataType>,
) -> Result<Vec<u8>, OxidbError> {
    crate::core::common::serialization::serialize_data_type(&DataType::Map(JsonSafeMap(map)))
}
