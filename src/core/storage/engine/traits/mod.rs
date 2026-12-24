// Assuming OxidbError will be defined in crate::core::common::error
// Adjust the path if error.rs is structured within a module e.g. crate::core::common::error::OxidbError
use crate::core::common::types::Lsn; // Added Lsn
use crate::core::common::OxidbError;
use crate::core::transaction::Transaction;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedValue<V> {
    pub value: V,
    pub created_tx_id: u64, // Transaction ID that created this version
    pub expired_tx_id: Option<u64>, // Transaction ID that "deleted" or superseded this version
                            // None means it's currently the latest/valid for its creation cohort
}

/// Resolve the newest version visible to this reader. Transaction zero denotes
/// legacy/autocommitted writes and always participates in the visible state.
pub(crate) fn visible_version<'a, V>(
    versions: &'a [VersionedValue<V>],
    snapshot_id: u64,
    committed_ids: &HashSet<u64>,
) -> Option<&'a V> {
    let visible = |id| transaction_visible(id, snapshot_id, committed_ids);
    versions
        .iter()
        .rev()
        .find(|version| {
            visible(version.created_tx_id) && !version.expired_tx_id.is_some_and(visible)
        })
        .map(|version| &version.value)
}

fn transaction_visible(id: u64, snapshot_id: u64, committed_ids: &HashSet<u64>) -> bool {
    id == 0 || id == snapshot_id || committed_ids.contains(&id)
}

/// Transaction zero is visible to every reader, so a successful write is a
/// permanent barrier across all earlier versions. Never destroy a pending
/// creator or expiration: only the store's physical decisions are authority.
pub(crate) fn check_autocommit_barrier<V>(
    versions: &[VersionedValue<V>],
    committed: &HashSet<u64>,
) -> Result<(), OxidbError> {
    let decided = |id| id == 0 || committed.contains(&id);
    if versions.iter().any(|version| {
        !decided(version.created_tx_id) || version.expired_tx_id.is_some_and(|id| !decided(id))
    }) {
        return Err(OxidbError::LockConflict {
            message: "Cannot autocommit a key with an undecided writer".into(),
        });
    }
    Ok(())
}

/// The legacy committed-set-only interface cannot distinguish an abandoned
/// writer from an active writer. Require explicit rollback before reusing
/// its row versions; never overwrite its still-undecided expiration.
pub(crate) fn check_delete_conflicts<V>(
    versions: &[VersionedValue<V>],
    transaction_id: u64,
    committed_ids: &HashSet<u64>,
) -> Result<(), OxidbError> {
    let visible = |id| transaction_visible(id, transaction_id, committed_ids);
    if versions.iter().any(|version| {
        !version.expired_tx_id.is_some_and(visible)
            && (!visible(version.created_tx_id) || version.expired_tx_id.is_some())
    }) {
        return Err(OxidbError::LockConflict {
            message: "Cannot delete a key with an undecided writer".into(),
        });
    }
    Ok(())
}

/// Delete the logical row rather than merely its newest physical version.
/// Call only after checking for conflicting writers, under the same store lock.
pub(crate) fn expire_visible_versions<V>(
    versions: &mut [VersionedValue<V>],
    transaction_id: u64,
    committed_ids: &HashSet<u64>,
) -> bool {
    let visible = |id| transaction_visible(id, transaction_id, committed_ids);
    let mut deleted = false;
    for version in versions.iter_mut().rev() {
        if visible(version.created_tx_id) && version.expired_tx_id.is_none() {
            version.expired_tx_id = Some(transaction_id);
            deleted = true;
        }
    }
    deleted
}

/// Retire aborted writes and expirations after a definitive rollback.
pub(crate) fn discard_aborted_versions<K, V>(
    rows: &mut std::collections::HashMap<K, Vec<VersionedValue<V>>>,
    transaction_id: u64,
) {
    rows.retain(|_, versions| {
        versions.retain_mut(|version| {
            if version.created_tx_id == transaction_id {
                return false;
            }
            if version.expired_tx_id == Some(transaction_id) {
                version.expired_tx_id = None;
            }
            true
        });
        !versions.is_empty()
    });
}

/// Caller-provided eligibility proof for garbage collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcHorizon {
    /// A frozen reader may still omit any committed nonzero transaction.
    /// Reclaim only versions invisible to every such view.
    ReadersMayBeActive,
    /// All earlier readers have finished, and future readers include every
    /// transaction in the supplied current committed set. Superseded row
    /// history may be reclaimed when physical decisions confirm that set.
    /// The caller must establish this under exclusive admission; a numeric transaction ID
    /// or an unregistered reader's absence is not evidence of quiescence.
    Quiescent,
}

