//! Savepoints (`SAVEPOINT`, `RELEASE`, `ROLLBACK TO`) and PostgreSQL `25P02`
//! aborted-transaction state using O(1) creation and O(delta) undo compensation
//! under the active transaction ID (zero WAL format changes).

use super::relational::lexer::{tokenize, Tok};
use super::QueryExecutor;
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::transaction::Transaction;
use std::collections::{HashMap, HashSet};

// Keep short names inside the space previously occupied by a String.
// Compare the original bytes, preserving ASCII-only case folding even
// for quoted identifiers containing multibyte characters.
const INLINE_BYTES: usize = std::mem::size_of::<String>() - 2;

#[derive(Debug, Clone)]
enum SavepointName {
    Inline { len: u8, bytes: [u8; INLINE_BYTES] },
    Heap(Box<str>),
}

impl SavepointName {
    fn new(name: impl AsRef<str> + Into<Box<str>>) -> Self {
        let src = name.as_ref().as_bytes();
        if src.len() > INLINE_BYTES {
            return Self::Heap(name.into());
        }
        let mut bytes = [0; INLINE_BYTES];
        bytes[..src.len()].copy_from_slice(src);
        Self::Inline { len: src.len() as u8, bytes }
    }

    fn matches(&self, name: &str) -> bool {
        let saved = match self {
            Self::Inline { len, bytes } => &bytes[..usize::from(*len)],
            Self::Heap(text) => text.as_bytes(),
        };
        saved.eq_ignore_ascii_case(name.as_bytes())
    }
}

/// Captured delta marker for one savepoint.
#[derive(Debug, Clone)]
pub(crate) struct SavepointState {
    name: SavepointName,
    pub(super) undo_pos: usize,
    pub(super) auto_increment: HashMap<String, i64>,
}

/// Construct the canonical PostgreSQL `25P02` error.
pub(crate) fn aborted_tx_error() -> OxidbError {
    OxidbError::TransactionAborted {
        sqlstate: "25P02",
        message: "current transaction is aborted, commands ignored until end of transaction block"
            .into(),
    }
}

/// Mark the active explicit transaction aborted if `aborted_tx_mode` is enabled.
pub(crate) fn mark_aborted_on_error<
    S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static,
    T,
>(
    executor: &mut QueryExecutor<S>,
    result: &Result<T, OxidbError>,
) {
    if result.is_err()
        && executor.aborted_tx_mode
        && executor.transaction_manager.current_active_transaction_id().is_some_and(|id| id.0 != 0)
    {
        executor.tx_aborted = true;
    }
}

/// Record the before-image of `key` when at least one savepoint is active.
///
/// Zero overhead (no store read, no allocation) when no savepoint exists.
pub(crate) fn record_before_image<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    key: &[u8],
) -> Result<(), OxidbError> {
    if executor.savepoints.is_empty() {
        return Ok(());
    }
    let committed: HashSet<u64> =
        executor.transaction_manager.committed_tx_ids().iter().map(|id| id.0).collect();
    let snap = executor.transaction_manager.current_active_transaction_id().map_or(0, |id| id.0);
    let key_vec = key.to_vec();
    let old = executor
        .store
        .read()
        .map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?
        .get(&key_vec, snap, &committed)?;
    executor.savepoint_undo.push((key_vec, old));
    Ok(())
}

enum TxControl {
    Savepoint(String),
    Release(String),
    RollbackTo(String),
    PlainRollback,
}

/// Accept only a single plain lexer word. The full lexer handles quoting,
/// comments, optional clauses, compound input and parse errors.
fn plain_name<'a>(sql: &'a str, prefix: &str) -> Option<&'a str> {
    let (keyword, rest) = sql.split_at_checked(prefix.len())?;
    if !keyword.eq_ignore_ascii_case(prefix) {
        return None;
    }
    // A single space followed by a word is the common case. Trim
    // additional whitespace only when present.
    let rest = match rest.strip_prefix(' ') {
        Some(word) if word.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) => word,
        _ if rest.starts_with(char::is_whitespace) => rest.trim_start(),
        _ => return None,
    };
    let rest = if rest.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric) {
        rest
    } else {
        rest.trim_end()
    };
    let name = rest.strip_suffix(';').map_or(rest, str::trim_end);
    let (first, tail) = name.as_bytes().split_first()?;
    if (*first == b'_' || first.is_ascii_alphabetic())
        && tail.iter().all(|b| *b == b'_' || b.is_ascii_alphanumeric())
    {
        Some(name)
    } else {
        None
    }
}

fn simple_savepoint(sql: &str) -> Option<&str> {
    plain_name(sql.trim_start(), "SAVEPOINT")
}

fn simple_rollback(sql: &str) -> Option<&str> {
    // A bare SAVEPOINT here introduces a missing identifier. Leave that
    // error and ROLLBACK TO SAVEPOINT name to the ordinary parser.
    plain_name(sql.trim_start(), "ROLLBACK TO").filter(|n| !n.eq_ignore_ascii_case("SAVEPOINT"))
}

