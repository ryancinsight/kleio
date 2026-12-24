use crate::core::common::OxidbError;
use crate::core::storage::engine::{traits::VersionedValue, wal::WalEntry};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek};
use std::path::Path;

#[derive(Default)]
pub(super) struct RecoveredDecisions {
    pub(super) committed: HashSet<u64>,
    pub(super) retired_uncommitted: HashSet<u64>,
    pub(super) invalid_tail: bool,
    pub(super) next_lsn: u64,
}

/// Recover the valid WAL prefix. Decide which transactions to keep before applying
/// their data records in append order. Legacy LSNs can be repeated or nonmonotonic.
/// Both passes read the same open file, capped at its original length. The engine
/// appends WAL entries and unlinks the WAL at checkpoint; in-place edits are not supported.
pub(super) fn replay_wal_into_cache(
    cache: &mut HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>>,
    wal_file_path: &Path,
    strict: bool,
) -> Result<RecoveredDecisions, OxidbError> {
    let wal_file = match File::open(wal_file_path) {
        Ok(file) => file,
        Err(error) if !strict && error.kind() == ErrorKind::NotFound => {
            return Ok(RecoveredDecisions::default())
        }
        Err(error) => return Err(OxidbError::Io(error)),
    };
    let mut wal_file = wal_file;
    let length = wal_file.metadata()?.len();
    let recovered = replay_prefix_into_cache(cache, &mut wal_file, length, strict, None)?;
    if wal_file.metadata()?.len() < length {
        return Err(OxidbError::Storage("Physical WAL was truncated during recovery".into()));
    }
    Ok(recovered)
}

/// Reuse the exact chronological two-pass decision replay for a read-only
/// captured prefix. The historical file-store caller retains its old limits.
fn replay_prefix_into_cache<R: Read + Seek>(
    cache: &mut HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>>,
    source: R,
    length: u64,
    strict: bool,
    limits: Option<ObserverLimits>,
) -> Result<RecoveredDecisions, OxidbError> {
    let mut reader = BufReader::new(source.take(length));
    let mut committed = HashSet::new();
    let mut rolled_back = HashSet::new();
    let mut valid_records = 0u64;
    let mut pending = HashSet::new();
    let mut invalid_tail = false;
    let mut next_lsn = 0u64;
    let mut last_tx = 0u64;
    let mut last_terminal = false;

    // Retain decisions, not row payloads. A truncated or malformed tail cannot supply a decision.
    loop {
        if reader.fill_buf()?.is_empty() {
            break;
        }
        if limits.is_some_and(|limits| valid_records >= limits.records) {
            return Err(OxidbError::Storage("Snapshot WAL record limit exceeded".into()));
        }
        match WalEntry::deserialize_bounded(
            &mut reader,
            limits.map_or(1_000_000_000, |limits| limits.field_bytes),
        ) {
            Ok(entry) => {
                valid_records += 1;
                let lsn = match &entry {
                    WalEntry::Put { lsn, .. }
                    | WalEntry::Delete { lsn, .. }
                    | WalEntry::TransactionCommit { lsn, .. }
                    | WalEntry::TransactionRollback { lsn, .. } => *lsn,
                };
                if strict {
                    let (id, decision) = match &entry {
                        WalEntry::Put { transaction_id, .. }
                        | WalEntry::Delete { transaction_id, .. } => (*transaction_id, false),
                        WalEntry::TransactionCommit { transaction_id, .. }
                        | WalEntry::TransactionRollback { transaction_id, .. } => {
                            (*transaction_id, true)
                        }
                    };
                    if id == 0
                        || id < last_tx
                        || (id == last_tx && last_terminal)
                        || lsn < next_lsn
                        || lsn == u64::MAX
                    {
                        return Err(OxidbError::Storage(
                            "Invalid transaction or LSN sequence in versioned WAL".into(),
                        ));
                    }
                    last_tx = id;
                    last_terminal = decision;
                }
                next_lsn = next_lsn.max(lsn.saturating_add(1));
                match entry {
                    WalEntry::TransactionCommit { transaction_id, .. } => {
                        committed.insert(transaction_id);
                        pending.remove(&transaction_id);
                    }
                    WalEntry::TransactionRollback { transaction_id, .. } => {
                        rolled_back.insert(transaction_id);
                        pending.remove(&transaction_id);
                    }
                    WalEntry::Put { transaction_id, .. }
                    | WalEntry::Delete { transaction_id, .. } => {
                        if transaction_id != 0
                            && !committed.contains(&transaction_id)
                            && !rolled_back.contains(&transaction_id)
                        {
                            pending.insert(transaction_id);
                        }
                    }
                }
            }
            Err(OxidbError::Io(error)) if error.kind() == ErrorKind::UnexpectedEof => {
                invalid_tail = true;
                break;
            }
            Err(OxidbError::Deserialization(message)) => {
                invalid_tail = true;
                eprintln!("WAL corruption detected: {message}. Recovering the valid prefix.");
                break;
            }
            Err(error) => {
                invalid_tail = true;
                eprintln!("Error reading WAL: {error}. Recovering the valid prefix.");
                break;
            }
        }
    }

    if limits.is_some() && invalid_tail {
        return Err(OxidbError::Storage("Invalid captured snapshot WAL prefix".into()));
    }
    let mut source = reader.into_inner().into_inner();
    source.rewind()?;
    let mut reader = BufReader::new(source.take(length));
    let eligible = |id| (id == 0 || committed.contains(&id)) && !rolled_back.contains(&id);
    for _ in 0..valid_records {
        match WalEntry::deserialize_bounded(
            &mut reader,
            limits.map_or(1_000_000_000, |limits| limits.field_bytes),
        )? {
            WalEntry::Put { key, value, transaction_id, .. } if eligible(transaction_id) => {
                let versions = cache.entry(key).or_default();
                if transaction_id == 0 {
                    versions.clear();
                } else {
                    expire_version(versions, transaction_id, &committed);
                }
                versions.push(VersionedValue {
                    value,
                    created_tx_id: transaction_id,
                    expired_tx_id: None,
                });
            }
            WalEntry::Delete { key, transaction_id, .. } if eligible(transaction_id) => {
                if transaction_id == 0 {
                    // Transaction zero is visible in every snapshot, including
                    // those excluding an earlier nonzero expiration.
                    cache.remove(&key);
                } else if let Some(versions) = cache.get_mut(&key) {
                    expire_version(versions, transaction_id, &committed);
                }
            }
            _ => {}
        }
    }
    committed.retain(|id| *id != 0 && !rolled_back.contains(id));
    pending.extend(rolled_back.into_iter().filter(|id| *id != 0));
    pending.retain(|id| !committed.contains(id));
    Ok(RecoveredDecisions { committed, retired_uncommitted: pending, invalid_tail, next_lsn })
}

