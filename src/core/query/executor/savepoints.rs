//! Savepoints (`SAVEPOINT`, `RELEASE`, `ROLLBACK TO`) and PostgreSQL `25P02`
//! aborted-transaction state using O(1) creation and O(delta) undo compensation
//! under the active transaction ID (zero WAL format changes).

use super::relational::lexer::tokenize;
#[cfg(test)]
use super::relational::lexer::Tok;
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
    #[inline]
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
    auto_increment: Option<HashMap<String, i64>>,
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
#[inline]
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

#[inline]
fn simple_savepoint(sql: &str) -> Option<&str> {
    let input = if sql.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
        sql
    } else {
        sql.trim_start()
    };
    plain_name(input, "SAVEPOINT")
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
    let mut cursor = crate::core::query::sql::parser::Cursor::new(&tokens);
    let command = if cursor.eat_kw("SAVEPOINT") {
        TxControl::Savepoint(cursor.expect_ident()?)
    } else if cursor.eat_kw("RELEASE") {
        let _ = cursor.eat_kw("SAVEPOINT");
        TxControl::Release(cursor.expect_ident()?)
    } else if cursor.eat_kw("ROLLBACK") || cursor.eat_kw("ABORT") {
        let _ = cursor.eat_kw("WORK") || cursor.eat_kw("TRANSACTION");
        if cursor.eat_kw("TO") {
            let _ = cursor.eat_kw("SAVEPOINT");
            TxControl::RollbackTo(cursor.expect_ident()?)
        } else {
            TxControl::PlainRollback
        }
    } else {
        return Ok(None);
    };
    cursor.finish()?;
    Ok(Some(command))
}

/// Intercept savepoint statements and enforce `25P02` aborted-transaction blocking.
///
/// True means the statement completed successfully. False delegates to
/// the ordinary execution path, including full rollback on older profiles.
#[inline]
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
    parse_control_statement(executor, sql)
}

// Keep lexing, general command dispatch and their stack space out of
// the common marker path.
#[inline(never)]
fn parse_control_statement<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    sql: &str,
) -> Result<bool, OxidbError> {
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
        Some(TxControl::PlainRollback) if executor.sql_parity_profile => {
            executor.execute_command(crate::core::query::commands::Command::RollbackTransaction)?;
        }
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

#[inline]
fn create_savepoint<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    name: SavepointName,
) -> Result<(), OxidbError> {
    let _ = active_explicit_tx(executor)?;
    let undo_pos = executor.savepoint_undo.len();
    // Most SQL markers have no in-memory sequence counters. Leave the
    // snapshot absent in that case, including after rolling back a sequence.
    let auto_increment =
        (!executor.auto_increment_state.is_empty()).then(|| executor.auto_increment_state.clone());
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
    executor.temporary.release(pos);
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
    executor.temporary.rollback(pos + 1);
    if let Some(saved) = &executor.savepoints[pos].auto_increment {
        executor.auto_increment_state.clone_from(saved);
    } else if !executor.auto_increment_state.is_empty() {
        executor.auto_increment_state.clear();
    }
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