fn parse_tx_control(sql: &str) -> Result<Option<TxControl>, OxidbError> {
    let Ok(tokens) = tokenize(sql) else {
        return Ok(None);
    };
    if tokens.is_empty() {
        return Ok(None);
    }
    let ident = |idx: usize| -> Result<String, OxidbError> {
        match tokens.get(idx).map(|l| &l.tok) {
            Some(Tok::Word(s) | Tok::QuotedIdent(s)) => Ok(s.clone()),
            _ => Err(OxidbError::SqlParsing("Expected savepoint name".into())),
        }
    };
    if tokens[0].is_kw("SAVEPOINT") {
        let name = ident(1)?;
        return Ok(Some(TxControl::Savepoint(name)));
    }
    if tokens[0].is_kw("RELEASE") {
        let idx = if tokens.get(1).is_some_and(|l| l.is_kw("SAVEPOINT")) { 2 } else { 1 };
        let name = ident(idx)?;
        return Ok(Some(TxControl::Release(name)));
    }
    if tokens[0].is_kw("ROLLBACK") || tokens[0].is_kw("ABORT") {
        let mut idx = 1usize;
        if tokens.get(idx).is_some_and(|l| l.is_kw("WORK") || l.is_kw("TRANSACTION")) {
            idx += 1;
        }
        if tokens.get(idx).is_some_and(|l| l.is_kw("TO")) {
            idx += 1;
            if tokens.get(idx).is_some_and(|l| l.is_kw("SAVEPOINT")) {
                idx += 1;
            }
            let name = ident(idx)?;
            return Ok(Some(TxControl::RollbackTo(name)));
        }
        return Ok(Some(TxControl::PlainRollback));
    }
    Ok(None)
}

/// Intercept savepoint statements and enforce `25P02` aborted-transaction blocking.
///
/// True means the statement completed successfully. False delegates to
/// the ordinary execution path, including for a full transaction rollback.
pub(crate) fn try_execute_tx_control<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    sql: &str,
) -> Result<bool, OxidbError> {
    if executor.poisoned {
        return Err(OxidbError::Storage("authority outcome uncertain; reopen".into()));
    }
    // Avoid building an owned command and a general query result for
    // common markers. Only rollback is permitted during recovery.
    if let Some(name) = simple_savepoint(sql) {
        if executor.tx_aborted {
            return Err(aborted_tx_error());
        }
        create_savepoint(executor, SavepointName::new(name))?;
        return Ok(true);
    }
    if let Some(name) = simple_rollback(sql) {
        rollback_to_savepoint(executor, name)?;
        return Ok(true);
    }
    if !executor.tx_aborted {
        let word = sql.trim_start().split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
        if !word.is_empty()
            && !["ROLLBACK", "ABORT", "RELEASE", "SAVEPOINT"]
                .iter()
                .any(|w| word.eq_ignore_ascii_case(w))
        {
            return Ok(false);
        }
    }
    match parse_tx_control(sql)? {
        Some(TxControl::PlainRollback) => return Ok(false),
        Some(TxControl::RollbackTo(name)) => rollback_to_savepoint(executor, &name)?,
        _ if executor.tx_aborted => return Err(aborted_tx_error()),
        Some(TxControl::Savepoint(name)) => create_savepoint(executor, SavepointName::new(name))?,
        Some(TxControl::Release(name)) => release_savepoint(executor, &name)?,
        None => return Ok(false),
    }
    Ok(true)
}

fn active_explicit_tx<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &QueryExecutor<S>,
) -> Result<&Transaction, OxidbError> {
    executor.transaction_manager.get_active_transaction().filter(|t| t.id.0 != 0).ok_or_else(|| {
        OxidbError::Transaction(
            "SAVEPOINT commands can only be used in an active transaction block".into(),
        )
    })
}

fn create_savepoint<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    name: SavepointName,
) -> Result<(), OxidbError> {
    let _ = active_explicit_tx(executor)?;
    let undo_pos = executor.savepoint_undo.len();
    let auto_increment = executor.auto_increment_state.clone();
    executor.savepoints.push(SavepointState { name, undo_pos, auto_increment });
    Ok(())
}

fn release_savepoint<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    name: &str,
) -> Result<(), OxidbError> {
    let _ = active_explicit_tx(executor)?;
    let Some(pos) = executor.savepoints.iter().rposition(|sp| sp.name.matches(name)) else {
        return Err(OxidbError::Transaction(format!("Savepoint '{name}' does not exist")));
    };
    executor.savepoints.truncate(pos);
    if executor.savepoints.is_empty() {
        executor.savepoint_undo.clear();
    }
    Ok(())
}

