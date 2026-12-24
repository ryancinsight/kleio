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

/// Trait for basic key-value store operations.
// Added Send + Sync + 'static bounds for broader usability (e.g. with Arc<RwLock<T>>)
pub trait KeyValueStore<K, V>: Send + Sync + 'static {
    /// Inserts a key-value pair into the store.
    /// If the key already exists, its value is updated.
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

    /// Performs garbage collection on the store.
    /// `low_water_mark`: The oldest transaction ID currently active.
    /// `committed_ids`: The set of all committed transaction IDs.
    fn gc(&mut self, low_water_mark: u64, committed_ids: &HashSet<u64>) -> Result<(), OxidbError>; // Changed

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
