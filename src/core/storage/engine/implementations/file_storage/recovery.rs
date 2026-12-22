use crate::core::common::{traits::DataDeserializer, OxidbError};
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
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(RecoveredDecisions::default())
        }
        Err(error) => return Err(OxidbError::Io(error)),
    };
    let length = wal_file.metadata()?.len();
    let mut reader = BufReader::new(wal_file.take(length));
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
        match WalEntry::deserialize(&mut reader) {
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

    let mut wal_file = reader.into_inner().into_inner();
    wal_file.rewind()?;
    let mut reader = BufReader::new(wal_file.take(length));
    let eligible = |id| (id == 0 || committed.contains(&id)) && !rolled_back.contains(&id);
    for _ in 0..valid_records {
        match WalEntry::deserialize(&mut reader)? {
            WalEntry::Put { key, value, transaction_id, .. } if eligible(transaction_id) => {
                let versions = cache.entry(key).or_default();
                expire_version(versions, transaction_id, &committed);
                versions.push(VersionedValue {
                    value,
                    created_tx_id: transaction_id,
                    expired_tx_id: None,
                });
            }
            WalEntry::Delete { key, transaction_id, .. } if eligible(transaction_id) => {
                if let Some(versions) = cache.get_mut(&key) {
                    expire_version(versions, transaction_id, &committed);
                }
            }
            _ => {}
        }
    }
    if reader.get_ref().get_ref().metadata()?.len() < length {
        return Err(OxidbError::Storage("Physical WAL was truncated during recovery".into()));
    }
    committed.retain(|id| *id != 0 && !rolled_back.contains(id));
    pending.extend(rolled_back.into_iter().filter(|id| *id != 0));
    pending.retain(|id| !committed.contains(id));
    Ok(RecoveredDecisions { committed, retired_uncommitted: pending, invalid_tail, next_lsn })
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