/// Reclaim terminal, universally invisible row versions. While quiescent,
/// also discard superseded versions of a completely decided row; the current
/// committed view is then the only eligible starting point. An unresolved
/// decision can still be committed or rolled back, regardless of its ID.
pub(crate) fn reclaim_obsolete_versions<K, V>(
    rows: &mut std::collections::HashMap<K, Vec<VersionedValue<V>>>,
    horizon: GcHorizon,
    committed: impl Fn(u64) -> bool,
) {
    // Adjacent expired rows often share a terminal decision (e.g. a SQL
    // multi-row delete). Both decision sets are immutable for this scope.
    let mut last_decision = None;
    let mut settled = |id| {
        if id == 0 {
            return true;
        }
        if let Some((last_id, result)) = last_decision {
            if id == last_id {
                return result;
            }
        }
        let result = committed(id);
        last_decision = Some((id, result));
        result
    };
    rows.retain(|_, versions| {
        if horizon == GcHorizon::Quiescent && versions.len() > 1 {
            // A pending creator or expiration can change the visible row on
            // commit/rollback. An incomplete supplied decision set likewise
            // cannot authorize discarding older unexpired versions.
            let mut latest = None;
            let all_settled = versions.iter().enumerate().rev().all(|(index, version)| {
                if !settled(version.created_tx_id)
                    || version.expired_tx_id.is_some_and(|id| !settled(id))
                {
                    return false;
                }
                if latest.is_none() && version.expired_tx_id.is_none() {
                    latest = Some(index);
                }
                true
            });
            if all_settled {
                if let Some(index) = latest {
                    versions.swap(0, index);
                    versions.truncate(1);
                    // Keep a small reusable buffer for the next updates, but
                    // do not retain a history-sized metadata allocation.
                    const REUSABLE_VERSION_CAPACITY: usize = 4;
                    if versions.capacity() > REUSABLE_VERSION_CAPACITY {
                        versions.shrink_to(REUSABLE_VERSION_CAPACITY);
                    }
                    return true;
                }
                return false;
            }
        }
        versions.retain(|version| {
            let Some(expirer) = version.expired_tx_id else {
                return true;
            };
            // Transaction zero is visible to all snapshots. A version whose
            // creator also expired it can never satisfy the visibility test.
            // Other expirations may still be absent from a frozen reader.
            if horizon == GcHorizon::ReadersMayBeActive
                && expirer != 0
                && expirer != version.created_tx_id
            {
                return true;
            }
            !settled(version.created_tx_id)
                || (expirer != version.created_tx_id && !settled(expirer))
        });
        !versions.is_empty()
    });
}

