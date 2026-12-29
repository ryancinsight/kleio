use crate::core::common::types::ColumnType;
use crate::core::common::OxidbError;
use crate::core::types::{DataType, Schema};
use serde::Deserialize;
use serde_with::{
    base64::Base64, base64::Standard, formats::Padded, serde_as, MapPreventDuplicates, Same,
};
use std::collections::{BTreeMap, HashMap, HashSet};

#[serde_as]
#[derive(Deserialize)]
struct StrictProfileMap(
    #[serde_as(as = "MapPreventDuplicates<Base64<Standard, Padded>, Same>")]
    HashMap<Vec<u8>, DataType>,
);

#[derive(Deserialize)]
enum StrictProfileRow {
    Map(StrictProfileMap),
}
pub(crate) fn validate_profile_schema_mode(
    name: &str,
    columns: &[crate::core::types::schema::ColumnDef],
    allow_decimal: bool,
) -> Result<(), OxidbError> {
    validate_profile_schema_flags(name, columns, allow_decimal, false)
}

pub(crate) fn validate_profile_schema_flags(
    name: &str,
    columns: &[crate::core::types::schema::ColumnDef],
    allow_decimal: bool,
    allow_parity: bool,
) -> Result<(), OxidbError> {
    let identifier = |name: &str| {
        !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric())
            && name.as_bytes()[0].is_ascii_alphabetic()
    };
    let type_allowed = |kind: &ColumnType| {
        matches!(kind, ColumnType::Integer | ColumnType::Text)
            || (allow_decimal && matches!(kind, ColumnType::Decimal(_)))
            || (allow_parity
                && matches!(
                    kind,
                    ColumnType::Varchar(_)
                        | ColumnType::Boolean
                        | ColumnType::Float
                        | ColumnType::Blob
                        | ColumnType::Date
                        | ColumnType::Time
                        | ColumnType::Timestamp
                        | ColumnType::TimestampTz
                        | ColumnType::Interval
                        | ColumnType::Uuid
                        | ColumnType::Json
                        | ColumnType::Jsonb
                        | ColumnType::Numeric
                ))
    };
    let mut names = HashSet::new();
    let qualified =
        allow_parity && name.split_once('.').is_some_and(|(a, b)| identifier(a) && identifier(b));
    if !identifier(name) && !qualified {
        return Err(OxidbError::NotImplemented {
            feature: "Leased profile requires simple alphanumeric identifiers".into(),
        });
    }
    if allow_parity {
        let mut seen = HashSet::new();
        let bad = columns.iter().any(|col| {
            !identifier(&col.name)
                || !seen.insert(col.name.to_ascii_lowercase())
                || !type_allowed(&col.data_type)
        });
        if bad || columns.is_empty() {
            return Err(OxidbError::NotImplemented {
                feature: "SQL parity profile requires valid column names and types".into(),
            });
        }
        return Ok(());
    }
    if columns.iter().filter(|col| col.is_primary_key).count() != 1
        || columns.iter().any(|col| {
            !identifier(&col.name)
                || (col.is_primary_key
                    && !super::utils::unambiguous_legacy_namespace(name, &col.name))
                || !names.insert(&col.name)
                || col.is_auto_increment
                || col.default_expr.is_some()
                || col.check_expr.is_some()
                || col.sequence.is_some()
                || (col.is_unique && !col.is_primary_key)
                || (col.is_primary_key
                    && (col.data_type != ColumnType::Integer || col.is_nullable || !col.is_unique))
                || !type_allowed(&col.data_type)
        })
    {
        return Err(OxidbError::NotImplemented { feature: "Leased profile requires one nonnullable integer primary key and simple alphanumeric identifiers; integer/text payloads (DECIMAL only in the explicitly versioned profile)".into() });
    }
    Ok(())
}

pub(crate) fn profile_value_matches(kind: &ColumnType, value: &DataType) -> bool {
    if let (ColumnType::Decimal(spec), DataType::Decimal(value)) = (kind, value) {
        return spec.validate(*value).is_ok();
    }
    super::parity_types::canonical_parity_value_matches(kind, value)
}

pub(crate) fn profile_column_value_matches(
    column: &crate::core::types::schema::ColumnDef,
    value: &DataType,
) -> bool {
    (column.is_nullable || *value != DataType::Null)
        && profile_value_matches(&column.data_type, value)
}

