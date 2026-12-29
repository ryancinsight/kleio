// src/core/query/executor/mod.rs

//! Query execution module
//!
//! This module coordinates database query execution across different components:
//! - DDL operations (CREATE, DROP, ALTER)
//! - DML operations (SELECT, INSERT, UPDATE, DELETE)
//! - Transaction management
//! - Index management
//! - Query optimization

// Module declarations
pub mod command_handlers;
pub(crate) mod constraints;
pub mod ddl_handlers;
pub(crate) mod decimal_catalog;
pub(crate) mod decimal_read;
pub mod delete_execution; // Added delete_execution
pub(crate) mod dml;
#[expect(
    clippy::module_inception,
    reason = "holds the QueryExecutor that this module is named for"
)]
pub mod executor;
mod legacy_indexes;
pub(crate) mod parity_types;
pub mod planner;
pub mod processors;
pub(crate) mod profile_rows;
pub(crate) mod relational;
pub(crate) mod savepoints;
pub mod select_execution;
mod temporary;
#[cfg(test)]
pub mod tests;
pub mod transaction_handlers;
pub mod types;
pub mod update_execution;
pub mod utils;
pub(crate) mod views;

// Re-export main types and structures
pub use executor::QueryExecutor;
pub use types::{ExecutionResult, ParameterContext, ValueConverter};

// Re-export constants
pub use executor::{DEFAULT_VALUE_INDEX_NAME, MAX_AUTO_INCREMENT_VALUE};
pub use types::MAX_PARAMETER_RECURSION_DEPTH;
