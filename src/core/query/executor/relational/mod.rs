//! Extended relational SQL execution engine for legacy and v4 parity profiles.
//!
//! Covers CTEs (`WITH [RECURSIVE]`), multi-table JOINs, aggregates, `GROUP BY` /
//! `HAVING`, general `ORDER BY`, `LIMIT` / `OFFSET`, `DISTINCT`, set operations,
//! and scalar expressions with exact `DECIMAL` arithmetic and SQL 3VL.

mod agg;
pub(crate) mod ast;
mod catalog;
mod dispatch;
mod engine;
pub(crate) mod eval;
mod eval_arith;
mod eval_ext;
mod eval_funcs;
pub(crate) mod expr_parser;
mod expr_types;
mod frame;
mod grouping;
mod join;
mod join_keys;
mod join_parser;
pub(crate) mod lexer;
mod post_ops;
mod prepared;
pub(crate) mod routine;
pub(crate) use prepared::{execute_control, Prepared};
mod project;
mod regex;
mod scan;
mod select_parser;
mod snapshot;
mod subquery;
mod window;

pub(crate) use dispatch::try_execute_extended_select;
pub(crate) use engine::{execute_query, TableData};
pub(crate) use snapshot::execute_select_on_snapshot;
