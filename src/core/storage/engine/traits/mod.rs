// Assuming OxidbError will be defined in crate::core::common::error
// Adjust the path if error.rs is structured within a module e.g. crate::core::common::error::OxidbError
use crate::core::common::types::Lsn; // Added Lsn
use crate::core::common::OxidbError;
use crate::core::transaction::Transaction;
use std::collections::HashSet;

/// One row mutation in physical append order. A delete is not a special
/// value: an empty value remains a present row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowMutation<V> {
    Put(V),
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowEvent<V> {
    pub transaction_id: u64,
    pub mutation: RowMutation<V>,
}

impl<V> RowEvent<V> {
    pub const fn put(transaction_id: u64, value: V) -> Self {
        Self { transaction_id, mutation: RowMutation::Put(value) }
    }

    pub const fn delete(transaction_id: u64) -> Self {
        Self { transaction_id, mutation: RowMutation::Delete }
    }

    pub const fn value(&self) -> Option<&V> {
        match &self.mutation {
            RowMutation::Put(value) => Some(value),
            RowMutation::Delete => None,
        }
    }
}

/// The newest visible event determines the row, including absence. Never
/// search through a visible tombstone for an earlier value.
#[inline]
pub(crate) fn visible_value<'a, V>(
    events: &'a [RowEvent<V>],
    snapshot_id: u64,
    committed_ids: &HashSet<u64>,
) -> Option<&'a V> {
    events
        .iter()
        .rev()
        .find(|event| transaction_visible(event.transaction_id, snapshot_id, committed_ids))
        .and_then(RowEvent::value)
}

fn transaction_visible(id: u64, snapshot_id: u64, committed_ids: &HashSet<u64>) -> bool {
    id == 0 || id == snapshot_id || committed_ids.contains(&id)
}

/// Transaction zero is visible to every reader, so a successful write is a
/// permanent barrier. Only physical decisions authorize removing history.
pub(crate) fn check_autocommit_barrier<V>(
    events: &[RowEvent<V>],
    committed: &HashSet<u64>,
) -> Result<(), OxidbError> {
    if events.iter().any(|event| {
        let id = event.transaction_id;
        id != 0 && !committed.contains(&id)
    }) {
        return Err(OxidbError::LockConflict {
            message: "Cannot autocommit a key with an undecided writer".into(),
        });
    }
    Ok(())
}

/// Read snapshots can select any committed-ID subset; a mutation must use
/// the current retained row decisions, not assert that a foreign pending
/// writer has committed. Overlapping nonzero PUTs retain their legacy
/// admission, but DELETE cannot overwrite a conflicting row history.
pub(crate) fn check_delete_conflicts<V>(
    events: &[RowEvent<V>],
    transaction_id: u64,
    committed_ids: &HashSet<u64>,
    physical_committed: &HashSet<u64>,
) -> Result<(), OxidbError> {
    if events.iter().any(|event| {
        let id = event.transaction_id;
        id != 0
            && id != transaction_id
            && (!physical_committed.contains(&id) || !committed_ids.contains(&id))
    }) {
        return Err(OxidbError::LockConflict {
            message: "Cannot delete a key with undecided or omitted row decisions".into(),
        });
    }
    Ok(())
}

/// Apply the same already-admitted PUT to live and replayed row history.
#[inline]
pub(crate) fn append_put<V>(events: &mut Vec<RowEvent<V>>, transaction_id: u64, value: V) {
    if transaction_id == 0 {
        events.clear();
    }
    events.push(RowEvent::put(transaction_id, value));
}

/// Apply the same already-admitted DELETE to live and replayed row history.
/// Without any earlier events absence requires no tombstone. A nonzero
/// delete of retained history must be recorded even when currently absent.
pub(crate) fn append_delete<K: Eq + std::hash::Hash, V>(
    rows: &mut std::collections::HashMap<K, Vec<RowEvent<V>>>,
    key: &K,
    transaction_id: u64,
) {
    if transaction_id == 0 {
        rows.remove(key);
    } else if let Some(events) = rows.get_mut(key) {
        if !events.is_empty() {
            events.push(RowEvent::delete(transaction_id));
        }
    }
}

