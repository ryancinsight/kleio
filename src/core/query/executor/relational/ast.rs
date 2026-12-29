//! AST types for extended relational SELECT queries.

use crate::core::common::types::Decimal;

/// Wrapper for a single materialized row to satisfy container-shape conventions.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct EvalRow(pub(super) Box<[crate::core::types::DataType]>);

impl EvalRow {
    pub(crate) fn new(cells: Vec<crate::core::types::DataType>) -> Self {
        Self(cells.into_boxed_slice())
    }

    pub(crate) fn into_boxed(self) -> Box<[crate::core::types::DataType]> {
        self.0
    }

    pub(crate) fn cells_mut(&mut self) -> &mut [crate::core::types::DataType] {
        &mut self.0
    }
    pub(crate) fn cells(&self) -> &[crate::core::types::DataType] {
        &self.0
    }
}

/// Top-level extended query (`WITH ... <set-op-tree> [ORDER BY ...] [LIMIT ...] [OFFSET ...]`).
#[derive(Debug, Clone)]
pub(crate) struct ExtQuery {
    pub(super) ctes: Vec<CteDef>,
    pub(super) recursive: bool,
    pub(super) body: QueryBody,
    pub(super) order_by: Vec<OrderItem>,
    pub(super) limit: Option<ScalarExpr>,
    pub(super) offset: Option<ScalarExpr>,
}

/// One common table expression definition.
#[derive(Debug, Clone)]
pub(super) struct CteDef {
    pub(super) name: String,
    pub(super) column_aliases: Vec<String>,
    pub(super) query: Box<ExtQuery>,
}

/// A SELECT body or set-operation node.
#[derive(Debug, Clone)]
pub(super) enum QueryBody {
    Select(Box<SelectStmt>),
    SetOp { kind: SetOpKind, left: Box<QueryBody>, right: Box<QueryBody> },
}

/// SQL set operation variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SetOpKind {
    Union,
    UnionAll,
    Intersect,
    IntersectAll,
    Except,
    ExceptAll,
}

/// Single `SELECT ...` block.
#[derive(Debug, Clone)]
pub(super) struct SelectStmt {
    pub(super) distinct: bool,
    pub(super) items: Vec<SelectItem>,
    pub(super) from: Option<TableSource>,
    pub(super) joins: Vec<JoinSpec>,
    pub(super) where_clause: Option<ScalarExpr>,
    pub(super) group_by: Vec<ScalarExpr>,
    pub(super) grouping_sets: Option<Box<[u64]>>,
    pub(super) having: Option<ScalarExpr>,
    pub(super) order_by: Vec<OrderItem>,
    pub(super) limit: Option<ScalarExpr>,
    pub(super) offset: Option<ScalarExpr>,
}

/// Table or parenthesized subquery in a `FROM` or `JOIN` clause.
#[derive(Debug, Clone)]
pub(super) struct TableSource {
    pub(super) kind: SourceKind,
    pub(super) alias: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) enum SourceKind {
    Table(String),
    Subquery(Box<ExtQuery>),
}

/// A join step attached to a `FROM` source.
#[derive(Debug, Clone)]
pub(super) struct JoinSpec {
    pub(super) kind: JoinKind,
    pub(super) source: TableSource,
    pub(super) on: Option<ScalarExpr>,
    // Empty list means NATURAL, resolved from the visible input schemas.
    pub(super) using: Option<Box<[String]>>,
    pub(super) lateral: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

/// One item in the `SELECT` projection list.
#[derive(Debug, Clone)]
pub(super) enum SelectItem {
    Wildcard,
    QualifiedWildcard(String),
    Expr { expr: ScalarExpr, alias: Option<String> },
}

/// One `ORDER BY` term.
#[derive(Debug, Clone)]
pub(super) struct OrderItem {
    pub(super) expr: ScalarExpr,
    pub(super) descending: bool,
    pub(super) nulls: Option<NullsOrder>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NullsOrder {
    First,
    Last,
}

/// Target types for `CAST(expr AS T)` and `expr::T`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CastType {
    Integer,
    Float,
    Decimal { precision: Option<u8>, scale: Option<u8> },
    Text,
    Varchar(Option<u32>),
    Boolean,
    Blob,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    Interval,
    Uuid,
    Json,
}

/// Supported aggregate function names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AggKind {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    StringAgg,
    ArrayAgg,
}

