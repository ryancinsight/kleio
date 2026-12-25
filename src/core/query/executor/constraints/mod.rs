//! DDL, constraint enforcement (`PRIMARY KEY`, `UNIQUE`, `FOREIGN KEY`, `CHECK`,
//! `DEFAULT`), durable `SERIAL`/`IDENTITY` sequences, and unbounded multi-column
//! secondary indexes for `v4` and legacy profiles.

mod alter_table;
mod ddl_ops;
mod ddl_parser;
mod ddl_types;
mod dispatch;
mod dml_hooks;
mod foreign_key;
mod indexes;
mod row_codec;
mod sequences;
mod validate;

pub(crate) use dispatch::try_execute_ddl_or_constrained;
pub(crate) use foreign_key::{enforce_fk_on_delete, enforce_fk_on_update};
pub(crate) use row_codec::decode_parity_row;
