use super::checkpoint::{decode_checkpoint_bytes, CheckpointWatermark};
use crate::core::common::OxidbError;
use crate::core::storage::engine::{
    traits::{append_delete, append_put, RowEvent},
    wal::{WalEntry, MAX_FIELD_BYTES},
};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Default)]
pub(super) struct RecoveredDecisions {
    pub(super) committed: HashSet<u64>,
    pub(super) retired_uncommitted: HashSet<u64>,
    pub(super) invalid_tail: bool,
    /// Where the last record starts, if the log ends inside it. A strict replay keeps
    /// this only if a crash explains it, so that the log may be cut there.
    pub(super) unfinished_from: Option<u64>,
    /// The lowest transaction ID that a strict log may continue with.
    first_free_transaction: u64,
    pub(super) next_lsn: u64,
}

/// Recover the valid WAL prefix. Decide which transactions to keep before applying
/// their data records in append order. Legacy LSNs can be repeated or nonmonotonic.
/// Both passes read the same open file, capped at its original length. The engine
/// appends WAL entries and unlinks the WAL at checkpoint; in-place edits are not supported.
pub(super) fn replay_wal_into_cache(
    cache: &mut HashMap<Vec<u8>, Vec<RowEvent<Vec<u8>>>>,
    wal_file_path: &Path,
    strict: bool,
    watermark: Option<CheckpointWatermark>,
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
    let mut recovered =
        replay_prefix_into_cache(cache, &mut wal_file, length, strict, None, watermark)?;
    if wal_file.metadata()?.len() < length {
        return Err(OxidbError::Storage("Physical WAL was truncated during recovery".into()));
    }
    if let Some(start) = recovered.unfinished_from {
        if !strict || !ends_in_unfinished_record(&mut wal_file, &recovered, start, length)? {
            recovered.unfinished_from = None;
        }
    }
    Ok(recovered)
}

/// Whether the log ends in the start of a record that a crash kept the writer from
/// finishing, and nothing speaks for damage to an acknowledged one.
///
/// The writer completes and syncs each record before it acknowledges it and before it
/// appends the next. A crash therefore leaves at most one unfinished record, the last,
/// and nobody was told that it was stored. Damage can make an acknowledged record look
/// unfinished, so everything that is left must be what the writer would have written
/// next, and no complete record may be readable from it.
fn ends_in_unfinished_record(
    log: &mut File,
    recovered: &RecoveredDecisions,
    start: u64,
    length: u64,
) -> Result<bool, OxidbError> {
    // Damage early in a long log usually shows in the next records already.
    const WINDOW: u64 = 1 << 20;
    let mut remainder = Vec::new();
    for window in [WINDOW, length] {
        remainder.clear();
        log.seek(SeekFrom::Start(start))?;
        log.take(window).read_to_end(&mut remainder)?;
        let fields = WalEntry::unfinished_fields(
            &remainder,
            recovered.next_lsn,
            recovered.first_free_transaction,
        );
        if !fields.is_some_and(|fields| fields.into_iter().all(is_start_of_text))
            || WalEntry::holds_complete_record(&remainder)
        {
            return Ok(false);
        }
        if remainder.len() as u64 == length - start {
            break;
        }
    }
    Ok(true)
}

/// Whether a leased profile can have written `field`. Its keys are names and numbers and
/// its values are JSON, which escapes every byte below the space. The last character may be cut.
fn is_start_of_text(field: &[u8]) -> bool {
    std::str::from_utf8(field).map_or_else(|error| error.error_len().is_none(), |_| true)
        && field.iter().all(|&byte| byte >= b' ')
}

