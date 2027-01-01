// src/core/query/commands.rs

use crate::core::common::types::Value as ParamValue;
use crate::core::query::row_batch::RowBatch;
use crate::core::query::sql::ast::Statement;
use crate::core::types::{DataType, VectorData}; // Added VectorData

/// Represents a key for operations.
pub type Key = Vec<u8>;
/// Represents a value for operations.
pub type Value = Vec<u8>;

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum ConditionValue {
    Literal(DataType),
    Column(String),
}

// Renamed from SqlCondition to be part of the new SqlConditionTree enum
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct SqlSimpleCondition {
    pub column: String,
    pub operator: String,      // e.g., "=", "!=", "<", ">", "<=", ">="
    pub value: ConditionValue, // Use ConditionValue here
}

#[derive(Debug, PartialEq, Clone)]
pub enum SqlConditionTree {
    Comparison(SqlSimpleCondition),
    And(Box<SqlConditionTree>, Box<SqlConditionTree>),
    Or(Box<SqlConditionTree>, Box<SqlConditionTree>),
    Not(Box<SqlConditionTree>),
    InList { column: String, values: Vec<ConditionValue>, negated: bool },
    Between { column: String, low: ConditionValue, high: ConditionValue, negated: bool },
    Like { column: String, pattern: ConditionValue, case_insensitive: bool, negated: bool },
    IsDistinctFrom { left: ConditionValue, right: ConditionValue, negated: bool },
    BooleanLiteral(bool),
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct SqlAssignment {
    pub column: String,
    pub value: DataType, // Use DataType here
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum SelectColumnSpec {
    Specific(Vec<String>), // List of column names
    All,                   // Represents SELECT *
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct SqlOrderByExpr {
    pub expression: String, // Column name
    pub direction: Option<SqlOrderDirection>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum SqlOrderDirection {
    Asc,
    Desc,
}

/// A parameterized SQL statement with separate parameter values
/// This provides secure parameterized query execution
#[derive(Debug, Clone)]
pub struct ParameterizedCommand {
    pub statement: Statement,
    pub parameters: Vec<ParamValue>,
}

/// Enum defining the different types of commands the database can execute.
/// These are internal representations, not directly parsed from strings yet.
#[derive(Debug, PartialEq, Clone)] // For testing and inspection
#[expect(clippy::large_enum_variant, reason = "one statement is alive at a time")]
pub enum Command {
    // Transaction control commands
    BeginTransaction,
    CommitTransaction,
    RollbackTransaction,
    Vacuum, // Database maintenance command
    // SQL-like commands
    Select {
        columns: SelectColumnSpec,
        source: String,                      // Table/source name
        condition: Option<SqlConditionTree>, // Changed
        order_by: Option<Vec<SqlOrderByExpr>>,
        limit: Option<u64>,
    },
    Update {
        source: String, // Table/source name
        assignments: Vec<SqlAssignment>,
        condition: Option<SqlConditionTree>, // Changed
    },
    CreateTable {
        table_name: String,
        columns: Vec<crate::core::types::schema::ColumnDef>, // Ensuring correct path
        if_not_exists: bool,
    },
    CreateIndex {
        name: String,
        table: String,
        column: String,
        unique: bool,
    },
    DropIndex {
        name: String,
    },
    SqlInsert {
        // For SQL INSERT INTO table (cols) VALUES (vals)
        table_name: String,
        columns: Option<Vec<String>>, // None if columns are not specified
        values: RowBatch<DataType>,   // Contiguous row batch for INSERT VALUES
    },
    SqlDelete {
        table_name: String,
        condition: Option<SqlConditionTree>, // Changed
    },
    SimilaritySearch {
        table_name: String,
        vector_column_name: String,
        query_vector: VectorData,
        top_k: usize,
    },
    DropTable {
        table_name: String,
        if_exists: bool,
    },
    // Parameterized SQL statement execution
    ParameterizedSql {
        statement: Statement,
        parameters: Vec<ParamValue>,
    },
}

impl SqlConditionTree {
    /// Maximum supported nesting depth for programmatically constructed
    /// `SqlConditionTree` predicates. Guards both validation and downstream
    /// recursive AST conversion / filter evaluation against stack overflow.
    pub(crate) const MAX_DEPTH: usize = 256;

    fn validate_value(value: &ConditionValue) -> Result<(), crate::core::common::OxidbError> {
        if matches!(value, ConditionValue::Literal(DataType::Map(_))) {
            return Err(crate::core::common::OxidbError::NotImplemented {
                feature: "Cannot convert Map DataType to AstLiteralValue for SQL conditions"
                    .to_string(),
            });
        }
        Ok(())
    }

    /// Validate predicate operator, NULL-test operand shapes, and nesting depth
    /// iteratively up front so malformed or pathologically deep direct commands
    /// fail before starting transactions or scanning empty tables.
    pub(crate) fn validate_shape(&self) -> Result<(), crate::core::common::OxidbError> {
        let mut stack = vec![(self, 0usize)];
        while let Some((node, depth)) = stack.pop() {
            if depth > Self::MAX_DEPTH {
                return Err(crate::core::common::OxidbError::InvalidInput {
                    message: format!(
                        "SQL predicate nesting depth exceeds maximum supported depth ({})",
                        Self::MAX_DEPTH
                    ),
                });
            }
            match node {
                Self::Comparison(cond) => {
                    Self::validate_value(&cond.value)?;
                    match cond.operator.as_str() {
                        "IS NULL" | "IS NOT NULL" => {
                            if !matches!(cond.value, ConditionValue::Literal(DataType::Null)) {
                                return Err(crate::core::common::OxidbError::InvalidInput {
                                    message: format!(
                                        "{} predicate requires a literal NULL operand",
                                        cond.operator
                                    ),
                                });
                            }
                        }
                        "=" | "!=" | "<>" | "<" | ">" | "<=" | ">=" | "<=>" => {}
                        other => {
                            return Err(crate::core::common::OxidbError::NotImplemented {
                                feature: format!(
                                    "Operator '{other}' not implemented in CompareOp."
                                ),
                            });
                        }
                    }
                }
                Self::And(left, right) | Self::Or(left, right) => {
                    // Push right first so left is validated first (left-to-right error order).
                    stack.push((right, depth + 1));
                    stack.push((left, depth + 1));
                }
                Self::Not(inner) => {
                    stack.push((inner, depth + 1));
                }
                Self::InList { values, .. } => {
                    for value in values {
                        Self::validate_value(value)?;
                    }
                }
                Self::Between { low, high, .. } => {
                    Self::validate_value(low)?;
                    Self::validate_value(high)?;
                }
                Self::Like { pattern, .. } => {
                    Self::validate_value(pattern)?;
                }
                Self::IsDistinctFrom { left, right, .. } => {
                    Self::validate_value(left)?;
                    Self::validate_value(right)?;
                }
                Self::BooleanLiteral(_) => {}
            }
        }
        Ok(())
    }
}

impl Command {
    /// This command representation carries order and limit for compatibility,
    /// Only the explicitly admitted Decimal profile supports a bounded ORDER BY.
    pub(crate) fn validate_select_execution(
        &self,
        allow_decimal_order: bool,
    ) -> Result<(), crate::core::common::OxidbError> {
        if matches!(self, Self::Select { order_by, limit, .. } if (!allow_decimal_order && order_by.is_some()) || limit.is_some())
        {
            return Err(crate::core::common::OxidbError::NotImplemented {
                feature: "SELECT ORDER BY/LIMIT execution".into(),
            });
        }
        match self {
            Self::Select { condition: Some(cond), .. }
            | Self::Update { condition: Some(cond), .. }
            | Self::SqlDelete { condition: Some(cond), .. } => cond.validate_shape()?,
            _ => {}
        }
        Ok(())
    }
}
