// src/core/types/schema.rs
use super::constraints::{SequenceSpec, TableConstraint};
use crate::core::common::types::ColumnType;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: ColumnType,
    pub is_primary_key: bool,
    pub is_unique: bool,
    pub is_nullable: bool,
    pub is_auto_increment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<SequenceSpec>,
}

impl ColumnDef {
    /// Create a new column definition with basic properties
    #[must_use]
    pub const fn new(name: String, data_type: ColumnType, is_nullable: bool) -> Self {
        Self {
            name,
            data_type,
            is_nullable,
            is_primary_key: false,
            is_unique: false,
            is_auto_increment: false,
            default_expr: None,
            check_expr: None,
            sequence: None,
        }
    }

    /// Create a new column definition with all constraint options
    #[must_use]
    pub const fn with_constraints(
        name: String,
        data_type: ColumnType,
        is_nullable: bool,
        is_primary_key: bool,
        is_unique: bool,
        is_auto_increment: bool,
    ) -> Self {
        Self {
            name,
            data_type,
            is_nullable,
            is_primary_key,
            is_unique,
            is_auto_increment,
            default_expr: None,
            check_expr: None,
            sequence: None,
        }
    }

    /// Create a primary key column (non-nullable, unique)
    #[must_use]
    pub const fn primary_key(name: String, data_type: ColumnType) -> Self {
        Self {
            name,
            data_type,
            is_nullable: false,
            is_primary_key: true,
            is_unique: true,
            is_auto_increment: false,
            default_expr: None,
            check_expr: None,
            sequence: None,
        }
    }

    /// Create an auto-increment primary key column
    #[must_use]
    pub const fn auto_increment_primary_key(name: String, data_type: ColumnType) -> Self {
        Self {
            name,
            data_type,
            is_nullable: false,
            is_primary_key: true,
            is_unique: true,
            is_auto_increment: true,
            default_expr: None,
            check_expr: None,
            sequence: None,
        }
    }

    /// Create a unique column
    #[must_use]
    pub const fn unique(name: String, data_type: ColumnType, is_nullable: bool) -> Self {
        Self {
            name,
            data_type,
            is_nullable,
            is_primary_key: false,
            is_unique: true,
            is_auto_increment: false,
            default_expr: None,
            check_expr: None,
            sequence: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Schema {
    pub columns: Vec<ColumnDef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<TableConstraint>,
}

impl Schema {
    #[must_use]
    pub const fn new(columns: Vec<ColumnDef>) -> Self {
        Self { columns, constraints: Vec::new() }
    }

    #[must_use]
    pub const fn with_constraints(
        columns: Vec<ColumnDef>,
        constraints: Vec<TableConstraint>,
    ) -> Self {
        Self { columns, constraints }
    }

    // Helper constructor for ColumnDef, assuming default constraints initially
    // This might be useful if creating ColumnDefs programmatically outside of parsing.
    // For parsing, these will be set explicitly.
    #[must_use]
    pub const fn new_column_def(name: String, data_type: ColumnType) -> ColumnDef {
        ColumnDef {
            name,
            data_type,
            is_primary_key: false,
            is_unique: false,
            is_nullable: true,        // Default to nullable
            is_auto_increment: false, // Default to no auto-increment
            default_expr: None,
            check_expr: None,
            sequence: None,
        }
    }

    #[must_use]
    pub fn get_column_index(&self, column_name: &str) -> Option<usize> {
        self.columns.iter().position(|col| col.name == column_name)
    }

    #[must_use]
    pub fn primary_key_columns(&self) -> Vec<&str> {
        for constraint in &self.constraints {
            if let TableConstraint::PrimaryKey(cols) = constraint {
                if !cols.is_empty() {
                    return cols.iter().map(String::as_str).collect();
                }
            }
        }
        self.columns.iter().filter(|c| c.is_primary_key).map(|c| c.name.as_str()).collect()
    }
}
