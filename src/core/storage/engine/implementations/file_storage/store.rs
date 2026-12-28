use crate::core::storage::engine::traits::{
    append_delete, append_put, check_autocommit_barrier, check_delete_conflicts,
    discard_aborted_events, reclaim_obsolete_events, visible_value, GcHorizon,
};
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
// Required by QueryExecutor for the store it holds.

use crate::core::common::types::Lsn; // Added Lsn
use crate::core::common::OxidbError;
use crate::core::storage::engine::lease::WriterLease;
use crate::core::storage::engine::traits::{KeyValueStore, RawRows, RowEvent};
use crate::core::storage::engine::wal::WalWriter;
use crate::core::transaction::Transaction;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use super::checkpoint;
use super::persistence; // For load_data_from_disk, save_data_to_disk (will be pub(super))
use super::recovery; // For replay_wal_into_cache (will be pub(super))

/// Outstanding synced physical data records, including mutations that
/// produce no cache entry. One writer needs no heap allocation; overlapping
/// legacy transaction IDs spill into reusable scratch.
#[derive(Debug, Default)]
struct PendingDecisions {
    first: Option<NonZeroU64>,
    overlapping: Option<HashSet<NonZeroU64>>,
}

impl PendingDecisions {
    fn is_empty(&self) -> bool {
        self.first.is_none() && self.overlapping.as_ref().is_none_or(HashSet::is_empty)
    }

    fn record(&mut self, id: NonZeroU64) {
        if self.first == Some(id) {
            return;
        }
        if self.is_empty() {
            self.first = Some(id);
        } else {
            self.overlapping.get_or_insert_with(HashSet::new).insert(id);
        }
    }

