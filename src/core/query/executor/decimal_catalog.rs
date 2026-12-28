//! The v3 catalog is an ordinary versioned physical WAL record, not a sidecar.
//! Exactly one optional named Decimal index; keys are always derived.
use super::{ExecutionResult, QueryExecutor};
use crate::core::common::types::DecimalType;
use crate::core::common::OxidbError;
use crate::core::indexing::decimal_snapshot::{build, index_error, prepare, DecimalIndexSnapshot};
use crate::core::storage::engine::traits::KeyValueStore;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub(crate) const CATALOG_KEY: &[u8] = b"catalog:decimal-index:v1";
const MAX_DESCRIPTOR_BYTES: usize = 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecimalIndexDescriptor {
    name: String,
    table: String,
    column: String,
    unique: bool,
    spec: DecimalType,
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

    fn encode(&self) -> Result<Vec<u8>, OxidbError> {
        self.validate()?;
        Ok(serde_json::to_vec(self)?)
    }
}

#[derive(Debug)]
pub(crate) struct DecimalCatalog {
    descriptor: DecimalIndexDescriptor,
    committed: CommittedDecimalIndex,
}

// Private immutable capsule: a snapshot can never be retagged independently
// of the leased instance and committed revision which produced it.
#[derive(Debug)]
struct CommittedDecimalIndex {
    snapshot: DecimalIndexSnapshot,
    owner: Arc<()>,
    revision: u64,
}

impl DecimalCatalog {
    pub(crate) fn name(&self) -> &str {
        &self.descriptor.name
    }
    pub(crate) fn matches_owner(&self, table: &str, column: &str) -> bool {
        self.descriptor.table == table && self.descriptor.column == column
    }
    pub(crate) fn snapshot(&self) -> &DecimalIndexSnapshot {
        &self.committed.snapshot
    }

    fn verify_committed_revision(&self, owner: &Arc<()>, latest: u64) -> Result<(), OxidbError> {
        let snapshot = self.snapshot();
        if !Arc::ptr_eq(&self.committed.owner, owner)
            || self.committed.revision != latest
            || self.descriptor.table != snapshot.table()
            || self.descriptor.column != snapshot.column()
            || self.descriptor.spec != snapshot.descriptor()
        {
            return Err(index_error("Stale or foreign committed Decimal index cache"));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn swap_committed_capsule_for_test(&mut self, other: &mut Self) {
        // Fault injection retains the immutable producing stamp. It cannot
        // manufacture a current stamp for an old snapshot.
        std::mem::swap(&mut self.committed, &mut other.committed);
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
        let rows = rows.map(|(key, value)| (key.as_slice(), value.as_slice()));
        let Some((descriptor, snapshot)) = checked_catalog(rows)? else {
            return Ok(None);
        };
        let revision = self.transaction_manager.latest_committed_tx_id().max(snapshot_id);
        let committed = CommittedDecimalIndex {
            snapshot,
            revision,
            owner: Arc::clone(self.decimal_catalog_owner()?),
        };
        Ok(Some(DecimalCatalog { descriptor, committed }))
    }
}

/// One descriptor/owner/uniqueness validation for writer recovery and observers.
fn checked_catalog<'a>(
    rows: impl Iterator<Item = (&'a [u8], &'a [u8])> + Clone,
) -> Result<Option<(DecimalIndexDescriptor, DecimalIndexSnapshot)>, OxidbError> {
    let Some((_, bytes)) = rows.clone().find(|(key, _)| *key == CATALOG_KEY) else {
        return Ok(None);
    };
    let descriptor = DecimalIndexDescriptor::decode(bytes)?;
    let without_catalog = rows.filter(|(key, _)| *key != CATALOG_KEY);
    let snapshot = build(
        prepare(without_catalog, &descriptor.table, &descriptor.column, descriptor.unique)?,
        &descriptor.table,
        &descriptor.column,
    );
    if snapshot.descriptor() != descriptor.spec {
        return Err(index_error("Decimal catalog descriptor differs from its owning column"));
    }
    Ok(Some((descriptor, snapshot)))
}

pub(crate) fn validate_observed_catalog<'a>(
    rows: impl Iterator<Item = (&'a [u8], &'a [u8])> + Clone,
) -> Result<(), OxidbError> {
    checked_catalog(rows).map(|_| ())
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
    pub(crate) fn verify_decimal_catalog(
        &self,
        catalog: &DecimalCatalog,
    ) -> Result<(), OxidbError> {
        catalog.verify_committed_revision(
            self.decimal_catalog_owner()?,
            self.transaction_manager.latest_committed_tx_id(),
        )
    }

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
        if !self.decimal_catalog.as_ref().is_some_and(|catalog| catalog.name() == name) {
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
            super::savepoints::record_before_image(self, CATALOG_KEY)?;
            let deleted = self
                .store
                .write()
                .map_err(|error| OxidbError::LockTimeout(error.to_string()))?
                .delete(
                    &CATALOG_KEY.to_vec(),
                    &tx,
                    self.log_manager.allocate_physical::<false>()?,
                    &committed,
                )?;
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