pub(crate) fn collect_profile_schemas(
    rows: &[(Vec<u8>, Vec<u8>)],
) -> Result<BTreeMap<String, Schema>, OxidbError> {
    collect_profile_schemas_mode(rows, false)
}
pub(crate) fn collect_profile_schemas_mode(
    rows: &[(Vec<u8>, Vec<u8>)],
    allow_decimal: bool,
) -> Result<BTreeMap<String, Schema>, OxidbError> {
    collect_profile_schemas_iter(
        rows.iter().map(|(key, bytes)| (key.as_slice(), bytes.as_slice())),
        allow_decimal,
    )
}

pub(crate) fn collect_profile_schemas_iter<'a>(
    rows: impl Iterator<Item = (&'a [u8], &'a [u8])>,
    allow_decimal: bool,
) -> Result<BTreeMap<String, Schema>, OxidbError> {
    collect_profile_schemas_flags(rows, allow_decimal, false)
}

pub(crate) fn collect_profile_schemas_flags<'a>(
    rows: impl Iterator<Item = (&'a [u8], &'a [u8])>,
    allow_decimal: bool,
    allow_parity: bool,
) -> Result<BTreeMap<String, Schema>, OxidbError> {
    let mut schemas = BTreeMap::new();
    for (key, bytes) in rows {
        if let Some(table) = key.strip_prefix(b"schema:") {
            let name = std::str::from_utf8(table)
                .map_err(|_| OxidbError::Storage("invalid schema key".into()))?;
            let schema: Schema = serde_json::from_slice(bytes).map_err(OxidbError::Json)?;
            // Do not silently ignore constraints or schema fields from a
            // format outside the qualified profile. Struct decoding already
            // rejects duplicate known fields; normalized JSON checks unknown ones.
            if serde_json::from_slice::<serde_json::Value>(bytes)? != serde_json::to_value(&schema)?
                || (!allow_parity && !schema.constraints.is_empty())
            {
                return Err(OxidbError::Storage(
                    "Unknown schema metadata in reviewed profile".into(),
                ));
            }
            validate_profile_schema_flags(name, &schema.columns, allow_decimal, allow_parity)?;
            if schemas.insert(name.to_owned(), schema).is_some() {
                return Err(OxidbError::Storage("duplicate schema key".into()));
            }
        }
    }
    Ok(schemas)
}

/// Decode one canonical profile row. The returned values follow schema order;
/// only a single row is materialized at a time by index reconstruction.
pub(crate) fn decode_profile_row<'a>(
    key: &'a [u8],
    bytes: &[u8],
    schemas: &BTreeMap<String, Schema>,
) -> Result<(&'a str, i64, Vec<DataType>), OxidbError> {
    let encoded =
        std::str::from_utf8(key).map_err(|_| OxidbError::Storage("invalid row locator".into()))?;
    let (table, _) = encoded
        .split_once("_pk_")
        .ok_or_else(|| OxidbError::Storage("invalid row locator".into()))?;
    let schema =
        schemas.get(table).ok_or_else(|| OxidbError::Storage("unowned row locator".into()))?;
    let (pk, values) = decode_profile_row_for_schema(key, bytes, table, schema)?;
    Ok((table, pk, values))
}

/// Decode and verify a canonical row when its owning schema is already known.
/// The same locator/type validation is used by reconstruction and point reads.
pub(crate) fn decode_profile_row_for_schema(
    key: &[u8],
    bytes: &[u8],
    table: &str,
    schema: &Schema,
) -> Result<(i64, Vec<DataType>), OxidbError> {
    let primary = schema
        .columns
        .iter()
        .find(|col| col.is_primary_key)
        .ok_or_else(|| OxidbError::Storage("missing primary key schema".into()))?;
    let StrictProfileRow::Map(StrictProfileMap(mut fields)) =
        serde_json::from_slice(bytes).map_err(OxidbError::Json)?;
    let Some(value @ DataType::Integer(pk)) = fields.get(primary.name.as_bytes()) else {
        return Err(OxidbError::Storage("missing typed integer primary key".into()));
    };
    let pk = *pk;
    if super::utils::legacy_sql_primary_key(table, &primary.name, value) != key {
        return Err(OxidbError::Storage("row locator disagrees with canonical primary key".into()));
    }
    let mut values = Vec::with_capacity(schema.columns.len());
    for column in &schema.columns {
        let value = fields.remove(column.name.as_bytes()).unwrap_or(DataType::Null);
        if !profile_column_value_matches(column, &value) {
            return Err(OxidbError::Storage(
                "row contains a value outside its declared schema".into(),
            ));
        }
        values.push(value);
    }
    if !fields.is_empty() {
        return Err(OxidbError::Storage("row contains unknown columns".into()));
    }
    Ok((pk, values))
}
