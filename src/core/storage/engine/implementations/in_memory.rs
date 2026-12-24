// src/core/storage/engine/implementations/in_memory.rs
use crate::core::common::types::Lsn; // Added Lsn import
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::{
    check_autocommit_barrier, check_delete_conflicts, discard_aborted_versions,
    expire_visible_versions, reclaim_obsolete_versions, visible_version, GcHorizon, KeyValueStore,
    VersionedValue,
};
use crate::core::storage::engine::wal::WalEntry;
use crate::core::transaction::Transaction;
use std::collections::{HashMap, HashSet}; // Added HashSet

#[derive(Debug, Default)] // Added Default
pub struct InMemoryKvStore {
    pub(super) data: HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>>, // Made pub(super) for GC tests
    committed: HashSet<u64>,
    retired_uncommitted: HashSet<u64>,
}

impl InMemoryKvStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn get_cache_entry_for_test(
        &self,
        key: &[u8],
    ) -> Option<&Vec<VersionedValue<Vec<u8>>>> {
        self.data.get(key)
    }
}

impl InMemoryKvStore {
    #[inline]
    fn visible_value(
        &self,
        key: &[u8],
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Option<&Vec<u8>> {
        self.data
            .get(key)
            .and_then(|versions| visible_version(versions, snapshot_id, committed_ids))
    }

    fn check_transaction(&self, id: u64) -> Result<(), OxidbError> {
        if id != 0 && (self.committed.contains(&id) || self.retired_uncommitted.contains(&id)) {
            return Err(OxidbError::Transaction("Transaction ID has already been retired".into()));
        }
        Ok(())
    }
}

impl KeyValueStore<Vec<u8>, Vec<u8>> for InMemoryKvStore {
    fn put(
        &mut self,
        key: Vec<u8>,
        value: Vec<u8>,
        transaction: &Transaction,
        _lsn: Lsn, // Added _lsn, unused in this implementation
    ) -> Result<(), OxidbError> {
        let id = transaction.id.0;
        self.check_transaction(id)?;
        let versions = self.data.entry(key).or_default();
        if id == 0 {
            // Vacant rows cannot conflict; occupied rows remain unmodified
            // until their physical decisions have all been verified.
            check_autocommit_barrier(versions, &self.committed)?;
            versions.clear();
        } else {
            for version in versions.iter_mut().rev() {
                if version.expired_tx_id.is_none() {
                    version.expired_tx_id = Some(id);
                    break;
                }
            }
        }

        let new_version =
            VersionedValue { value, created_tx_id: transaction.id.0, expired_tx_id: None }; // Use .0
        versions.push(new_version);
        Ok(())
    }

    fn get(
        &self,
        key: &Vec<u8>,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Option<Vec<u8>>, OxidbError> {
        Ok(self.visible_value(key, snapshot_id, committed_ids).cloned())
    }

    fn delete(
        &mut self,
        key: &Vec<u8>,
        transaction: &Transaction,
        _lsn: Lsn, // _lsn is unused in InMemoryKvStore but required by trait
        committed_ids: &HashSet<u64>, // Added committed_ids
    ) -> Result<bool, OxidbError> {
        let id = transaction.id.0;
        self.check_transaction(id)?;
        let Some(versions) = self.data.get_mut(key) else {
            return Ok(false);
        };
        if id == 0 {
            check_autocommit_barrier(versions, &self.committed)?;
            let was_present = visible_version(versions, 0, &self.committed).is_some();
            self.data.remove(key);
            return Ok(was_present);
        }
        check_delete_conflicts(versions, id, committed_ids)?;
        Ok(expire_visible_versions(versions, id, committed_ids))
    }

    #[inline]
    fn contains_key(
        &self,
        key: &Vec<u8>,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<bool, OxidbError> {
        Ok(self.visible_value(key, snapshot_id, committed_ids).is_some())
    }

    fn checkpoint(&self) -> Result<(), OxidbError> {
        // No file or physical log is owned by this volatile backend.
        Ok(())
    }
    fn supports_physical_decisions(&self) -> bool {
        true
    }

    fn log_wal_entry(&mut self, entry: &WalEntry) -> Result<(), OxidbError> {
        let (id, aborted) = match entry {
            WalEntry::TransactionCommit { transaction_id, .. } => (*transaction_id, false),
            WalEntry::TransactionRollback { transaction_id, .. } => (*transaction_id, true),
            _ => {
                return Err(OxidbError::Transaction("Use store put/delete for data records".into()))
            }
        };
        if id == 0 {
            return Err(OxidbError::Transaction(
                "Transaction zero does not admit explicit decision markers".into(),
            ));
        }
        self.check_transaction(id)?;
        if aborted {
            self.retired_uncommitted.insert(id);
            discard_aborted_versions(&mut self.data, id);
        } else {
            self.committed.insert(id);
        }
        Ok(())
    }

    fn gc(&mut self, horizon: GcHorizon, committed_ids: &HashSet<u64>) -> Result<(), OxidbError> {
        let committed = &self.committed;
        reclaim_obsolete_versions(&mut self.data, horizon, |id| {
            committed.contains(&id) && committed_ids.contains(&id)
        });
        Ok(())
    }

    fn scan(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, OxidbError> {
        // Changed
        let mut results = Vec::new();
        for (key, version_vec) in &self.data {
            if let Some(_latest_version) = version_vec.last() {
                let mut best_candidate: Option<&VersionedValue<Vec<u8>>> = None;
                for version in version_vec.iter().rev() {
                    if version.expired_tx_id.is_none() {
                        best_candidate = Some(version);
                        break;
                    }
                }
                if best_candidate.is_none() && !version_vec.is_empty() {
                    // No action if all expired for now
                }
                if let Some(visible_version) = best_candidate {
                    results.push((key.clone(), visible_version.value.clone()));
                }
            }
        }
        Ok(results)
    }

    fn scan_visible(
        &self,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, OxidbError> {
        let mut results = Vec::new();
        for key in self.data.keys() {
            if let Some(value) = self.get(key, snapshot_id, committed_ids)? {
                results.push((key.clone(), value));
            }
        }
        Ok(results)
    }

    fn get_schema(
        &self,
        schema_key: &Vec<u8>,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Option<crate::core::types::schema::Schema>, OxidbError> {
        match self.get(schema_key, snapshot_id, committed_ids)? {
            Some(bytes_ref) => {
                // Schema is assumed to be serialized directly (e.g., using serde_json)
                // not wrapped in DataType::Schema variant.
                match serde_json::from_slice(&bytes_ref) {
                    Ok(schema) => Ok(Some(schema)),
                    Err(e) => Err(OxidbError::Deserialization(format!(
                        "Failed to deserialize Schema for key {:?}: {}",
                        String::from_utf8_lossy(schema_key),
                        e
                    ))),
                }
            }
            None => Ok(None),
        }
    }
}