/// Rollback removes only the events belonging to the aborted transaction.
/// Other transaction histories have never been mutated by its operations.
pub(crate) fn discard_aborted_events<K, V>(
    rows: &mut std::collections::HashMap<K, Vec<RowEvent<V>>>,
    transaction_id: u64,
) {
    rows.retain(|_, events| {
        events.retain(|event| event.transaction_id != transaction_id);
        !events.is_empty()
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

/// Only a settled same-creator predecessor can be removed while older
/// readers remain eligible. A fully decided quiescent row needs at most its
/// newest value; a terminal tombstone can then remove the whole row.
pub(crate) fn reclaim_obsolete_events<K, V>(
    rows: &mut std::collections::HashMap<K, Vec<RowEvent<V>>>,
    horizon: GcHorizon,
    committed: impl Fn(u64) -> bool,
) {
    if rows.is_empty() {
        return;
    }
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
    // The usual append order has nondecreasing IDs. Interleaved nearby IDs
    // can reuse one register; small sparse cohorts use bounded inline storage.
    // Only larger sparse cohorts need a lazily allocated scratch set.
    let mut sparse_seen: Option<HashSet<u64>> = None;
    rows.retain(|_, events| {
        if events.is_empty() {
            return false;
        }
        if horizon == GcHorizon::Quiescent {
            if events.len() == 1 {
                let event = &events[0];
                return event.value().is_some() || !settled(event.transaction_id);
            }
            if events.iter().all(|event| settled(event.transaction_id)) {
                let last = events.len() - 1;
                if events[last].value().is_none() {
                    return false;
                }
                events.swap(0, last);
                events.truncate(1);
                const REUSABLE_EVENT_CAPACITY: usize = 4;
                if events.capacity() > REUSABLE_EVENT_CAPACITY {
                    events.shrink_to(REUSABLE_EVENT_CAPACITY);
                }
                return true;
            }
        }
        // Strict ascending IDs are unique; no visibility or allocation
        // work is needed. Adjacent duplicates can be removed in-place
        // without scratch. Preserve all pending cohorts until decision.
        if !events.windows(2).any(|w| w[0].transaction_id >= w[1].transaction_id) {
            return true;
        }
        if events.windows(2).all(|w| w[0].transaction_id <= w[1].transaction_id) {
            events.dedup_by(|later, earlier| {
                if later.transaction_id == earlier.transaction_id && settled(later.transaction_id) {
                    std::mem::swap(later, earlier);
                    true
                } else {
                    false
                }
            });
        } else {
            let first = events[0].transaction_id;
            let (min, max) = events.iter().fold((first, first), |(min, max), event| {
                (min.min(event.transaction_id), max.max(event.transaction_id))
            });
            events.reverse();
            if max - min < u64::from(u64::BITS) {
                let mut seen = 0_u64;
                events.retain(|event| {
                    let id = event.transaction_id;
                    if !settled(id) {
                        return true;
                    }
                    let bit = 1_u64 << (id - min);
                    let newest = seen & bit == 0;
                    seen |= bit;
                    newest
                });
            } else {
                // Sparse IDs need exact identity comparisons, not just a
                // modulo bitmap. Keep common small cohorts on the stack;
                // linear search is bounded by 32 IDs, regardless of history
                // length. Spill once to reusable per-collection scratch.
                const INLINE_IDS: usize = 32;
                let mut inline = [0_u64; INLINE_IDS];
                let mut count = 0;
                let mut spilled = false;
                events.retain(|event| {
                    let id = event.transaction_id;
                    let newest = if spilled {
                        sparse_seen.as_mut().expect("initialized on spill").insert(id)
                    } else if inline[..count].contains(&id) {
                        false
                    } else if count < INLINE_IDS {
                        inline[count] = id;
                        count += 1;
                        true
                    } else {
                        let seen = sparse_seen.get_or_insert_with(HashSet::new);
                        seen.clear();
                        seen.extend(inline);
                        spilled = true;
                        seen.insert(id)
                    };
                    // Only duplicates need an authoritative decision lookup;
                    // the newest event always remains, even when pending.
                    newest || !settled(id)
                });
            }
            events.reverse();
        }
        true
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
    /// Any supplied subset of committed IDs is a valid read view within
    /// the retained history and reader horizon, not necessarily a prefix.
    /// The most recent visible mutation in append order determines presence.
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
    /// Nonzero deletion requires actual committed and supplied current row
    /// decisions (or its own transaction); a forged or stale mutation view
    /// cannot authorize deleting another transaction's history.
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
    /// rollback discards all row events of that transaction in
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