#[derive(Clone, Copy)]
struct ObserverLimits {
    records: u64,
    field_bytes: usize,
}

pub(crate) const MAX_OBSERVER_WAL_BYTES: usize = 16 * 1024 * 1024;
const OBSERVER_LIMITS: ObserverLimits =
    ObserverLimits { records: 100_000, field_bytes: 1024 * 1024 };

/// The observer parses one immutable, bounded byte capture. Every field
/// allocation and record count is bounded before materializing a cache.
/// No storage writer, file checkpoint, log or lease is constructed.
pub(crate) struct ObservedWal {
    cache: HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>>,
    decisions: RecoveredDecisions,
}

impl ObservedWal {
    pub(crate) fn decode(prefix: &[u8]) -> Result<Self, OxidbError> {
        if prefix.len() > MAX_OBSERVER_WAL_BYTES {
            return Err(OxidbError::Storage("Snapshot WAL byte limit exceeded".into()));
        }
        let mut cache = HashMap::new();
        let decisions = replay_prefix_into_cache(
            &mut cache,
            std::io::Cursor::new(prefix),
            prefix.len() as u64,
            true,
            Some(OBSERVER_LIMITS),
        )?;
        Ok(Self { cache, decisions })
    }

    pub(super) fn committed(&self) -> &HashSet<u64> {
        &self.decisions.committed
    }

    pub(crate) fn latest_committed(&self) -> u64 {
        self.decisions.committed.iter().copied().max().unwrap_or(0)
    }

    pub(crate) fn next_lsn(&self) -> u64 {
        self.decisions.next_lsn
    }

    pub(crate) fn visible_rows(&self) -> impl Iterator<Item = (&[u8], &[u8])> + Clone {
        self.cache.iter().filter_map(|(key, versions)| {
            crate::core::storage::engine::traits::visible_version(
                versions,
                0,
                &self.decisions.committed,
            )
            .map(|value| (key.as_slice(), value.as_slice()))
        })
    }
}

fn expire_version(
    versions: &mut [VersionedValue<Vec<u8>>],
    transaction_id: u64,
    committed: &HashSet<u64>,
) {
    if let Some(version) = versions.iter_mut().rev().find(|version| {
        version.expired_tx_id.is_none()
            && (version.created_tx_id == transaction_id
                || version.created_tx_id == 0
                || committed.contains(&version.created_tx_id))
    }) {
        version.expired_tx_id = Some(transaction_id);
    }
}
