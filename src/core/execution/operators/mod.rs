//! Execution operators of the query planner.

pub mod table_scan;
pub use table_scan::TableScanOperator;
mod sql_row;

pub mod filter;
pub use filter::FilterOperator;

pub mod project;
pub use project::ProjectOperator;

pub mod index_scan;
pub use index_scan::IndexScanOperator;

pub mod nested_loop_join;
pub use nested_loop_join::NestedLoopJoinOperator;

pub mod delete;
pub use delete::DeleteOperator;

pub mod aggregate;
pub use aggregate::{AggregateOperator, AggregateSpec};
