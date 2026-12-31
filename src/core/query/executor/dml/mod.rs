//! Extended DML engine for `v4` and legacy parity profiles:
//! `INSERT ... SELECT`, `ON CONFLICT` / `ON DUPLICATE KEY UPDATE`, `RETURNING`,
//! `TRUNCATE [TABLE]`, general multi-row/non-PK `UPDATE` & `DELETE`, and
//! arbitrary `?` / `$n` positional parameter binding.

mod dispatch;
mod insert;
mod mutate;
mod parser;
mod rows;
mod temporary;
pub(crate) mod trigger;

pub(crate) use dispatch::try_execute_extended_dml;
