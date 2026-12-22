//! Callback-scoped Decimal lookup over committed rows.
use super::Connection;
use crate::core::common::OxidbError;
pub use crate::core::indexing::decimal_snapshot::DecimalIndexSnapshot;
use crate::core::indexing::decimal_snapshot::{build, index_error, prepare};
use std::collections::HashSet;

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
        if !self.executor.physical_authority
            || !self.executor.decimal_profile
            || self.executor.poisoned
            || self.executor.transaction_manager.current_active_transaction_id().is_some()
        {
            return Err(index_error(
                "Derived Decimal snapshot requires an idle healthy leased v2 connection",
            ));
        }
        let committed: HashSet<_> = self
            .executor
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        let prepared = {
            let store = self
                .executor
                .store
                .read()
                .map_err(|error| OxidbError::LockTimeout(error.to_string()))?;
            // Two fresh iterators share the read lock and visibility set. A
            // cloneable iterator factory avoids materializing the whole store.
            let rows = store.visible_rows(0, &committed).filter(|(key, _)| {
                !self.executor.decimal_catalog_mode
                    || *key != crate::core::query::executor::decimal_catalog::CATALOG_KEY
            });
            prepare(rows, table, column, validate_unique)?
        };
        let snapshot = build(prepared, table, column);
        use_snapshot(&snapshot)
    }
}

#[cfg(test)]
mod tests;
