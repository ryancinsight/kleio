//! Explicit index lifecycle; not a SQL DDL or optimizer interface.
use super::Connection;
use crate::core::common::OxidbError;
use crate::core::indexing::decimal_snapshot::{index_error, DecimalIndexSnapshot};
use crate::core::query::executor::decimal_catalog::{DecimalIndexDescriptor, CATALOG_KEY};
use crate::core::storage::engine::traits::KeyValueStore;

impl Connection {
    fn require_catalog_idle(&self) -> Result<(), OxidbError> {
        if !self.executor.decimal_catalog_mode
            || self.executor.poisoned
            || self.executor.transaction_manager.current_active_transaction_id().is_some()
        {
            return Err(index_error("Named index requires idle healthy leased v3 profile"));
        }
        Ok(())
    }

    /// Install the sole named index for this profile in its authoritative WAL.
    /// Nonnull uniqueness, if requested, is checked before every physical commit.
    pub fn create_named_decimal_index(
        &mut self,
        name: &str,
        table: &str,
        column: &str,
        unique: bool,
    ) -> Result<(), OxidbError> {
        self.require_catalog_idle()?;
        if self.executor.decimal_catalog.is_some() {
            return Err(index_error("The profile already has a named Decimal index"));
        }
        // Preflight the complete owner snapshot before emitting a metadata write.
        let descriptor = self.with_decimal_index_snapshot(table, column, unique, |snapshot| {
            Ok(DecimalIndexDescriptor {
                name: name.into(),
                table: table.into(),
                column: column.into(),
                unique,
                spec: snapshot.descriptor(),
            })
        })?;
        let bytes = descriptor.encode()?;
        self.begin_transaction()?;
        if let Err(error) = self.executor.set(CATALOG_KEY.to_vec(), bytes) {
            self.rollback()?;
            return Err(error);
        }
        self.commit()
    }

    /// Remove the named catalog record in a physical transaction. No row
    /// data or other indexes are removed.
    pub fn drop_named_decimal_index(&mut self, name: &str) -> Result<(), OxidbError> {
        self.require_catalog_idle()?;
        if !self
            .executor
            .decimal_catalog
            .as_ref()
            .is_some_and(|catalog| catalog.descriptor.name == name)
        {
            return Err(index_error("Unknown named Decimal index"));
        }
        self.begin_transaction()?;
        let operation = (|| {
            let tx = self
                .executor
                .transaction_manager
                .get_active_transaction()
                .ok_or(OxidbError::NoActiveTransaction)?
                .clone_for_store();
            let committed = self
                .executor
                .transaction_manager
                .get_committed_tx_ids_snapshot()
                .into_iter()
                .map(|id| id.0)
                .collect();
            let deleted = self
                .executor
                .store
                .write()
                .map_err(|error| OxidbError::LockTimeout(error.to_string()))?
                .delete(
                    &CATALOG_KEY.to_vec(),
                    &tx,
                    self.executor.log_manager.next_lsn(),
                    &committed,
                )?;
            if !deleted {
                return Err(index_error("Committed catalog record is missing"));
            }
            Ok(())
        })();
        if let Err(error) = operation {
            self.rollback()?;
            return Err(error);
        }
        self.commit()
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
        self.require_catalog_idle()?;
        let catalog = self
            .executor
            .decimal_catalog
            .as_ref()
            .filter(|catalog| catalog.descriptor.name == name)
            .ok_or_else(|| index_error("Unknown named Decimal index"))?;
        use_index(&catalog.snapshot)
    }
}

#[cfg(test)]
mod tests;
