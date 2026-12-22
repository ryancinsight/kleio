//! Explicit named catalog API, shared with SQL index DDL.
use super::Connection;
use crate::core::common::OxidbError;
use crate::core::indexing::decimal_snapshot::{index_error, DecimalIndexSnapshot};
use crate::core::query::commands::Command;

impl Connection {
    /// Install the sole named index for this profile in its authoritative WAL.
    /// Nonnull uniqueness, if requested, is checked before every physical commit.
    pub fn create_named_decimal_index(
        &mut self,
        name: &str,
        table: &str,
        column: &str,
        unique: bool,
    ) -> Result<(), OxidbError> {
        self.executor.execute_command(Command::CreateIndex {
            name: name.into(),
            table: table.into(),
            column: column.into(),
            unique,
        })?;
        Ok(())
    }

    /// Remove the named catalog record in a physical transaction. No row
    /// data or other indexes are removed.
    pub fn drop_named_decimal_index(&mut self, name: &str) -> Result<(), OxidbError> {
        self.executor.execute_command(Command::DropIndex { name: name.into() })?;
        Ok(())
    }

    /// Borrow the named committed index without rescanning rows. The callback
    /// cannot retain the borrowed keys across a transaction or another revision.
    ///
    /// ```compile_fail
    /// use kleio::{Connection, DecimalIndexSnapshot};
    /// fn escape(db: &Connection) -> &DecimalIndexSnapshot {
    ///     db.with_named_decimal_index("myindex", |index| Ok(index)).unwrap()
    /// }
    /// ```
    pub fn with_named_decimal_index<R>(
        &self,
        name: &str,
        use_index: impl FnOnce(&DecimalIndexSnapshot) -> Result<R, OxidbError>,
    ) -> Result<R, OxidbError> {
        self.executor.require_decimal_catalog_idle()?;
        let catalog = self
            .executor
            .decimal_catalog
            .as_ref()
            .filter(|catalog| catalog.descriptor.name == name)
            .ok_or_else(|| index_error("Unknown named Decimal index"))?;
        catalog.verify_committed_revision(
            self.executor.transaction_manager.latest_committed_tx_id(),
        )?;
        use_index(&catalog.snapshot)
    }
}

#[cfg(test)]
mod tests;
