use crate::core::common::{traits::DataDeserializer, OxidbError};
use crate::core::storage::engine::{traits::VersionedValue, wal::WalEntry};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, ErrorKind, Read, Seek};
use std::path::Path;

/// Recover the valid WAL prefix. Decide which transactions to keep before applying
/// their data records in append order. Legacy LSNs can be repeated or nonmonotonic.
/// Both passes read the same open file, capped at its original length. The engine
/// appends WAL entries and unlinks the WAL at checkpoint; in-place edits are not supported.
pub(super) fn replay_wal_into_cache(
    cache: &mut HashMap<Vec<u8>, Vec<VersionedValue<Vec<u8>>>>,
    wal_file_path: &Path,
) -> Result<HashSet<u64>, OxidbError> {
    let wal_file = match File::open(wal_file_path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(error) => return Err(OxidbError::Io(error)),
    };
    let length = wal_file.metadata()?.len();
    let mut reader = BufReader::new(wal_file.take(length));
    let mut committed = HashSet::new();
    let mut rolled_back = HashSet::new();
    let mut valid_records = 0u64;

    // Retain decisions, not row payloads. A truncated or malformed tail cannot supply a decision.
    loop {
        match WalEntry::deserialize(&mut reader) {
            Ok(entry) => {
                valid_records += 1;
                match entry {
                    WalEntry::TransactionCommit { transaction_id, .. } => {
                        committed.insert(transaction_id);
                    }
                    WalEntry::TransactionRollback { transaction_id, .. } => {
                        rolled_back.insert(transaction_id);
                    }
                    WalEntry::Put { .. } | WalEntry::Delete { .. } => {}
                }
            }
            Err(OxidbError::Io(error)) if error.kind() == ErrorKind::UnexpectedEof => break,
            Err(OxidbError::Deserialization(message)) => {
                eprintln!("WAL corruption detected: {message}. Recovering the valid prefix.");
                break;
            }
            Err(error) => {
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
    committed.retain(|id| !rolled_back.contains(id));
    Ok(committed)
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