/// Window partition, ordering and optional explicit frame.
#[derive(Debug, Clone)]
pub(crate) struct WindowSpec {
    pub(super) partition_by: Box<[ScalarExpr]>,
    pub(super) order_by: Vec<OrderItem>,
    pub(super) frame: Option<Box<super::frame::Frame<ScalarExpr>>>,
}

/// Window function variants.
#[derive(Debug, Clone)]
pub(crate) enum WindowFunc {
    RowNumber,
    Rank,
    DenseRank,
    Lag {
        expr: Box<ScalarExpr>,
        offset: usize,
        default: Option<Box<ScalarExpr>>,
    },
    Lead {
        expr: Box<ScalarExpr>,
        offset: usize,
        default: Option<Box<ScalarExpr>>,
    },
    FirstValue(Box<ScalarExpr>),
    LastValue(Box<ScalarExpr>),
    Agg {
        kind: AggKind,
        distinct: bool,
        arg: Option<Box<ScalarExpr>>,
        delim: Option<Box<ScalarExpr>>,
        filter: Option<Box<ScalarExpr>>,
    },
}

/// Scalar and predicate expression tree.
#[derive(Debug, Clone)]
pub(crate) enum ScalarExpr {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Decimal(Decimal),
    Str(String),
    Param(usize),
    Column {
        table: Option<String>,
        name: String,
    },
    Unary {
        op: UnOp,
        expr: Box<ScalarExpr>,
    },
    Binary {
        op: BinOp,
        left: Box<ScalarExpr>,
        right: Box<ScalarExpr>,
    },
    IsNull {
        expr: Box<ScalarExpr>,
        negated: bool,
    },
    IsBool {
        expr: Box<ScalarExpr>,
        value: bool,
        negated: bool,
    },
    IsDistinctFrom {
        left: Box<ScalarExpr>,
        right: Box<ScalarExpr>,
        negated: bool,
    },
    Between {
        expr: Box<ScalarExpr>,
        low: Box<ScalarExpr>,
        high: Box<ScalarExpr>,
        negated: bool,
    },
    InList {
        expr: Box<ScalarExpr>,
        list: Vec<ScalarExpr>,
        negated: bool,
    },
    Like {
        expr: Box<ScalarExpr>,
        pattern: Box<ScalarExpr>,
        case_insensitive: bool,
        negated: bool,
    },
    Case {
        operand: Option<Box<ScalarExpr>>,
        when_then: Vec<(ScalarExpr, ScalarExpr)>,
        else_expr: Option<Box<ScalarExpr>>,
    },
    Cast {
        expr: Box<ScalarExpr>,
        target: CastType,
    },
    Coalesce(Vec<ScalarExpr>),
    NullIf(Box<ScalarExpr>, Box<ScalarExpr>),
    Aggregate {
        kind: AggKind,
        distinct: bool,
        arg: Option<Box<ScalarExpr>>,
        delim: Option<Box<ScalarExpr>>,
        filter: Option<Box<ScalarExpr>>,
    },
    Window {
        func: Box<WindowFunc>,
        over: WindowSpec,
    },
    Exists {
        query: Box<ExtQuery>,
        negated: bool,
    },
    InSubquery {
        expr: Box<ScalarExpr>,
        query: Box<ExtQuery>,
        negated: bool,
    },
    ScalarSubquery(Box<ExtQuery>),
    Routine {
        definition: Box<super::routine::Definition>,
        args: Vec<ScalarExpr>,
    },
    Func {
        name: String,
        args: Vec<ScalarExpr>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnOp {
    Not,
    Neg,
    Pos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinOp {
    Or,
    And,
    Eq,
    NotEq,
    NullSafeEq,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    JsonArrow,
    JsonArrowText,
    JsonContains,
    RegexMatch,
    RegexNotMatch,
    RegexIMatch,
    RegexNotIMatch,
}
