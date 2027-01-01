#[derive(Debug, PartialEq, Clone)]
pub enum AstLiteralValue {
    String(String),
    Number(String), // Keep as string to preserve exact representation initially
    Boolean(bool),
    Null,                         // Added Null for completeness
    Vector(Vec<AstLiteralValue>), // Represents a list of literals, e.g., [1.0, 2.0, 3.0]
    /// Schema-bound exact DECIMAL; tokenizer always emits Number lexemes.
    Decimal(crate::core::common::types::Decimal),
    /// Bound or re-materialized FLOAT preserving NaN, infinities, and exact IEEE bits.
    Float(crate::core::types::OrderedFloat),
}

#[derive(Debug, PartialEq, Clone)]
pub enum AstExpressionValue {
    // ADDED
    Literal(AstLiteralValue),
    ColumnIdentifier(String),
    Parameter(u32), // Parameter placeholder with index (0-based)
}

#[derive(Debug, PartialEq, Clone)]
pub struct Condition {
    pub column: String,            // Left-hand side, always a column for now
    pub operator: String,          // e.g., "=", "!=", "<", ">", "IS NULL", "IS NOT NULL"
    pub value: AstExpressionValue, // Right-hand side - CHANGED
}

/// Represents a tree of conditions for WHERE clauses.
#[derive(Debug, PartialEq, Clone)]
pub enum ConditionTree {
    Comparison(Condition), // A simple comparison like column = value
    And(Box<ConditionTree>, Box<ConditionTree>),
    Or(Box<ConditionTree>, Box<ConditionTree>),
    Not(Box<ConditionTree>),
    InList { column: String, values: Vec<AstExpressionValue>, negated: bool },
    Between { column: String, low: AstExpressionValue, high: AstExpressionValue, negated: bool },
    Like { column: String, pattern: AstExpressionValue, case_insensitive: bool, negated: bool },
    IsDistinctFrom { left: AstExpressionValue, right: AstExpressionValue, negated: bool },
    BooleanLiteral(bool),
}

#[derive(Debug, PartialEq, Clone)]
pub struct Assignment {
    pub column: String,
    pub value: AstExpressionValue,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum SelectColumn {
    ColumnName(String),
    Asterisk,                  // For SELECT *
    QualifiedAsterisk(String), // For SELECT table.*
    AggregateFunction {
        function: AggregateFunction,
        column: Box<SelectColumn>,
        alias: Option<String>,
    },
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum AggregateFunction {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

#[derive(Debug, PartialEq, Clone)]
pub struct SelectStatement {
    pub columns: Vec<SelectColumn>,
    pub from_clause: TableReference,
    pub joins: Vec<JoinClause>,
    pub condition: Option<ConditionTree>,
    pub group_by: Option<Vec<String>>, // GROUP BY columns
    pub having: Option<ConditionTree>, // HAVING condition
    pub order_by: Option<Vec<OrderByExpr>>,
    pub limit: Option<AstLiteralValue>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum JoinType {
    Inner,
    LeftOuter,
    RightOuter,
    FullOuter,
    Cross,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct TableReference {
    pub name: String,
    pub alias: Option<String>,
}

#[derive(Debug, PartialEq, Clone)]
pub struct JoinClause {
    pub join_type: JoinType,
    pub right_source: TableReference,
    pub on_condition: Option<ConditionTree>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct OrderByExpr {
    pub expression: String,
    pub direction: Option<OrderDirection>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum OrderDirection {
    Asc,
    Desc,
}

#[derive(Debug, PartialEq, Clone)]
pub struct UpdateStatement {
    pub source: String,
    pub assignments: Vec<Assignment>,
    pub condition: Option<ConditionTree>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum AstColumnConstraint {
    NotNull,
    Unique,
    PrimaryKey,
    AutoIncrement,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum AstDataType {
    Integer,
    Text,
    Boolean,
    Float,
    Vector { dimension: u32 },
    Blob,
    Decimal(crate::core::common::types::DecimalType),
    Varchar(u32),
    Date,
    Time,
    Timestamp,
    TimestampTz,
    Interval,
    Uuid,
    Json,
    Jsonb,
    Numeric,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: AstDataType,
    pub constraints: Vec<AstColumnConstraint>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct CreateTableStatement {
    pub table_name: String,
    pub columns: Vec<ColumnDef>,
    pub if_not_exists: bool,
}

use crate::core::query::row_batch::RowBatch;

#[derive(Debug, PartialEq, Clone)]
pub struct InsertStatement {
    pub table_name: String,
    pub columns: Option<Vec<String>>,
    pub values: RowBatch<AstExpressionValue>,
}

#[derive(Debug, PartialEq, Clone)]
pub struct DeleteStatement {
    pub table_name: String,
    pub condition: Option<ConditionTree>,
}

#[derive(Debug, PartialEq, Clone)]
#[expect(clippy::large_enum_variant, reason = "one statement is alive at a time")]
pub enum Statement {
    Select(SelectStatement),
    Update(UpdateStatement),
    CreateTable(CreateTableStatement),
    CreateIndex { name: String, table: String, column: String, unique: bool },
    DropIndex { name: String },
    Insert(InsertStatement),
    Delete(DeleteStatement),
    DropTable(DropTableStatement),
    TransactionBegin,
    TransactionCommit,
    TransactionRollback,
    Vacuum,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct DropTableStatement {
    pub table_name: String,
    pub if_exists: bool,
}