/// Trait for basic key-value store operations.
// Added Send + Sync + 'static bounds for broader usability (e.g. with Arc<RwLock<T>>)
pub trait KeyValueStore<K, V>: Send + Sync + 'static {
    /// Inserts a key-value pair into the store.
    /// If the key already exists, its value is updated.
    /// Legacy transaction-zero writes are globally visible barriers. They must
    /// reject undecided writes on the row before discarding earlier history.
    fn put(
        &mut self,
        key: K,
        value: V,
        transaction: &Transaction,
        lsn: Lsn,
    ) -> Result<(), OxidbError>;

    /// Retrieves the value associated with a key.
    /// Returns `Ok(Some(value))` if the key exists, `Ok(None)` otherwise.
    fn get(
        &self,
        key: &K,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Option<V>, OxidbError>; // Changed

    /// Deletes a key-value pair from the store.
    /// Returns `Ok(true)` if the key was found and deleted, `Ok(false)` otherwise.
    /// A legacy transaction-zero delete is globally visible even if the most
    /// recent physically committed state is already absent. Its result uses
    /// that state (not an older supplied snapshot), and undecided writes conflict.
    fn delete(
        &mut self,
        key: &K,
        transaction: &Transaction,
        lsn: Lsn,
        committed_ids: &HashSet<u64>,
    ) -> Result<bool, OxidbError>;

    /// Checks if a key exists in the store.
    fn contains_key(
        &self,
        key: &K,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<bool, OxidbError>; // Changed

    /// Committed IDs and a next unused ID in
    /// the retained physical WAL epoch. Stores without physical recovery start fresh.
    fn recovered_transactions(&self) -> (Vec<u64>, u64) {
        (Vec::new(), 1)
    }

    fn checkpoint(&self) -> Result<(), OxidbError> {
        Err(OxidbError::NotImplemented { feature: "Physical checkpoint".into() })
    }

    /// Failed admission must not publish or checkpoint the input database.
    fn preserve_original_on_failed_open(&mut self) {}
    /// Whether explicit decisions retire nonzero transaction versions and
    /// rollback discards all versions/expirations of that transaction in
    /// memory before returning success. For persistent stores, successful
    /// decisions must also be recoverable according to their durable WAL.
    /// An append-only/no-op marker implementation must leave this false.
    fn supports_physical_decisions(&self) -> bool {
        false
    }

    /// Logs a raw WAL entry. Used for transaction commit/rollback markers.
    fn log_wal_entry(
        &mut self,
        entry: &crate::core::storage::engine::wal::WalEntry,
    ) -> Result<(), OxidbError>; // Changed

    /// Reclaim obsolete versions using an explicit reader horizon.
    /// `committed_ids` is the current committed set, not a frozen reader view.
    /// Implementations also verify their terminal decisions before reclamation.
    /// A caller without proof that all earlier snapshots have finished must
    /// select `ReadersMayBeActive`. Following `Quiescent`, reading with a
    /// pre-reclamation committed set is outside the snapshot contract.
    fn gc(&mut self, horizon: GcHorizon, committed_ids: &HashSet<u64>) -> Result<(), OxidbError>;

    // Other potential methods:
    // fn scan(&self, key_prefix: &K) -> Result<Vec<(K, V)>, OxidbError>;
    // fn clear(&mut self) -> Result<(), DbError>;

    /// Scans all key-value pairs in the store.
    ///
    /// This is a simple, non-MVCC scan for now, returning the latest versions of values.
    /// The order of returned pairs is not guaranteed.
    ///
    /// # Returns
    /// A `Result` containing a `Vec` of `(K, V)` tuples.
    ///
    /// # Type Bounds
    /// Requires `K: Clone` and `V: Clone` as it returns owned copies.
    fn scan(&self) -> Result<Vec<(K, V)>, OxidbError>
    // Changed
    where
        K: Clone,
        V: Clone;

    /// Scan values with the same snapshot and visibility rules as point lookup.
    /// Implementations may not substitute the non-MVCC physical scan, which
    /// can omit keys that are still visible to the reader. Custom stores must
    /// implement this method for table scans in typed SQL; the default fails
    /// explicitly rather than returning an incomplete snapshot.
    fn scan_visible(
        &self,
        _snapshot_id: u64,
        _committed_ids: &HashSet<u64>,
    ) -> Result<Vec<(K, V)>, OxidbError> {
        Err(OxidbError::NotImplemented { feature: "Transaction-visible storage scan".into() })
    }

    /// Borrow one transaction-visible value while the caller holds the store
    /// read guard. Providers lacking this capability must fail explicitly.
    fn borrowed_visible_value(
        &self,
        _key: &K,
        _snapshot_id: u64,
        _committed_ids: &HashSet<u64>,
    ) -> Result<Option<&V>, OxidbError> {
        Err(OxidbError::NotImplemented {
            feature: "Borrowed transaction-visible point lookup".into(),
        })
    }

    /// Borrow the transaction-visible row set without copying materialized rows.
    /// Providers must explicitly implement this capability; unsupported stores
    /// return an error rather than pretending to have no records.
    fn borrowed_visible_rows<'a>(
        &'a self,
        _snapshot_id: u64,
        _committed_ids: &'a HashSet<u64>,
    ) -> Result<impl Iterator<Item = (&'a K, &'a V)> + Clone + 'a, OxidbError>
    where
        Self: Sized,
        K: 'a,
        V: 'a,
    {
        Err::<std::iter::Empty<(&'a K, &'a V)>, _>(OxidbError::NotImplemented {
            feature: "Borrowed transaction-visible storage scan".into(),
        })
    }

    /// Retrieves the schema for a given table.
    /// The key provided should be the specific key under which the schema is stored.
    fn get_schema(
        &self,
        schema_key: &K,
        snapshot_id: u64,
        committed_ids: &HashSet<u64>,
    ) -> Result<Option<crate::core::types::schema::Schema>, OxidbError>;
}
