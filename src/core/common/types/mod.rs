pub type Lsn = u64;

pub mod column_type;
pub mod decimal;
pub mod decimal_arith;
pub mod ids;
pub mod row;
pub mod temporal;
pub mod value; // Added ids module

pub use column_type::ColumnType;
pub use decimal::{Decimal, DecimalError, DecimalType, MAX_DECIMAL_PRECISION};
pub use ids::{PageId, TransactionId};
pub use row::Row;
pub use temporal::{SqlDate, SqlInterval, SqlTime, SqlTimestamp, SqlTimestampTz};
pub use value::Value; // Re-export PageId and TransactionId

// Re-export Schema types from the unified location
pub use crate::core::types::schema::{ColumnDef, Schema};

#[cfg(test)]
mod tests;
