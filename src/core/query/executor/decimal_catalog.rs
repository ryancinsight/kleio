//! The v3 catalog is an ordinary versioned physical WAL record, not a sidecar.
//! Exactly one optional named Decimal index; keys are always derived.
use super::QueryExecutor;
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

impl DecimalIndexDescriptor {
    fn validate(&self) -> Result<(), OxidbError> {
        let identifier = |name: &str| {
            !name.is_empty()
                && name.len() <= 128
                && name.as_bytes()[0].is_ascii_alphabetic()
                && name.bytes().all(|b| b.is_ascii_alphanumeric())
        };
        if !identifier(&self.name) || !identifier(&self.table) || !identifier(&self.column) {
            return Err(index_error("Invalid catalog identifier"));
        }
        Ok(())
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
        let rows = rows
            .filter(|(key, _)| key.as_slice() != CATALOG_KEY)
            .map(|(key, value)| (key.as_slice(), value.as_slice()));
        let prepared = prepare(rows, &descriptor.table, &descriptor.column, descriptor.unique)?;
        let snapshot = build(prepared, &descriptor.table, &descriptor.column);
        if snapshot.descriptor() != descriptor.spec {
            return Err(index_error("Decimal catalog descriptor differs from its owning column"));
        }
        Ok(Some(DecimalCatalog { descriptor, snapshot }))
    }
}
