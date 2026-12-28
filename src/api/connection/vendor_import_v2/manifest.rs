//! Version-2 vendor logical import manifest schema and strict validation.

use crate::core::common::types::{ColumnType, DecimalType};
use crate::core::common::OxidbError;
use crate::core::query::executor::profile_rows::validate_profile_schema_flags;
use crate::core::types::constraints::{
    ForeignKeySpec, ReferentialAction, SequenceSpec, TableConstraint,
};
use crate::core::types::schema::ColumnDef;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

pub(super) const MAX_MANIFEST_BYTES_V2: usize = 1_048_576;
pub(super) const MAX_PROJECTION_BYTES_V2: usize = 128 * 1024 * 1024;
pub(super) const MAX_ROWS_V2: usize = 1_000_000;
pub(super) const MAX_COLUMNS_V2: usize = 128;
pub(super) const MAX_TABLES_V2: usize = 256;
pub(super) const MAX_SEQUENCES_V2: usize = 256;
pub(super) const MAX_BATCH_ROWS_V2: usize = 512;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum VendorEngineV2 {
    Postgresql,
    Mariadb,
}

impl VendorEngineV2 {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Postgresql => "postgresql",
            Self::Mariadb => "mariadb",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceMetaV2 {
    pub(super) engine: VendorEngineV2,
    pub(super) version: String,
    pub(super) namespace: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum LogicalTypeV2 {
    Int64,
    Decimal { precision: u8, scale: u8 },
    Numeric,
    Utf8,
    Varchar { max_len: u32 },
    Boolean,
    Float64,
    Bytes,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    Interval,
    Uuid,
    Json,
    Jsonb,
}

impl LogicalTypeV2 {
    pub(super) fn to_column_type(self) -> Result<ColumnType, OxidbError> {
        match self {
            Self::Int64 => Ok(ColumnType::Integer),
            Self::Decimal { precision, scale } => DecimalType::new(precision, scale)
                .map(ColumnType::Decimal)
                .map_err(|e| reject(e.to_string())),
            Self::Numeric => Ok(ColumnType::Numeric),
            Self::Utf8 => Ok(ColumnType::Text),
            Self::Varchar { max_len } => {
                if max_len == 0 {
                    return Err(reject("VARCHAR max_len must be positive"));
                }
                Ok(ColumnType::Varchar(max_len))
            }
            Self::Boolean => Ok(ColumnType::Boolean),
            Self::Float64 => Ok(ColumnType::Float),
            Self::Bytes => Ok(ColumnType::Blob),
            Self::Date => Ok(ColumnType::Date),
            Self::Time => Ok(ColumnType::Time),
            Self::Timestamp => Ok(ColumnType::Timestamp),
            Self::TimestampTz => Ok(ColumnType::TimestampTz),
            Self::Interval => Ok(ColumnType::Interval),
            Self::Uuid => Ok(ColumnType::Uuid),
            Self::Json => Ok(ColumnType::Json),
            Self::Jsonb => Ok(ColumnType::Jsonb),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum SequenceSpecV2 {
    Serial,
    Identity {
        #[serde(default)]
        always: bool,
    },
}

impl From<SequenceSpecV2> for SequenceSpec {
    fn from(spec: SequenceSpecV2) -> Self {
        match spec {
            SequenceSpecV2::Serial => Self::Serial,
            SequenceSpecV2::Identity { always } => Self::Identity { always },
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReferentialActionV2 {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
}

impl From<ReferentialActionV2> for ReferentialAction {
    fn from(action: ReferentialActionV2) -> Self {
        match action {
            ReferentialActionV2::NoAction => Self::NoAction,
            ReferentialActionV2::Restrict => Self::Restrict,
            ReferentialActionV2::Cascade => Self::Cascade,
            ReferentialActionV2::SetNull => Self::SetNull,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ColumnManifestV2 {
    pub(super) name: String,
    #[serde(rename = "type")]
    pub(super) logical_type: LogicalTypeV2,
    #[serde(default = "default_true")]
    pub(super) nullable: bool,
    #[serde(default)]
    pub(super) primary_key: bool,
    #[serde(default)]
    pub(super) unique: bool,
    #[serde(default)]
    pub(super) default_expr: Option<String>,
    #[serde(default)]
    pub(super) check_expr: Option<String>,
    #[serde(default)]
    pub(super) sequence: Option<SequenceSpecV2>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ForeignKeyManifestV2 {
    #[serde(default)]
    pub(super) name: Option<String>,
    pub(super) columns: Vec<String>,
    pub(super) ref_table: String,
    pub(super) ref_columns: Vec<String>,
    #[serde(default)]
    pub(super) on_delete: ReferentialActionV2,
    #[serde(default)]
    pub(super) on_update: ReferentialActionV2,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TableManifestV2 {
    pub(super) table_name: String,
    #[serde(default)]
    pub(super) projection_file: Option<String>,
    pub(super) row_count: usize,
    pub(super) columns: Vec<ColumnManifestV2>,
    #[serde(default)]
    pub(super) primary_key_columns: Vec<String>,
    #[serde(default)]
    pub(super) unique_constraints: Vec<Vec<String>>,
    #[serde(default)]
    pub(super) check_constraints: Vec<String>,
    #[serde(default)]
    pub(super) foreign_keys: Vec<ForeignKeyManifestV2>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SequenceStateV2 {
    pub(super) table: String,
    pub(super) column: String,
    pub(super) current_value: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManifestV2 {
    pub(super) format_version: u32,
    pub(super) source: SourceMetaV2,
    pub(super) tables: Vec<TableManifestV2>,
    #[serde(default)]
    pub(super) sequences: Vec<SequenceStateV2>,
}

pub(super) struct PreparedTableV2 {
    pub(super) table_name: String,
    pub(super) projection_file: Option<String>,
    pub(super) row_count: usize,
    pub(super) columns: Vec<ColumnDef>,
    pub(super) logical_types: BTreeMap<String, LogicalTypeV2>,
    pub(super) constraints: Vec<TableConstraint>,
}

pub(super) struct PreparedManifestV2 {
    pub(super) source: SourceMetaV2,
    pub(super) tables: Vec<PreparedTableV2>,
    pub(super) sequences: Vec<SequenceStateV2>,
}

pub(super) fn reject(message: impl Into<String>) -> OxidbError {
    OxidbError::InvalidInput { message: message.into() }
}

pub(super) fn validate_relative_filename(name: &str) -> Result<(), OxidbError> {
    if name.is_empty() || name.len() > 255 || name.contains('/') || name.contains('\\') {
        return Err(reject(format!("Invalid projection_file '{name}'")));
    }
    let path = Path::new(name);
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(reject(format!("projection_file must be a single relative filename: '{name}'"))),
    }
}

pub(super) fn parse_and_validate(bytes: &[u8]) -> Result<PreparedManifestV2, OxidbError> {
    if bytes.len() > MAX_MANIFEST_BYTES_V2 {
        return Err(reject("Logical v2 manifest exceeds bounded byte limit"));
    }
    let manifest: ManifestV2 = serde_json::from_slice(bytes).map_err(OxidbError::Json)?;
    if manifest.format_version != 2 {
        return Err(reject("Expected format_version == 2 for logical v2 importer"));
    }
    if manifest.source.version.is_empty()
        || manifest.source.version.len() > 128
        || manifest.source.namespace.is_empty()
        || manifest.source.namespace.len() > 128
        || manifest.source.version.chars().any(char::is_control)
        || manifest.source.namespace.chars().any(char::is_control)
    {
        return Err(reject(
            "Source provenance fields missing, oversized, or contain control chars",
        ));
    }
    if manifest.tables.is_empty() || manifest.tables.len() > MAX_TABLES_V2 {
        return Err(reject("Logical v2 manifest requires between 1 and MAX_TABLES_V2 tables"));
    }
    if manifest.sequences.len() > MAX_SEQUENCES_V2 {
        return Err(reject("Logical v2 manifest exceeds MAX_SEQUENCES_V2"));
    }

    let mut seen_tables = BTreeSet::new();
    let mut table_cols: BTreeMap<String, BTreeMap<String, bool>> = BTreeMap::new();
    let mut prepared = Vec::with_capacity(manifest.tables.len());

    for table in manifest.tables {
        if !seen_tables.insert(table.table_name.clone()) {
            return Err(reject(format!("Duplicate table '{}' in manifest", table.table_name)));
        }
        if table.row_count > MAX_ROWS_V2 {
            return Err(reject(format!("Table '{}' exceeds MAX_ROWS_V2", table.table_name)));
        }
        if table.columns.is_empty() || table.columns.len() > MAX_COLUMNS_V2 {
            return Err(reject(format!("Table '{}' has invalid column count", table.table_name)));
        }
        if let Some(ref file) = table.projection_file {
            validate_relative_filename(file)?;
        }

        let mut cols = Vec::with_capacity(table.columns.len());
        let mut logical_types = BTreeMap::new();
        let mut col_seq_map = BTreeMap::new();
        for col in table.columns {
            let dt = col.logical_type.to_column_type()?;
            let mut def = ColumnDef::with_constraints(
                col.name.clone(),
                dt,
                col.nullable && !col.primary_key,
                col.primary_key,
                col.unique || col.primary_key,
                false,
            );
            def.default_expr = col.default_expr;
            def.check_expr = col.check_expr;
            def.sequence = col.sequence.map(SequenceSpec::from);
            col_seq_map.insert(col.name.clone(), def.sequence.is_some());
            logical_types.insert(col.name.clone(), col.logical_type);
            cols.push(def);
        }
        validate_profile_schema_flags(&table.table_name, &cols, true, true)?;

        let mut constraints = Vec::new();
        if !table.primary_key_columns.is_empty() {
            for col in &table.primary_key_columns {
                if !col_seq_map.contains_key(col) {
                    return Err(reject(format!(
                        "Unknown PRIMARY KEY column '{col}' in '{}'",
                        table.table_name
                    )));
                }
            }
            constraints.push(TableConstraint::PrimaryKey(table.primary_key_columns));
        }
        for uq in table.unique_constraints {
            if uq.is_empty() || uq.iter().any(|c| !col_seq_map.contains_key(c)) {
                return Err(reject(format!(
                    "Invalid UNIQUE constraint columns in '{}'",
                    table.table_name
                )));
            }
            constraints.push(TableConstraint::Unique { name: None, columns: uq });
        }
        for expr_sql in table.check_constraints {
            constraints.push(TableConstraint::Check { name: None, expr_sql });
        }
        for fk in table.foreign_keys {
            if fk.columns.is_empty()
                || fk.ref_columns.len() != fk.columns.len()
                || fk.columns.iter().any(|c| !col_seq_map.contains_key(c))
            {
                return Err(reject(format!(
                    "Invalid FOREIGN KEY declaration on '{}'",
                    table.table_name
                )));
            }
            let parent_cols = table_cols.get(&fk.ref_table).ok_or_else(|| {
                reject(format!(
                    "FOREIGN KEY on '{}' references undeclared or later table '{}'",
                    table.table_name, fk.ref_table
                ))
            })?;
            if fk.ref_columns.iter().any(|c| !parent_cols.contains_key(c)) {
                return Err(reject(format!(
                    "FOREIGN KEY on '{}' references unknown column in '{}'",
                    table.table_name, fk.ref_table
                )));
            }
            constraints.push(TableConstraint::ForeignKey(ForeignKeySpec {
                name: fk.name,
                columns: fk.columns,
                ref_table: fk.ref_table,
                ref_columns: fk.ref_columns,
                on_delete: fk.on_delete.into(),
                on_update: fk.on_update.into(),
            }));
        }

        table_cols.insert(table.table_name.clone(), col_seq_map);
        prepared.push(PreparedTableV2 {
            table_name: table.table_name,
            projection_file: table.projection_file,
            row_count: table.row_count,
            columns: cols,
            logical_types,
            constraints,
        });
    }

    let mut seen_seqs = BTreeSet::new();
    for seq in &manifest.sequences {
        let Some(cols) = table_cols.get(&seq.table) else {
            return Err(reject(format!("Sequence references unknown table '{}'", seq.table)));
        };
        match cols.get(&seq.column) {
            Some(true) => {}
            _ => {
                return Err(reject(format!(
                    "Sequence target '{}.{}' must be declared with a sequence spec",
                    seq.table, seq.column
                )));
            }
        }
        if !seen_seqs.insert((&seq.table, &seq.column)) {
            return Err(reject(format!("Duplicate sequence entry '{}.{}'", seq.table, seq.column)));
        }
        if seq.current_value < 0 {
            return Err(reject(format!(
                "Sequence '{}.{}' current_value must be non-negative",
                seq.table, seq.column
            )));
        }
    }

    Ok(PreparedManifestV2 {
        source: manifest.source,
        tables: prepared,
        sequences: manifest.sequences,
    })
}
