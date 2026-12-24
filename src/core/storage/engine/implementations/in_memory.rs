// src/core/storage/engine/implementations/in_memory.rs
use crate::core::common::types::Lsn; // Added Lsn import
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::{
    append_delete, append_put, check_autocommit_barrier, check_delete_conflicts,
    discard_aborted_events, reclaim_obsolete_events, visible_value, GcHorizon, KeyValueStore,
    RowEvent,
};
use crate::core::storage::engine::wal::WalEntry;
use crate::core::transaction::Transaction;
use std::collections::{HashMap, HashSet}; // Added HashSet

#[derive(Debug, Default)] // Added Default
pub struct InMemoryKvStore {
    pub(super) data: HashMap<Vec<u8>, Vec<RowEvent<Vec<u8>>>>, // Made pub(super) for GC tests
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
    ) -> Option<&Vec<RowEvent<Vec<u8>>>> {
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
        self.data.get(key).and_then(|versions| visible_value(versions, snapshot_id, committed_ids))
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
        let events = self.data.entry(key).or_default();
        if id == 0 {
            check_autocommit_barrier(events, &self.committed)?;
        }
        append_put(events, id, value);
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
        let Some(events) = self.data.get(key) else {
            return Ok(false);
        };
        let was_present = if id == 0 {
            check_autocommit_barrier(events, &self.committed)?;
            visible_value(events, 0, &self.committed).is_some()
        } else {
            check_delete_conflicts(events, id, committed_ids, &self.committed)?;
            visible_value(events, id, committed_ids).is_some()
        };
        append_delete(&mut self.data, key, id);
        Ok(was_present)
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
            discard_aborted_events(&mut self.data, id);
        } else {
            self.committed.insert(id);
        }
        Ok(())
    }

    fn gc(&mut self, horizon: GcHorizon, committed_ids: &HashSet<u64>) -> Result<(), OxidbError> {
        let committed = &self.committed;
        reclaim_obsolete_events(&mut self.data, horizon, |id| {
            committed.contains(&id) && committed_ids.contains(&id)
        });
        Ok(())
    }

    fn scan(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, OxidbError> {
        Ok(self
            .data
            .iter()
            .filter_map(|(key, events)| {
                events.last().and_then(RowEvent::value).map(|value| (key.clone(), value.clone()))
            })
            .collect())
    }

    fn scan_visible(
        &self,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, OxidbError> {
        Ok(self
            .borrowed_visible_rows(snapshot_id, committed_ids)?
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect())
    }

    #[inline]
    fn borrowed_visible_value(
        &self,
        key: &Vec<u8>,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Option<&Vec<u8>>, OxidbError> {
        Ok(self.visible_value(key, snapshot_id, committed_ids))
    }

    fn borrowed_visible_rows<'a>(
        &'a self,
        snapshot_id: u64,
        committed_ids: &'a HashSet<u64>,
    ) -> Result<impl Iterator<Item = (&'a Vec<u8>, &'a Vec<u8>)> + Clone + 'a, OxidbError>
    where
        Self: Sized,
        Vec<u8>: 'a,
    {
        Ok(self.data.iter().filter_map(move |(key, events)| {
            visible_value(events, snapshot_id, committed_ids).map(|value| (key, value))
        }))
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
