//! Callback-scoped Decimal lookup over committed rows.
use super::Connection;
use crate::core::common::OxidbError;
pub use crate::core::indexing::decimal_snapshot::DecimalIndexSnapshot;

impl Connection {
    /// Build a temporary exact Decimal secondary lookup from one authoritative
    /// committed v2 snapshot and lend it only to the callback. This does not
    /// alter SQL schema, create a persistent index, enforce a future SQL
    /// constraint, or accelerate future query execution. Active transactions
    /// are rejected; after SQL mutation a new callback rebuilds the snapshot.
    ///
    /// A borrow cannot escape the callback:
    /// ```compile_fail
    /// use kleio::{Connection, DecimalIndexSnapshot};
    /// fn escape(db: &mut Connection) -> &DecimalIndexSnapshot {
    ///     db.with_decimal_index_snapshot("samples", "amount", false,
    ///        |snapshot| Ok(snapshot)).unwrap()
    /// }
    /// ```
    pub fn with_decimal_index_snapshot<R>(
        &mut self,
        table: &str,
        column: &str,
        validate_unique: bool,
        use_snapshot: impl FnOnce(&DecimalIndexSnapshot) -> Result<R, OxidbError>,
    ) -> Result<R, OxidbError> {
        let snapshot =
            self.executor.prepare_idle_decimal_snapshot(table, column, validate_unique)?;
        use_snapshot(&snapshot)
    }
}

#[cfg(test)]
mod tests;
