use crate::core::storage::engine::traits::{
    check_delete_conflicts, discard_aborted_versions, expire_visible_versions, visible_version,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
// Required by QueryExecutor for the store it holds.

use crate::core::common::types::Lsn; // Added Lsn
use crate::core::common::OxidbError;
use crate::core::storage::engine::lease::WriterLease;
use crate::core::storage::engine::traits::{KeyValueStore, VersionedValue};
use crate::core::storage::engine::wal::WalWriter;
use crate::core::transaction::Transaction;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use super::persistence; // For load_data_from_disk, save_data_to_disk (will be pub(super))
use super::recovery; // For replay_wal_into_cache (will be pub(super))

/// Legacy physical storage for a single, exclusively owned database/WAL pair.
///
/// The caller must prevent concurrent opens for writing and serialize all
/// checkpoint calls, including calls sharing an immutable reference. This
/// type does not acquire an interprocess lease. A nonzero transaction ID is
/// retired after its terminal marker, or after recovery discards its
/// abandoned writes. Reuse is admissible only in a fresh WAL epoch after a
/// successfully removed WAL and complete termination of the prior owner.
/// The checkpoint contains committed rows, not historical transaction IDs.
/// Legacy snapshot readers still supply their committed-ID sets explicitly;
/// this low-level contract does not establish SQL transaction correctness.
///
/// A readable valid prefix with an invalid WAL tail is intentionally
/// nonwritable and noncheckpointable. Original bytes must be retained for
/// explicit repair or migration.
#[derive(Debug)]
pub struct SimpleFileKvStore {
    pub(super) file_path: PathBuf, // Made pub(super) for access from persistence/recovery
    pub(super) cache: HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>>, // pub(super)
    pub(super) wal_writer: WalWriter, // pub(super)
    committed: HashSet<u64>,
    retired_uncommitted: HashSet<u64>,
    wal_healthy: AtomicBool,
    next_recovered_lsn: u64,
    lease: Option<WriterLease>,
    preserve_on_drop: bool,
}

impl SimpleFileKvStore {
    /// Borrow visible rows from the existing authority without cloning the
    /// full store. The caller retains the read guard for this iterator.
    pub(crate) fn visible_rows<'a>(
        &'a self,
        snapshot_id: u64,
        committed_ids: &'a HashSet<u64>,
    ) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + Clone + 'a {
        self.borrow_visible(snapshot_id, committed_ids)
            .map(|(key, value)| (key.as_slice(), value.as_slice()))
    }

    fn borrow_visible<'a>(
        &'a self,
        snapshot_id: u64,
        committed_ids: &'a HashSet<u64>,
    ) -> impl Iterator<Item = (&'a Vec<u8>, &'a Vec<u8>)> + Clone + 'a {
        self.cache.iter().filter_map(move |(key, versions)| {
            visible_version(versions, snapshot_id, committed_ids).map(|value| (key, value))
        })
    }
    /// Creates a new `SimpleFileKvStore` instance.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, OxidbError> {
        Self::new_with_mode(path.as_ref(), false, false)
    }

    pub(crate) fn open_legacy_sql(path: &Path) -> Result<Self, OxidbError> {
        Self::new_with_mode(path, false, true)
    }

    fn new_with_mode(path: &Path, strict: bool, sql_legacy: bool) -> Result<Self, OxidbError> {
        // Changed
        let path_buf = path.to_path_buf();

        let mut wal_file_path = path_buf.clone();
        let original_extension = wal_file_path.extension().map(std::ffi::OsStr::to_os_string);
        if let Some(ext) = original_extension {
            let mut new_ext = ext;
            new_ext.push(".wal");
            wal_file_path.set_extension(new_ext);
        } else {
            wal_file_path.set_extension("wal");
        }

        // WalWriter::new itself isn't fallible in the original code.
        // If it needs to create files or directories that can fail, it should return Result.
        // For now, assuming it works as originally designed.
        // wal_file_path is derived above and used for recovery and loading.
        // The SimpleFileKvStore's own WalWriter will also derive an identical path from path_buf.
        let wal_writer = WalWriter::new(&path_buf); // This WalWriter is from core::storage::engine::wal
        let mut cache = HashMap::new();

        // load_data_from_disk and replay_wal_into_cache still need the explicitly derived wal_file_path
        // because they operate before the store's wal_writer might have created its file.
        if sql_legacy {
            persistence::load_sql_data_from_disk(&path_buf, &mut cache)?;
            match std::fs::symlink_metadata(&wal_file_path) {
                Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
                Ok(_) => {
                    return Err(OxidbError::Storage(
                        "Legacy SQL WAL requires a regular file".into(),
                    ))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            persistence::load_data_from_disk(&path_buf, &wal_file_path, &mut cache)?;
        }
        let recovered = recovery::replay_wal_into_cache(&mut cache, &wal_file_path, strict)?;

        Ok(Self {
            file_path: path_buf,
            cache,
            wal_writer,
            committed: recovered.committed,
            retired_uncommitted: recovered.retired_uncommitted,
            wal_healthy: AtomicBool::new(!recovered.invalid_tail),
            next_recovered_lsn: recovered.next_lsn,
            lease: None,
            preserve_on_drop: false,
        })
    }

    /// Read a detached reviewed legacy snapshot without opening a writer.
    pub(crate) fn read_reviewed_legacy_snapshot(
        path: &Path,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, OxidbError> {
        persistence::read_reviewed_snapshot(path)
    }
    /// Versioned profile retains the entire physical WAL and holds the writer
    /// lease for its lifetime. It never opens a legacy checkpoint.
    pub(crate) fn open_wal_only(path: &Path, lease: WriterLease) -> Result<Self, OxidbError> {
        if path.exists() || path.with_extension("tmp").exists() {
            return Err(OxidbError::Storage(
                "Transactional profile does not admit a legacy checkpoint".into(),
            ));
        }
        let mut store = Self::new_with_mode(path, true, false)?;
        store.lease = Some(lease);
        if !store.wal_healthy.load(Ordering::Acquire) {
            return Err(OxidbError::Storage("Transactional profile requires a healthy WAL".into()));
        }
        Ok(store)
    }

    /// Only the live leased and healthy physical writer may attest a prefix.
    pub(crate) fn observer_profile_path(&self) -> Result<&Path, OxidbError> {
        if self.lease.is_none() || !self.wal_healthy.load(Ordering::Acquire) {
            return Err(OxidbError::Storage(
                "Snapshot receipt requires a healthy leased writer".into(),
            ));
        }
        self.file_path
            .parent()
            .ok_or_else(|| OxidbError::Storage("Missing writer profile path".into()))
    }

    /// Settle the existing prefix under the writer lease, including a physical
    /// decision recovered after an earlier uncertain sync. Failure must not
    /// produce a receipt or permit another physical write on this handle.
    pub(crate) fn sync_receipt_wal(&self, file: &std::fs::File) -> Result<(), OxidbError> {
        self.observer_profile_path()?;
        if let Err(error) = file.sync_all() {
            self.wal_healthy.store(false, Ordering::Release);
            return Err(error.into());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fail_next_wal_sync_for_test(&self) {
        self.wal_writer.fail_next_sync_for_test();
    }

    pub(crate) fn verify_observed_wal(
        &self,
        observed: &recovery::ObservedWal,
    ) -> Result<(), OxidbError> {
        self.observer_profile_path()?;
        if observed.next_lsn() != self.next_recovered_lsn
            || observed.committed() != &self.committed
            || observed.visible_rows().count() != self.visible_rows(0, &self.committed).count()
            || !observed.visible_rows().all(|(key, value)| {
                self.cache
                    .get(key)
                    .and_then(|versions| visible_version(versions, 0, &self.committed))
                    .is_some_and(|actual| actual.as_slice() == value)
            })
        {
            return Err(OxidbError::Storage(
                "Captured WAL differs from acknowledged writer state".into(),
            ));
        }
        Ok(())
    }

    pub(crate) const fn recovered_lsn(&self) -> u64 {
        self.next_recovered_lsn
    }
    #[must_use]
    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    /// Persists the current state of the cache to disk.
    /// This is equivalent to the old `save_to_disk` method.
    pub fn persist(&self) -> Result<(), OxidbError> {
        // Changed
        if !self.wal_healthy.load(Ordering::Acquire) {
            return Err(OxidbError::Storage(
                "WAL is unhealthy; checkpointing requires successful recovery or repair".into(),
            ));
        }
        let committed = |id| id == 0 || self.committed.contains(&id);
        if self.cache.values().flatten().any(|version| {
            !committed(version.created_tx_id)
                || version.expired_tx_id.is_some_and(|id| !committed(id))
        }) {
            return Err(OxidbError::Transaction(
                "Cannot checkpoint while physical transaction decisions are pending".into(),
            ));
        }
        if self.lease.is_some() {
            return Ok(());
        }
        let result = persistence::save_data_to_disk(&self.file_path, &self.cache, &self.committed);
        if result.is_err() {
            self.wal_healthy.store(false, Ordering::Release);
        }
        result
    }

    fn append_wal(
        &mut self,
        entry: &crate::core::storage::engine::wal::WalEntry,
    ) -> Result<(), OxidbError> {
        if !self.wal_healthy.load(Ordering::Acquire) {
            return Err(OxidbError::Storage(
                "WAL is unhealthy; writes require successful recovery or repair".into(),
            ));
        }
        use crate::core::storage::engine::wal::WalEntry;
        let transaction_id = match entry {
            WalEntry::Put { transaction_id, .. }
            | WalEntry::Delete { transaction_id, .. }
            | WalEntry::TransactionCommit { transaction_id, .. }
            | WalEntry::TransactionRollback { transaction_id, .. } => *transaction_id,
        };
        if transaction_id != 0
            && (self.committed.contains(&transaction_id)
                || self.retired_uncommitted.contains(&transaction_id))
        {
            return Err(OxidbError::Transaction(
                "Physical transaction ID has already been retired".into(),
            ));
        }
        let lsn = match entry {
            WalEntry::Put { lsn, .. }
            | WalEntry::Delete { lsn, .. }
            | WalEntry::TransactionCommit { lsn, .. }
            | WalEntry::TransactionRollback { lsn, .. } => *lsn,
        };
        if self.lease.is_some()
            && (transaction_id == 0
                || lsn < self.next_recovered_lsn
                || lsn == u64::MAX
                || (lsn == u64::MAX - 1
                    && matches!(entry, WalEntry::Put { .. } | WalEntry::Delete { .. })))
        {
            return Err(OxidbError::Transaction(
                "Invalid physical authority LSN or transaction ID".into(),
            ));
        }
        if let Err(error) = self.wal_writer.log_entry(entry) {
            // A failed write or sync may already have changed the bytes on disk.
            // Retain the WAL rather than overwrite that uncertain recovery state.
            self.wal_healthy.store(false, Ordering::Release);
            return Err(error);
        }
        if self.lease.is_some() {
            self.next_recovered_lsn = lsn + 1;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn get_cache_for_test(&self) -> &HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>> {
        &self.cache
    }

    #[cfg(test)]
    pub(crate) fn replace_cache_entry_for_test(
        &mut self,
        key: Vec<u8>,
        versions: Vec<VersionedValue<Vec<u8>>>,
    ) -> Option<Vec<VersionedValue<Vec<u8>>>> {
        self.cache.insert(key, versions)
    }

    #[cfg(test)]
    pub(crate) fn get_cache_entry_for_test(
        &self,
        key: &Vec<u8>,
    ) -> Option<&Vec<VersionedValue<Vec<u8>>>> {
        self.cache.get(key)
    }
}

impl KeyValueStore<Vec<u8>, Vec<u8>> for SimpleFileKvStore {
    fn put(
        &mut self,
        key: Vec<u8>,
        value: Vec<u8>,
        transaction: &Transaction,
        lsn: Lsn, // Added lsn parameter
    ) -> Result<(), OxidbError> {
        let wal_entry = crate::core::storage::engine::wal::WalEntry::Put {
            lsn,
            transaction_id: transaction.id.0, // Ensure .0 is used for u64 WalEntry field
            key: key.clone(),
            value: value.clone(),
        };
        self.append_wal(&wal_entry)?; // Reverted to log_entry

        let versions = self.cache.entry(key.clone()).or_default(); // ensure key is cloned for cache entry
                                                                   // Correctly iterate and update existing versions if necessary, then add new one.
                                                                   // This simplified logic just adds; proper MVCC put would mark previous version of this tx expired.
                                                                   // For the purpose of this store, let's assume QueryExecutor handles versioning logic before calling put,
                                                                   // or that put is for new keys / overwriting is fine for some interpretation.
                                                                   // However, typical MVCC store.put would handle version chain updates.
                                                                   // The provided code snippet for put seems to be an attempt at this.
                                                                   // Let's refine it based on typical MVCC: mark latest version by this tx as expired, then add new.
                                                                   // Or, if it's a new value for a key, ensure old values by *other* txs are handled by QueryExecutor's get logic.
                                                                   // The current test failure is about WAL count, so focusing on removing any auto-commit WAL logic from here.

        // Preserving the existing MVCC cache logic from the file, assuming it's intended:
        for version in versions.iter_mut().rev() {
            if version.created_tx_id == transaction.id.0 && version.expired_tx_id.is_none() {
                // Found unexpired version from same tx
                version.expired_tx_id = Some(transaction.id.0); // Expire it
                break;
            }
        }
        // Add the new version
        let new_version =
            VersionedValue { value, created_tx_id: transaction.id.0, expired_tx_id: None };
        versions.push(new_version);

        // Removed the TransactionCommit logging for auto-commit from here.
        // That should be handled by QueryExecutor/TransactionManager.

        Ok(())
    }

    fn get(
        &self,
        key: &Vec<u8>,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Option<Vec<u8>>, OxidbError> {
        Ok(self.borrowed_visible_value(key, snapshot_id, committed_ids)?.cloned())
    }

    fn borrowed_visible_value(
        &self,
        key: &Vec<u8>,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Option<&Vec<u8>>, OxidbError> {
        Ok(self
            .cache
            .get(key)
            .and_then(|versions| visible_version(versions, snapshot_id, committed_ids)))
    }

    fn delete(
        &mut self,
        key: &Vec<u8>,
        transaction: &Transaction,
        lsn: Lsn,
        committed_ids: &HashSet<u64>, // Added committed_ids
    ) -> Result<bool, OxidbError> {
        if let Some(versions) = self.cache.get(key) {
            check_delete_conflicts(versions, transaction.id.0, committed_ids)?;
        }
        let wal_entry = crate::core::storage::engine::wal::WalEntry::Delete {
            lsn,
            transaction_id: transaction.id.0,
            key: key.clone(),
        };
        self.append_wal(&wal_entry)?;

        Ok(self.cache.get_mut(key).is_some_and(|versions| {
            expire_visible_versions(versions, transaction.id.0, committed_ids)
        }))
    }

    fn contains_key(
        &self,
        key: &Vec<u8>,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<bool, OxidbError> {
        // Reuse get visibility semantics; return presence without exposing data
        self.get(key, snapshot_id, committed_ids).map(|opt| opt.is_some())
    }

    fn checkpoint(&self) -> Result<(), OxidbError> {
        self.persist()
    }

    fn recovered_transactions(&self) -> (Vec<u64>, u64) {
        let high =
            self.committed.iter().chain(&self.retired_uncommitted).copied().max().unwrap_or(0);
        (self.committed.iter().copied().collect(), high.saturating_add(1))
    }
    fn preserve_original_on_failed_open(&mut self) {
        self.preserve_on_drop = true;
    }
    fn supports_physical_decisions(&self) -> bool {
        true
    }

    fn log_wal_entry(
        &mut self,
        entry: &super::super::super::wal::WalEntry,
    ) -> Result<(), OxidbError> {
        use crate::core::storage::engine::wal::WalEntry;
        if matches!(
            entry,
            WalEntry::TransactionCommit { transaction_id: 0, .. }
                | WalEntry::TransactionRollback { transaction_id: 0, .. }
        ) {
            return Err(OxidbError::Transaction(
                "Transaction zero does not admit explicit decision markers".into(),
            ));
        }
        if matches!(entry, WalEntry::Put { .. } | WalEntry::Delete { .. }) {
            return Err(OxidbError::Transaction("Use store put/delete for data records".into()));
        }
        // A physical decision takes effect only after its marker has synced.
        self.append_wal(entry)?;
        match entry {
            WalEntry::TransactionCommit { transaction_id, .. } if *transaction_id != 0 => {
                self.committed.insert(*transaction_id);
            }
            WalEntry::TransactionRollback { transaction_id, .. } if *transaction_id != 0 => {
                self.retired_uncommitted.insert(*transaction_id);
                discard_aborted_versions(&mut self.cache, *transaction_id);
            }
            _ => {}
        }
        Ok(())
    }

    fn gc(&mut self, low_water_mark: u64, _committed_ids: &HashSet<u64>) -> Result<(), OxidbError> {
        // Remove versions that are fully obsolete: both the creator and expirer are committed
        // and the expiring transaction is at or below the low_water_mark.
        let mut keys_to_remove: Vec<Vec<u8>> = Vec::new();
        for (key, versions) in self.cache.iter_mut() {
            versions.retain(|v| {
                match v.expired_tx_id {
                    Some(expirer_tx) => {
                        let creator_committed =
                            self.committed.contains(&v.created_tx_id) || v.created_tx_id == 0;
                        let expirer_committed =
                            self.committed.contains(&expirer_tx) || expirer_tx == 0;
                        // Safe to drop if fully committed and expirer is not newer than the lowest active transaction
                        !(creator_committed && expirer_committed && expirer_tx <= low_water_mark)
                    }
                    None => true, // Keep latest live versions
                }
            });
            if versions.is_empty() {
                keys_to_remove.push(key.clone());
            }
        }
        for key in keys_to_remove {
            self.cache.remove(&key);
        }
        Ok(())
    }

    fn scan(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, OxidbError>
    where
        Vec<u8>: Clone, // K: Clone
        Vec<u8>: Clone, // V: Clone
    {
        let mut results = Vec::new();
        for (key, versions) in &self.cache {
            // Find the latest, non-expired version for this key.
            // This mimics the logic in `get` for snapshot_id = 0 (non-transactional read).
            for version in versions.iter().rev() {
                if version.expired_tx_id.is_none() {
                    // This is the latest live version of the key.
                    results.push((key.clone(), version.value.clone()));
                    break; // Move to the next key
                }
            }
        }
        Ok(results)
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
        Ok(self.borrow_visible(snapshot_id, committed_ids))
    }

    fn scan_visible(
        &self,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, OxidbError> {
        Ok(self
            .visible_rows(snapshot_id, committed_ids)
            .map(|(key, value)| (key.to_vec(), value.to_vec()))
            .collect())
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

impl Drop for SimpleFileKvStore {
    fn drop(&mut self) {
        // The leased profile recovers solely from its retained WAL.
        if self.lease.is_some() || self.preserve_on_drop {
            return;
        }
        // The save_data_to_disk function (now in persistence module) should handle WAL clearing.
        if let Err(e) = self.persist() {
            eprintln!("Error saving data to disk during drop: {e}");
        }
    }
}
