//! The v3 catalog is an ordinary versioned physical WAL record, not a sidecar.
//! Exactly one optional named Decimal index; keys are always derived.
use super::{ExecutionResult, QueryExecutor};
use crate::core::common::types::DecimalType;
use crate::core::common::OxidbError;
use crate::core::indexing::decimal_snapshot::{build, index_error, prepare, DecimalIndexSnapshot};
use crate::core::storage::engine::traits::KeyValueStore;
use serde::{Deserialize, Serialize};

pub(crate) const CATALOG_KEY: &[u8] = b"catalog:decimal-index:v1";
const MAX_DESCRIPTOR_BYTES: usize = 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecimalIndexDescriptor {
    pub(crate) name: String,
    pub(crate) table: String,
    pub(crate) column: String,
    pub(crate) unique: bool,
    pub(crate) spec: DecimalType,
}

fn validate_identifiers(name: &str, table: &str, column: &str) -> Result<(), OxidbError> {
    let identifier = |name: &str| {
        !name.is_empty()
            && name.len() <= 128
            && name.as_bytes()[0].is_ascii_alphabetic()
            && name.bytes().all(|b| b.is_ascii_alphanumeric())
    };
    if !identifier(name) || !identifier(table) || !identifier(column) {
        return Err(index_error("Invalid catalog identifier"));
    }
    Ok(())
}

impl DecimalIndexDescriptor {
    fn validate(&self) -> Result<(), OxidbError> {
        validate_identifiers(&self.name, &self.table, &self.column)
    }

    fn decode(bytes: &[u8]) -> Result<Self, OxidbError> {
        if bytes.len() > MAX_DESCRIPTOR_BYTES {
            return Err(index_error("Decimal catalog descriptor exceeds 1 KiB"));
        }
        let descriptor: Self = serde_json::from_slice(bytes)?;
        descriptor.validate()?;
        Ok(descriptor)
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>, OxidbError> {
        self.validate()?;
        Ok(serde_json::to_vec(self)?)
    }
}

#[derive(Debug)]
pub(crate) struct DecimalCatalog {
    pub(crate) descriptor: DecimalIndexDescriptor,
    pub(crate) snapshot: DecimalIndexSnapshot,
    revision: u64,
}

impl DecimalCatalog {
    /// This revision is memory-only; the WAL still owns all durable state.
    pub(crate) fn verify_committed_revision(&self, latest: u64) -> Result<(), OxidbError> {
        if self.revision != latest
            || self.descriptor.table != self.snapshot.table()
            || self.descriptor.column != self.snapshot.column()
            || self.descriptor.spec != self.snapshot.descriptor()
        {
            return Err(index_error("Stale or foreign committed Decimal index cache"));
        }
        Ok(())
    }
}

impl<S: KeyValueStore<Vec<u8>, Vec<u8>>> QueryExecutor<S> {
    pub(crate) fn prepare_decimal_catalog(
        &self,
        snapshot_id: u64,
    ) -> Result<Option<DecimalCatalog>, OxidbError> {
        let committed = self
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        let store =
            self.store.read().map_err(|error| OxidbError::LockTimeout(error.to_string()))?;
        let rows = store.borrowed_visible_rows(snapshot_id, &committed)?;
        let Some((_, bytes)) = rows.clone().find(|(key, _)| key.as_slice() == CATALOG_KEY) else {
            return Ok(None);
        };
        let descriptor = DecimalIndexDescriptor::decode(bytes)?;
        let snapshot =
            build_snapshot(rows, true, &descriptor.table, &descriptor.column, descriptor.unique)?;
        if snapshot.descriptor() != descriptor.spec {
            return Err(index_error("Decimal catalog descriptor differs from its owning column"));
        }
        let revision = self.transaction_manager.latest_committed_tx_id().max(snapshot_id);
        Ok(Some(DecimalCatalog { descriptor, snapshot, revision }))
    }
}

fn build_snapshot<'a>(
    rows: impl Iterator<Item = (&'a Vec<u8>, &'a Vec<u8>)> + Clone,
    exclude_catalog: bool,
    table: &str,
    column: &str,
    unique: bool,
) -> Result<DecimalIndexSnapshot, OxidbError> {
    let rows = rows
        .filter(|(key, _)| !exclude_catalog || key.as_slice() != CATALOG_KEY)
        .map(|(key, value)| (key.as_slice(), value.as_slice()));
    Ok(build(prepare(rows, table, column, unique)?, table, column))
}