/// Reuse the exact chronological two-pass decision replay for a read-only
/// captured prefix. The historical file-store caller retains its old limits.
fn replay_prefix_into_cache<R: Read + Seek>(
    cache: &mut HashMap<Vec<u8>, Vec<RowEvent<Vec<u8>>>>,
    source: R,
    length: u64,
    strict: bool,
    limits: Option<ObserverLimits>,
    watermark: Option<CheckpointWatermark>,
) -> Result<RecoveredDecisions, OxidbError> {
    let mut reader = BufReader::new(source.take(length));
    let mut committed = HashSet::new();
    let mut rolled_back = HashSet::new();
    let mut valid_records = 0u64;
    let mut pending = HashSet::new();
    let mut invalid_tail = false;
    let mut unfinished_from = None;
    let base_lsn = watermark.map_or(0, |w| w.base_lsn);
    let base_tx = watermark.map_or(0, |w| w.highest_tx_id);
    if let Some(w) = watermark {
        if w.latest_committed_tx > 0 {
            committed.insert(w.latest_committed_tx);
        }
        if w.highest_tx_id > w.latest_committed_tx {
            pending.insert(w.highest_tx_id);
        }
    }
    let mut next_lsn = base_lsn;
    let mut last_tx = base_tx;
    let mut last_terminal = watermark.is_some();

    // Retain decisions, not row payloads. A truncated or malformed tail cannot supply a decision.
    loop {
        if reader.fill_buf()?.is_empty() {
            break;
        }
        if limits.is_some_and(|limits| valid_records >= limits.records) {
            return Err(OxidbError::Storage("Snapshot WAL record limit exceeded".into()));
        }
        let start = length - reader.get_ref().limit() - reader.buffer().len() as u64;
        match WalEntry::deserialize_bounded(
            &mut reader,
            limits.map_or(MAX_FIELD_BYTES, |limits| limits.field_bytes),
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
                    if watermark.is_some() && lsn < base_lsn {
                        if id == 0 || id > base_tx {
                            return Err(OxidbError::Storage(
                                "Pre-checkpoint WAL record exceeds checkpoint tx watermark".into(),
                            ));
                        }
                        continue;
                    }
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
                unfinished_from = Some(start);
                break;
            }
            Err(OxidbError::Deserialization(message)) => {
                invalid_tail = true;
                eprintln!("WAL corruption detected: {message}. Recovering the valid prefix.");
                break;
            }
            // An unreadable record may hide a durable decision. Only the explicit
            // EOF and decoding cases above are eligible for prefix recovery.
            Err(error) => return Err(error),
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
            limits.map_or(MAX_FIELD_BYTES, |limits| limits.field_bytes),
        )? {
            WalEntry::Put { lsn, .. }
            | WalEntry::Delete { lsn, .. }
            | WalEntry::TransactionCommit { lsn, .. }
            | WalEntry::TransactionRollback { lsn, .. }
                if watermark.is_some() && lsn < base_lsn => {}
            WalEntry::Put { key, value, transaction_id, .. } if eligible(transaction_id) => {
                append_put(cache.entry(key).or_default(), transaction_id, value);
            }
            WalEntry::Delete { key, transaction_id, .. } if eligible(transaction_id) => {
                append_delete(cache, &key, transaction_id);
            }
            _ => {}
        }
    }
    committed.retain(|id| *id != 0 && !rolled_back.contains(id));
    pending.extend(rolled_back.into_iter().filter(|id| *id != 0));
    pending.retain(|id| !committed.contains(id));
    Ok(RecoveredDecisions {
        committed,
        retired_uncommitted: pending,
        invalid_tail,
        unfinished_from,
        first_free_transaction: if last_terminal {
            last_tx.saturating_add(1)
        } else {
            last_tx.max(1)
        },
        next_lsn,
    })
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
    cache: HashMap<Vec<u8>, Vec<RowEvent<Vec<u8>>>>,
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
            None,
        )?;
        Ok(Self { cache, decisions })
    }

    pub(crate) fn decode_with_checkpoint(
        checkpoint_bytes: &[u8],
        wal_prefix: &[u8],
    ) -> Result<Self, OxidbError> {
        if wal_prefix.len() > MAX_OBSERVER_WAL_BYTES {
            return Err(OxidbError::Storage("Snapshot WAL byte limit exceeded".into()));
        }
        let ckpt =
            decode_checkpoint_bytes(checkpoint_bytes, super::checkpoint::MAX_CHECKPOINT_BYTES)?;
        let mut cache = HashMap::with_capacity(ckpt.entries.len());
        for (key, value) in ckpt.entries {
            cache.insert(key, vec![RowEvent::put(ckpt.watermark.latest_committed_tx, value)]);
        }
        let decisions = replay_prefix_into_cache(
            &mut cache,
            std::io::Cursor::new(wal_prefix),
            wal_prefix.len() as u64,
            true,
            Some(OBSERVER_LIMITS),
            Some(ckpt.watermark),
        )?;
        Ok(Self { cache, decisions })
    }

    pub(crate) fn latest_committed(&self) -> u64 {
        self.decisions.committed.iter().copied().max().unwrap_or(0)
    }

    pub(crate) fn next_lsn(&self) -> u64 {
        self.decisions.next_lsn
    }

    pub(crate) fn visible_rows(&self) -> impl Iterator<Item = (&[u8], &[u8])> + Clone {
        self.cache.iter().filter_map(|(key, versions)| {
            crate::core::storage::engine::traits::visible_value(
                versions,
                0,
                &self.decisions.committed,
            )
            .map(|value| (key.as_slice(), value.as_slice()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::common::traits::DataSerializer;
    use std::io::{self, Cursor};

    struct FailedRead(Cursor<Vec<u8>>);

    impl Read for FailedRead {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0.position() == self.0.get_ref().len() as u64 {
                return Err(ErrorKind::PermissionDenied.into());
            }
            self.0.read(buf)
        }
    }

    impl Seek for FailedRead {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.0.seek(pos)
        }
    }

    #[test]
    fn read_error_inside_a_record_never_publishes_the_valid_prefix() {
        let mut bytes = Vec::new();
        let put = WalEntry::Put {
            lsn: 1,
            transaction_id: 1,
            key: b"key".to_vec(),
            value: b"value".to_vec(),
        };
        WalEntry::serialize(&put, &mut bytes).unwrap();
        let commit = WalEntry::TransactionCommit { lsn: 2, transaction_id: 1 };
        WalEntry::serialize(&commit, &mut bytes).unwrap();
        bytes.push(bytes[0]); // A second Put begins, then its LSN read fails.
        let length = bytes.len() as u64 + 8;
        for strict in [false, true] {
            let mut cache = HashMap::new();
            let source = FailedRead(Cursor::new(bytes.clone()));
            let result = replay_prefix_into_cache(&mut cache, source, length, strict, None, None);
            assert!(matches!(
                result,
                Err(OxidbError::Io(e)) if e.kind() == ErrorKind::PermissionDenied
            ));
            assert!(cache.is_empty());
        }
    }
}