fn rollback_to_savepoint<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    name: &str,
) -> Result<(), OxidbError> {
    let tx = active_explicit_tx(executor)?.clone_for_store();
    let Some(pos) = executor.savepoints.iter().rposition(|sp| sp.name.matches(name)) else {
        return Err(OxidbError::Transaction(format!("Savepoint '{name}' does not exist")));
    };
    let undo_pos = executor.savepoints[pos].undo_pos;
    // A younger marker could point past the shortened log, or incorrectly
    // clear the abort after only part of this rollback. Allow this target
    // and its ancestors only, including when optional 25P02 mode is off.
    executor.savepoints.truncate(pos + 1);
    executor.tx_aborted = true;
    executor.index_cache_valid = false;
    let mut committed = None;
    while executor.savepoint_undo.len() > undo_pos {
        // Both failures precede mutation. Leave the next entry in place.
        let lsn = executor.log_manager.allocate_physical::<false>()?;
        let mut store = executor
            .store
            .write()
            .map_err(|e| OxidbError::LockTimeout(format!("store write: {e}")))?;

        // The store takes ownership of PUT buffers. Once handed off, an
        // error may follow a complete WAL append. Only reopen can resolve
        // that outcome. Never reissue a write or decision on this handle.
        executor.poisoned = true;
        let (key, prev) = executor.savepoint_undo.pop().expect("nonempty undo suffix");
        match prev {
            Some(val) => store.put(key, val, &tx, lsn)?,
            None => {
                let ids = committed.get_or_insert_with(|| {
                    executor.transaction_manager.committed_tx_ids().iter().map(|id| id.0).collect()
                });
                store.delete(&key, &tx, lsn, ids)?;
            }
        }
        executor.poisoned = false;
    }
    executor.auto_increment_state.clone_from(&executor.savepoints[pos].auto_increment);
    executor.tx_aborted = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_name_preserves_boundaries_and_case_rules() {
        assert!(std::mem::size_of::<SavepointName>() <= std::mem::size_of::<String>());
        for len in [0, 1, INLINE_BYTES, INLINE_BYTES + 1, 1024] {
            let text = "A".repeat(len);
            for name in [SavepointName::new(&*text), SavepointName::new(text.clone())] {
                assert_eq!(matches!(name, SavepointName::Inline { .. }), len <= INLINE_BYTES);
                assert!(name.matches(&text.to_ascii_lowercase()));
                assert!(!name.matches(&format!("{text}x")));
            }
        }
        for len in [1, INLINE_BYTES] {
            let prefix = "a".repeat(len);
            let name = SavepointName::new(format!("{prefix}Æ"));
            assert!(name.matches(&format!("{}Æ", prefix.to_ascii_uppercase())));
            assert!(!name.matches(&format!("{prefix}æ")));
        }
    }

    #[test]
    fn simple_rollback_matches_lexer_and_preserves_optional_keyword() {
        for sql in ["ROLLBACK TO s", " rollback to _x42 ;", "RoLlBaCk To\tAa_2;"] {
            let name = simple_rollback(sql).unwrap();
            assert!(
                matches!(parse_tx_control(sql), Ok(Some(TxControl::RollbackTo(s))) if s == name)
            );
        }
        for sql in [
            "ROLLBACK",
            "ROLLBACK TO",
            "ROLLBACK TOsave",
            "ROLLBACK TO savepoint;",
            "ROLLBACK TO SAVEPOINT s",
            "ROLLBACK TO /*c*/ s",
            "ROLLBACK TO \"a b\"",
            "ROLLBACK TO 2",
            "ROLLBACK TO s; COMMIT",
            "ROLLBACK TO s--x",
            "ROLLBACK Tø s",
        ] {
            assert_eq!(simple_rollback(sql), None, "{sql}");
        }
        assert!(parse_tx_control("ROLLBACK TO SAVEPOINT;").is_err());
        assert!(
            matches!(parse_tx_control("ROLLBACK TO SAVEPOINT s"), Ok(Some(TxControl::RollbackTo(s))) if s=="s")
        );
    }

    #[test]
    fn simple_markers_match_lexer_identifiers() {
        for sql in ["SAVEPOINT x", " SaVePoInT _a9 ; ", "savepoint\tAbC_2", "SAVEPOINT x;"] {
            let name = simple_savepoint(sql).unwrap();
            let tokens = tokenize(sql).unwrap();
            assert!(tokens[0].is_kw("SAVEPOINT"));
            assert_eq!(tokens[1].tok, Tok::Word(name.to_owned()));
        }
        for sql in [
            "SAVEPOINT",
            "SAVEPOINTx",
            "SAVEPOINT 1x",
            "SAVEPOINT a b",
            "SAVEPOINT a; COMMIT",
            "SAVEPOINT a--x",
            "SAVEPOINT /*c*/ n",
            "SAVEPOINT \"a b\"",
            "SAVEPOINT a$1",
            "SAVEPOINT é",
            "SAVEPOINé",
        ] {
            assert_eq!(simple_savepoint(sql), None, "{sql}");
        }
        assert!(
            matches!(parse_tx_control("SAVEPOINT /*c*/ \"odd name\""), Ok(Some(TxControl::Savepoint(s))) if s == "odd name")
        );
    }
}
