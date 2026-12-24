//! Bounded, reviewed vendor logical projection import. No source SQL executes.
use super::migration::{import_reviewed_tables, ReviewedTable};
use super::Connection;
use crate::core::common::types::{ColumnType, DecimalType};
use crate::core::common::OxidbError;
use crate::core::query::executor::profile_rows::validate_profile_schema_mode;
use crate::core::types::{schema::ColumnDef, DataType, Schema};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_PROJECTION_BYTES: usize = 16 * 1024 * 1024;
const MAX_ROWS: usize = 10_000;
const MAX_COLUMNS: usize = 32;
const MAX_TEXT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Vendor {
    Postgresql,
    Mariadb,
}
impl Vendor {
    const fn name(self) -> &'static str {
        match self {
            Self::Postgresql => "postgresql",
            Self::Mariadb => "mariadb",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    engine: Vendor,
    version: String,
    namespace: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InventoryObject {
    kind: String,
    name: String,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum LogicalType {
    Int64,
    Decimal { precision: u8, scale: u8 },
    Utf8,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Column {
    name: String,
    #[serde(rename = "type")]
    kind: LogicalType,
    nullable: bool,
    primary_key: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format_version: u8,
    source: Source,
    inventory: Vec<InventoryObject>,
    table: String,
    columns: Vec<Column>,
    row_count: usize,
}

/// Verified destination and caller-supplied reviewed source provenance.
/// The original engine and inventory are not independently interrogated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorMigrationReceipt {
    pub profile_directory: PathBuf,
    pub table: String,
    pub rows: usize,
    pub source_engine: String,
    pub source_version: String,
    pub source_namespace: String,
    pub format_version: u8,
}

fn reject(message: impl Into<String>) -> OxidbError {
    OxidbError::InvalidInput { message: message.into() }
}

fn decode_text(text: &str) -> Result<String, OxidbError> {
    let hex = text.strip_prefix('T').ok_or_else(|| reject("Expected tagged UTF8 text"))?.as_bytes();
    if hex.len() % 2 != 0 || hex.len() / 2 > MAX_TEXT_BYTES {
        return Err(reject("Invalid or oversized UTF8 hex field"));
    }
    let digit = |byte| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    };
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_chunks::<2>().0 {
        let a = digit(pair[0]).ok_or_else(|| reject("Expected uppercase hexadecimal text"))?;
        let b = digit(pair[1]).ok_or_else(|| reject("Expected uppercase hexadecimal text"))?;
        bytes.push((a << 4) | b);
    }
    String::from_utf8(bytes).map_err(|_| reject("Invalid UTF8 projection text"))
}

fn decode_cell(text: &str, column: &ColumnDef) -> Result<DataType, OxidbError> {
    if text == "N" {
        return if column.is_nullable {
            Ok(DataType::Null)
        } else {
            Err(reject("NULL violates declared column"))
        };
    }
    match column.data_type {
        ColumnType::Integer => {
            let value =
                text.parse::<i64>().map_err(|_| reject("Invalid signed int64 projection"))?;
            if value.to_string() != text {
                return Err(reject("Noncanonical signed int64 projection"));
            }
            Ok(DataType::Integer(value))
        }
        ColumnType::Decimal(spec) => {
            let value = spec.parse_exact(text).map_err(|error| reject(error.to_string()))?;
            if value.to_string() != text {
                return Err(reject("Noncanonical exact Decimal projection"));
            }
            Ok(DataType::Decimal(value))
        }
        ColumnType::Text => decode_text(text).map(DataType::String),
        _ => Err(reject("Unsupported logical projection type")),
    }
}

fn prepare(
    manifest_bytes: &[u8],
    projection: &[u8],
) -> Result<(Manifest, BTreeMap<String, ReviewedTable>), OxidbError> {
    if manifest_bytes.len() > MAX_MANIFEST_BYTES || projection.len() > MAX_PROJECTION_BYTES {
        return Err(reject("Logical projection input exceeds bounded byte limit"));
    }
    let manifest: Manifest = serde_json::from_slice(manifest_bytes).map_err(OxidbError::Json)?;
    if manifest.format_version != 1
        || manifest.row_count > MAX_ROWS
        || manifest.columns.is_empty()
        || manifest.columns.len() > MAX_COLUMNS
    {
        return Err(reject("Unsupported logical projection version or dimensions"));
    }
    if manifest.source.version.is_empty()
        || manifest.source.version.len() > 128
        || manifest.source.namespace.is_empty()
        || manifest.source.namespace.len() > 128
        || manifest.source.version.chars().any(char::is_control)
        || manifest.source.namespace.chars().any(char::is_control)
    {
        return Err(reject("Source provenance fields missing or oversized"));
    }
    for object in &manifest.inventory {
        if object.kind != "table" {
            let code = match object.kind.as_str() {
                "trigger" => "unsupported_object.trigger",
                "event" => "unsupported_object.event",
                _ => "unsupported_object.other",
            };
            return Err(OxidbError::NotImplemented { feature: code.into() });
        }
    }
    if manifest.inventory.len() != 1 || manifest.inventory[0].name != manifest.table {
        return Err(reject("Logical v1 requires exactly one reviewed table inventory entry matching the target identifier"));
    }
    let columns = manifest
        .columns
        .iter()
        .map(|column| {
            let kind = match column.kind {
                LogicalType::Int64 => ColumnType::Integer,
                LogicalType::Decimal { precision, scale } => ColumnType::Decimal(
                    DecimalType::new(precision, scale)
                        .map_err(|error| reject(error.to_string()))?,
                ),
                LogicalType::Utf8 => ColumnType::Text,
            };
            Ok(ColumnDef::with_constraints(
                column.name.clone(),
                kind,
                column.nullable,
                column.primary_key,
                column.primary_key,
                false,
            ))
        })
        .collect::<Result<Vec<_>, OxidbError>>()?;
    validate_profile_schema_mode(&manifest.table, &columns, true)?;
    let primary = columns
        .iter()
        .position(|column| column.is_primary_key)
        .ok_or_else(|| reject("Missing primary key declaration"))?;
    let mut rows = BTreeMap::new();
    let projection =
        std::str::from_utf8(projection).map_err(|_| reject("Projection must be UTF8"))?;
    for line in projection.lines() {
        if rows.len() >= manifest.row_count {
            return Err(reject("Projection has more rows than declared"));
        }
        let mut fields = line.split('\t');
        let mut values = Vec::with_capacity(columns.len());
        for column in &columns {
            let text =
                fields.next().ok_or_else(|| reject("Projection row lacks declared columns"))?;
            values.push(decode_cell(text, column)?);
        }
        if fields.next().is_some() {
            return Err(reject("Projection row has excess columns"));
        }
        let DataType::Integer(pk) = values[primary] else {
            return Err(reject("Projection primary key must be signed int64"));
        };
        if rows.insert(pk, values).is_some() {
            return Err(reject("Duplicate projected primary key"));
        }
    }
    if rows.len() != manifest.row_count {
        return Err(reject("Projection row count differs from reviewed declaration"));
    }
    let mut tables = BTreeMap::new();
    tables.insert(manifest.table.clone(), ReviewedTable { schema: Schema::new(columns), rows });
    Ok((manifest, tables))
}

fn read_bounded(path: &Path, max: usize) -> Result<Vec<u8>, OxidbError> {
    use std::io::Read;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(reject("Logical projection input must be a regular reviewed file"));
    }
    let file = std::fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(reject("Logical projection input is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(reject("Logical projection input exceeds bounded byte limit"));
    }
    Ok(bytes)
}

impl Connection {
    /// Bounded file-oriented equivalent of migrate_vendor_logical_v1.
    /// Files are caller-reviewed immutable inputs; only the captured bytes
    /// are imported, never executed or written back.
    pub fn migrate_vendor_logical_files_v1(
        manifest_path: impl AsRef<Path>,
        projection_path: impl AsRef<Path>,
        destination_root: impl AsRef<Path>,
    ) -> Result<VendorMigrationReceipt, OxidbError> {
        let manifest = read_bounded(manifest_path.as_ref(), MAX_MANIFEST_BYTES)?;
        let projection = read_bounded(projection_path.as_ref(), MAX_PROJECTION_BYTES)?;
        Self::migrate_vendor_logical_v1(&manifest, &projection, destination_root)
    }
    /// Import a reviewed version-1 vendor logical projection and inventory
    /// into a new explicit Decimal v2 profile. All data and declarations
    /// are validated before creating an absent destination root. No dump SQL,
    /// server connection, physical file interpretation or schema inference.
    pub fn migrate_vendor_logical_v1(
        manifest: &[u8],
        projection: &[u8],
        destination_root: impl AsRef<Path>,
    ) -> Result<VendorMigrationReceipt, OxidbError> {
        let (manifest, tables) = prepare(manifest, projection)?;
        let receipt = import_reviewed_tables(&tables, destination_root.as_ref(), true)?;
        Ok(VendorMigrationReceipt {
            profile_directory: receipt.profile_directory,
            table: manifest.table,
            rows: receipt.rows,
            source_engine: manifest.source.engine.name().into(),
            source_version: manifest.source.version,
            source_namespace: manifest.source.namespace,
            format_version: manifest.format_version,
        })
    }
}

#[cfg(test)]
mod tests;