impl<S: KeyValueStore<Vec<u8>, Vec<u8>>> QueryExecutor<S> {
    pub(crate) fn require_decimal_catalog_idle(&self) -> Result<(), OxidbError> {
        if !self.physical_authority
            || !self.decimal_catalog_mode
            || self.poisoned
            || self.transaction_manager.current_active_transaction_id().is_some()
        {
            return Err(index_error("Named index requires idle healthy leased v3 profile"));
        }
        Ok(())
    }

    pub(crate) fn prepare_idle_decimal_snapshot(
        &self,
        table: &str,
        column: &str,
        unique: bool,
    ) -> Result<DecimalIndexSnapshot, OxidbError> {
        if !self.physical_authority
            || !self.decimal_profile
            || self.poisoned
            || self.transaction_manager.current_active_transaction_id().is_some()
        {
            return Err(index_error(
                "Derived Decimal snapshot requires an idle healthy leased Decimal profile",
            ));
        }
        let committed = self
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        let store =
            self.store.read().map_err(|error| OxidbError::LockTimeout(error.to_string()))?;
        let rows = store.borrowed_visible_rows(0, &committed)?;
        build_snapshot(rows, self.decimal_catalog_mode, table, column, unique)
    }

    pub(super) fn handle_create_decimal_index(
        &mut self,
        name: &str,
        table: &str,
        column: &str,
        unique: bool,
    ) -> Result<ExecutionResult, OxidbError> {
        self.require_decimal_catalog_idle()?;
        if self.decimal_catalog.is_some() {
            return Err(index_error("The profile already has a named Decimal index"));
        }
        // Validate identifiers before scanning; preflight complete owner rows
        // before emitting a metadata write.
        validate_identifiers(name, table, column)?;
        let snapshot = self.prepare_idle_decimal_snapshot(table, column, unique)?;
        let descriptor = DecimalIndexDescriptor {
            name: name.into(),
            table: table.into(),
            column: column.into(),
            unique,
            spec: snapshot.descriptor(),
        };
        let bytes = descriptor.encode()?;
        drop(snapshot);
        self.handle_begin_transaction()?;
        if let Err(error) = self.set(CATALOG_KEY.to_vec(), bytes) {
            self.handle_rollback_transaction()?;
            return Err(error);
        }
        self.handle_commit_transaction()
    }

    pub(super) fn handle_drop_decimal_index(
        &mut self,
        name: &str,
    ) -> Result<ExecutionResult, OxidbError> {
        self.require_decimal_catalog_idle()?;
        if !self.decimal_catalog.as_ref().is_some_and(|catalog| catalog.descriptor.name == name) {
            return Err(index_error("Unknown named Decimal index"));
        }
        self.handle_begin_transaction()?;
        let operation = (|| {
            let tx = self
                .transaction_manager
                .get_active_transaction()
                .ok_or(OxidbError::NoActiveTransaction)?
                .clone_for_store();
            let committed = self
                .transaction_manager
                .get_committed_tx_ids_snapshot()
                .into_iter()
                .map(|id| id.0)
                .collect();
            let deleted = self
                .store
                .write()
                .map_err(|error| OxidbError::LockTimeout(error.to_string()))?
                .delete(&CATALOG_KEY.to_vec(), &tx, self.log_manager.next_lsn(), &committed)?;
            if !deleted {
                return Err(index_error("Committed catalog record is missing"));
            }
            Ok(())
        })();
        if let Err(error) = operation {
            self.handle_rollback_transaction()?;
            return Err(error);
        }
        self.handle_commit_transaction()
    }
}