    fn settle(&mut self, id: NonZeroU64) {
        if self.first == Some(id) {
            self.first = None;
        } else if let Some(ids) = &mut self.overlapping {
            // Do not promote a surviving ID by scanning the set: retirement
            // must remain bounded even with arbitrarily ordered decisions.
            ids.remove(&id);
        }
    }
}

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
/// explicit repair or migration. The one exception is a leased WAL that ends
/// in a record which a crash left unfinished: see
/// [`Self::remove_unfinished_record`].
#[derive(Debug)]
pub struct SimpleFileKvStore {
    pub(super) file_path: PathBuf, // Made pub(super) for access from persistence/recovery
    pub(super) cache: HashMap<Vec<u8>, Vec<RowEvent<Vec<u8>>>>, // pub(super)
    // Keep the writer private: append_wal must observe every synced record.
    wal_writer: WalWriter,
    committed: HashSet<u64>,
    retired_uncommitted: HashSet<u64>,
    pending: PendingDecisions,
    wal_healthy: AtomicBool,
    next_recovered_lsn: u64,
    checkpoint_highest_tx: u64,
    /// Where a leased WAL has to be cut before it accepts records again.
    unfinished_from: Option<u64>,
    removed_bytes: u64,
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
            visible_value(versions, snapshot_id, committed_ids).map(|value| (key, value))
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
        if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("tmp")) {
            return Err(OxidbError::Storage("Database aliases checkpoint staging".into()));
        }
        // Earlier writers dropped a non-UTF-8 extension. Never silently
        // switch log identities if the old writer may have left a log.
        if path.extension().is_some_and(|ext| ext.to_str().is_none())
            && path.with_extension("wal").try_exists()?
        {
            return Err(OxidbError::Storage("Ambiguous historical WAL path".into()));
        }
        let path_buf = path.to_owned();
        let wal_writer = WalWriter::new(path);
        let wal_file_path = wal_writer.path();
        let mut cache = HashMap::new();
        let mut loaded_watermark = None;
        if strict {
            if let Some(parent) = path_buf.parent() {
                if let Some(ckpt) = checkpoint::load_checkpoint_if_present(parent)? {
                    loaded_watermark = Some(ckpt.watermark);
                    cache.reserve(ckpt.entries.len());
                    for (key, value) in ckpt.entries {
                        cache.insert(
                            key,
                            vec![RowEvent::put(ckpt.watermark.latest_committed_tx, value)],
                        );
                    }
                }
            }
        } else if sql_legacy {
            persistence::load_sql_data_from_disk(&path_buf, &mut cache)?;
            match std::fs::symlink_metadata(wal_file_path) {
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
            persistence::load_data_from_disk(&path_buf, wal_file_path, &mut cache)?;
        }
        let recovered =
            recovery::replay_wal_into_cache(&mut cache, wal_file_path, strict, loaded_watermark)?;

        Ok(Self {
            file_path: path_buf,
            cache,
            wal_writer,
            committed: recovered.committed,
            retired_uncommitted: recovered.retired_uncommitted,
            // Recovery already retires abandoned IDs; none remain live.
            pending: PendingDecisions::default(),
            wal_healthy: AtomicBool::new(!recovered.invalid_tail),
            next_recovered_lsn: recovered.next_lsn,
            checkpoint_highest_tx: loaded_watermark.map_or(0, |w| w.highest_tx_id),
            unfinished_from: recovered.unfinished_from,
            removed_bytes: 0,
            lease: None,
            preserve_on_drop: false,
        })
    }

    /// Read a detached reviewed legacy snapshot without opening a writer.
    pub(crate) fn read_reviewed_legacy_snapshot(path: &Path) -> Result<RawRows, OxidbError> {
        persistence::read_reviewed_snapshot(path)
    }
    /// Versioned profile retains the entire physical WAL and holds the writer
    /// lease for its lifetime. It never opens a legacy checkpoint. The caller
    /// validates the rows and then calls [`Self::remove_unfinished_record`];
    /// until then a WAL that a crash cut short refuses every write.
    pub(crate) fn open_wal_only(path: &Path, lease: WriterLease) -> Result<Self, OxidbError> {
        if path.exists() || path.with_extension("tmp").exists() {
            return Err(OxidbError::Storage(
                "Transactional profile does not admit a legacy checkpoint".into(),
            ));
        }
        let mut store = Self::new_with_mode(path, true, false)?;
        store.lease = Some(lease);
        if !store.wal_healthy.load(Ordering::Acquire) && store.unfinished_from.is_none() {
            return Err(OxidbError::Storage("Transactional profile requires a healthy WAL".into()));
        }
        if let Some(parent) = path.parent() {
            checkpoint::cleanup_staging_files(parent)?;
        }
        Ok(store)
    }

    /// Cut a record that a crash left unfinished off the end of the leased WAL.
    /// It was never acknowledged, and the WAL is healthy without it.
    pub(crate) fn remove_unfinished_record(&mut self) -> Result<(), OxidbError> {
        if let (Some(start), Some(_)) = (self.unfinished_from, &self.lease) {
            self.wal_writer.close_handle();
            let wal = std::fs::OpenOptions::new().write(true).open(self.wal_writer.path())?;
            let length = wal.metadata()?.len();
            wal.set_len(start)?;
            wal.sync_all()?;
            self.removed_bytes = length - start;
            self.unfinished_from = None;
            self.wal_healthy.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub(crate) const fn removed_bytes(&self) -> u64 {
        self.removed_bytes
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

    #[cfg(test)]
    pub(crate) fn close_wal_handle_for_test(&self) {
        self.wal_writer.close_handle();
    }

    /// Write a crash-safe checkpoint and rotate the WAL for a leased profile.
    pub(crate) fn checkpoint_leased(
        &mut self,
    ) -> Result<checkpoint::WrittenCheckpoint, OxidbError> {
        if self.lease.is_none() {
            return Err(OxidbError::NotImplemented {
                feature: "Leased checkpoint requires an exclusive writer lease".into(),
            });
        }
        if !self.wal_healthy.load(Ordering::Acquire) || self.unfinished_from.is_some() {
            return Err(OxidbError::Storage(
                "WAL is unhealthy; checkpointing requires successful recovery or repair".into(),
            ));
        }
        if !self.pending.is_empty() {
            return Err(OxidbError::Transaction(
                "Cannot checkpoint while physical transaction decisions are pending".into(),
            ));
        }
        let profile_dir = self
            .file_path
            .parent()
            .ok_or_else(|| OxidbError::Storage("Missing writer profile path".into()))?;
        let latest_committed_tx = self.committed.iter().copied().max().unwrap_or(0);
        let highest_tx_id = self
            .committed
            .iter()
            .chain(&self.retired_uncommitted)
            .copied()
            .max()
            .unwrap_or(0)
            .max(self.checkpoint_highest_tx);
        let watermark = checkpoint::CheckpointWatermark {
            base_lsn: self.next_recovered_lsn,
            latest_committed_tx,
            highest_tx_id,
        };
        self.wal_writer.close_handle();
        let written = match checkpoint::write_leased_checkpoint(
            profile_dir,
            self.wal_writer.path(),
            &self.cache,
            &self.committed,
            watermark,
        ) {
            Ok(written) => written,
            Err(err) => {
                self.wal_healthy.store(false, Ordering::Release);
                return Err(err);
            }
        };
        // Compact in-memory history while preserving exact visibility and watermarks.
        let mut compacted = HashMap::with_capacity(written.live_entries);
        for (key, versions) in &self.cache {
            if let Some(value) = visible_value(versions, 0, &self.committed) {
                compacted
                    .insert(key.clone(), vec![RowEvent::put(latest_committed_tx, value.clone())]);
            }
        }
        self.cache = compacted;
        self.committed.clear();
        if latest_committed_tx > 0 {
            self.committed.insert(latest_committed_tx);
        }
        self.retired_uncommitted.clear();
        if highest_tx_id > latest_committed_tx {
            self.retired_uncommitted.insert(highest_tx_id);
        }
        self.checkpoint_highest_tx = highest_tx_id;
        Ok(written)
    }

    pub(crate) fn verify_observed_wal(
        &self,
        observed: &recovery::ObservedWal,
    ) -> Result<(), OxidbError> {
        self.observer_profile_path()?;
        if observed.next_lsn() != self.next_recovered_lsn
            || observed.latest_committed() != self.committed.iter().copied().max().unwrap_or(0)
            || observed.visible_rows().count() != self.visible_rows(0, &self.committed).count()
            || !observed.visible_rows().all(|(key, value)| {
                self.cache
                    .get(key)
                    .and_then(|versions| visible_value(versions, 0, &self.committed))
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
        self.save_checkpoint(false)
    }

    fn save_checkpoint(&self, restart_log: bool) -> Result<(), OxidbError> {
        if !self.wal_healthy.load(Ordering::Acquire) {
            return Err(OxidbError::Storage(
                "WAL is unhealthy; checkpointing requires successful recovery or repair".into(),
            ));
        }
        if !self.pending.is_empty() {
            return Err(OxidbError::Transaction(
                "Cannot checkpoint while physical transaction decisions are pending".into(),
            ));
        }
        if self.lease.is_some() {
            return Ok(());
        }
        self.wal_writer.close_handle();
        let result = persistence::save_data_to_disk(
            &self.file_path,
            &self.cache,
            &self.committed,
            restart_log,
        );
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
            && (transaction_id <= self.checkpoint_highest_tx
                || self.committed.contains(&transaction_id)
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
        if let Some(id) = NonZeroU64::new(transaction_id) {
            match entry {
                WalEntry::Put { .. } | WalEntry::Delete { .. } => self.pending.record(id),
                WalEntry::TransactionCommit { .. } | WalEntry::TransactionRollback { .. } => {
                    self.pending.settle(id);
                }
            }
        }
        if self.lease.is_some() {
            self.next_recovered_lsn = lsn + 1;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn pending_decisions_for_test(&self) -> (usize, usize) {
        (
            usize::from(self.pending.first.is_some())
                + self.pending.overlapping.as_ref().map_or(0, HashSet::len),
            self.pending.overlapping.as_ref().map_or(0, HashSet::capacity),
        )
    }

    #[cfg(test)]
    pub(crate) fn decision_capacity_for_test(&self) -> (usize, usize, usize, usize) {
        (
            self.committed.len(),
            self.committed.capacity(),
            self.retired_uncommitted.len(),
            self.retired_uncommitted.capacity(),
        )
    }

    #[cfg(test)]
    pub(crate) fn get_cache_for_test(&self) -> &HashMap<Vec<u8>, Vec<RowEvent<Vec<u8>>>> {
        &self.cache
    }

    #[cfg(test)]
    pub(crate) fn replace_cache_entry_for_test(
        &mut self,
        key: Vec<u8>,
        versions: Vec<RowEvent<Vec<u8>>>,
    ) -> Option<Vec<RowEvent<Vec<u8>>>> {
        self.cache.insert(key, versions)
    }

    #[cfg(test)]
    pub(crate) fn get_cache_entry_for_test(
        &self,
        key: &Vec<u8>,
    ) -> Option<&Vec<RowEvent<Vec<u8>>>> {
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
        let id = transaction.id.0;
        if id == 0 {
            if let Some(versions) = self.cache.get(&key) {
                check_autocommit_barrier(versions, &self.committed)?;
            }
        }
        use crate::core::storage::engine::wal::WalEntry;
        // The synchronous append only borrows the entry. Publish the same
        // owned buffers after it succeeds, without cloning them for the WAL.
        let wal_entry = WalEntry::Put { lsn, transaction_id: id, key, value };
        self.append_wal(&wal_entry)?;
        let WalEntry::Put { key, value, .. } = wal_entry else {
            unreachable!("constructed a Put record above");
        };
        append_put(self.cache.entry(key).or_default(), id, value);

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

    #[inline]
    fn borrowed_visible_value(
        &self,
        key: &Vec<u8>,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Option<&Vec<u8>>, OxidbError> {
        Ok(self
            .cache
            .get(key)
            .and_then(|versions| visible_value(versions, snapshot_id, committed_ids)))
    }

    fn delete(
        &mut self,
        key: &Vec<u8>,
        transaction: &Transaction,
        lsn: Lsn,
        committed_ids: &HashSet<u64>, // Added committed_ids
    ) -> Result<bool, OxidbError> {
        let id = transaction.id.0;
        let was_present = if let Some(events) = self.cache.get(key) {
            if id == 0 {
                check_autocommit_barrier(events, &self.committed)?;
                visible_value(events, 0, &self.committed).is_some()
            } else {
                check_delete_conflicts(events, id, committed_ids, &self.committed)?;
                visible_value(events, id, committed_ids).is_some()
            }
        } else {
            false
        };
        let wal_entry = crate::core::storage::engine::wal::WalEntry::Delete {
            lsn,
            transaction_id: id,
            key: key.clone(),
        };
        self.append_wal(&wal_entry)?;

        append_delete(&mut self.cache, key, id);
        Ok(was_present)
    }

    #[inline]
    fn contains_key(
        &self,
        key: &Vec<u8>,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<bool, OxidbError> {
        Ok(self.borrowed_visible_value(key, snapshot_id, committed_ids)?.is_some())
    }

    fn checkpoint(&self) -> Result<(), OxidbError> {
        self.save_checkpoint(true)
    }

    fn recovered_transactions(&self) -> (Vec<u64>, u64) {
        let high = self
            .committed
            .iter()
            .chain(&self.retired_uncommitted)
            .copied()
            .max()
            .unwrap_or(0)
            .max(self.checkpoint_highest_tx);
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
                discard_aborted_events(&mut self.cache, *transaction_id);
            }
            _ => {}
        }
        Ok(())
    }

    fn gc(&mut self, horizon: GcHorizon, committed_ids: &HashSet<u64>) -> Result<(), OxidbError> {
        if !self.wal_healthy.load(Ordering::Acquire) {
            return Err(OxidbError::Storage(
                "WAL is unhealthy; reclamation requires successful recovery or repair".into(),
            ));
        }
        let committed = &self.committed;
        reclaim_obsolete_events(&mut self.cache, horizon, |id| {
            committed.contains(&id) && committed_ids.contains(&id)
        });
        Ok(())
    }

    fn scan(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, OxidbError>
    where
        Vec<u8>: Clone, // K: Clone
        Vec<u8>: Clone, // V: Clone
    {
        Ok(self
            .cache
            .iter()
            .filter_map(|(key, events)| {
                events.last().and_then(RowEvent::value).map(|value| (key.clone(), value.clone()))
            })
            .collect())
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
