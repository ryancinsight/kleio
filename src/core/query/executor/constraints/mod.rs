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

pub(crate) use ddl_ops::exec_create_table;
pub(crate) use dispatch::try_execute_ddl_or_constrained;
pub(crate) use dml_hooks::insert_batch_with_constraints;
pub(crate) use foreign_key::{
    delete_raw_key, enforce_fk_on_delete, enforce_fk_on_update, put_raw_key, referencing_fks,
};
pub(crate) use indexes::{
    check_unique_secondary_indexes, insert_row_into_table_indexes, remove_row_from_table_indexes,
    update_row_in_table_indexes,
};
pub(crate) use row_codec::{decode_parity_row, encode_row_key, encode_row_map};
pub(crate) use sequences::{drop_table_seqs, next_seq, observe_seq, write_seq};
pub(crate) use validate::{eval_default_expr, scan_table_maps, validate_row_constraints};
