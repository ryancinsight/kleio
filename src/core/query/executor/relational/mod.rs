//! Extended relational SQL execution engine for legacy and v4 parity profiles.
//!
//! Covers CTEs (`WITH [RECURSIVE]`), multi-table JOINs, aggregates, `GROUP BY` /
//! `HAVING`, general `ORDER BY`, `LIMIT` / `OFFSET`, `DISTINCT`, set operations,
//! and scalar expressions with exact `DECIMAL` arithmetic and SQL 3VL.

mod agg;
mod ast;
mod dispatch;
mod engine;
mod eval;
mod eval_arith;
mod eval_funcs;
mod expr_parser;
mod expr_types;
mod lexer;
mod post_ops;
mod project;
mod select_parser;

pub(crate) use dispatch::try_execute_extended_select;
