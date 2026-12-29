//! Persisted DDL constraint, sequence, and secondary index metadata types.
//!
//! All fields using these types in `ColumnDef` and `Schema` carry
//! `#[serde(default, skip_serializing_if = ...)]` so `v1`/`v2`/`v3` schema JSON
//! remains byte-identical.

use serde::{Deserialize, Serialize};

/// Referential action for `FOREIGN KEY ... ON DELETE / ON UPDATE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ReferentialAction {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
}

/// Foreign-key constraint metadata on a child table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKeySpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    #[serde(default)]
    pub on_delete: ReferentialAction,
    #[serde(default)]
    pub on_update: ReferentialAction,
    /// Check NO ACTION against the final snapshot before the commit record.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub initially_deferred: bool,
}

/// Table-level constraint stored in `Schema::constraints`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableConstraint {
    PrimaryKey(Vec<String>),
    Unique {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        columns: Vec<String>,
    },
    Check {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        expr_sql: String,
    },
    ForeignKey(ForeignKeySpec),
}

/// Durable sequence backing `SERIAL`/`BIGSERIAL`/`SMALLSERIAL` or `IDENTITY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SequenceSpec {
    Serial,
    Identity { always: bool },
}

/// Persisted metadata for an unbounded multi-column secondary index (`sys:index:<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexMeta {
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    pub unique: bool,
}
