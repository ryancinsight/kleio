//! Durable sequence persistence under `sys:seq:<table>.<col>`.

use crate::core::common::OxidbError;
use crate::core::query::row_batch::RowBatch;
use crate::core::storage::engine::traits::KeyValueStore;

pub(super) const SEQ_PREFIX: &str = "sys:seq:";

pub(super) fn seq_key(table: &str, col: &str) -> Vec<u8> {
    format!("{SEQ_PREFIX}{table}.{col}").into_bytes()
}

/// Read the last issued sequence value (0 if never issued).
pub(super) fn read_seq<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
    table: &str,
    col: &str,
) -> Result<i64, OxidbError> {
    let key = seq_key(table, col);
    let Some(bytes) = executor.get(&key)? else {
        return Ok(executor
            .auto_increment_state
            .get(&format!("{table}.{col}"))
            .copied()
            .unwrap_or(0));
    };
    let last: i64 = serde_json::from_slice(&bytes).map_err(OxidbError::Json)?;
    Ok(last)
}

/// Persist the updated sequence value and mirror it into in-memory state.
pub(super) fn write_seq<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
    col: &str,
    value: i64,
) -> Result<(), OxidbError> {
    let key = seq_key(table, col);
    let bytes = serde_json::to_vec(&value).map_err(OxidbError::Json)?;
    executor.set(key, bytes)?;
    executor.auto_increment_state.insert(format!("{table}.{col}"), value);
    Ok(())
}

/// Allocate the next sequence value durably under `sys:seq:<table>.<col>`.
pub(crate) fn next_seq<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
    col: &str,
) -> Result<i64, OxidbError> {
    let current = read_seq(executor, table, col)?;
    let next = current
        .checked_add(1)
        .filter(|&v| v <= super::super::MAX_AUTO_INCREMENT_VALUE)
        .ok_or_else(|| OxidbError::AutoIncrementOverflow {
            table_column: format!("{table}.{col}"),
            max_value: super::super::MAX_AUTO_INCREMENT_VALUE,
        })?;
    write_seq(executor, table, col, next)?;
    Ok(next)
}

/// Advance the sequence if an explicit inserted/updated value exceeds it.
pub(crate) fn observe_seq<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
    col: &str,
    explicit: i64,
) -> Result<(), OxidbError> {
    let current = read_seq(executor, table, col)?;
    if explicit > current {
        write_seq(executor, table, col, explicit)?;
    }
    Ok(())
}

/// Delete sequence metadata belonging to `table`.
pub(crate) fn drop_table_seqs<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
) -> Result<(), OxidbError> {
    let prefix = format!("{SEQ_PREFIX}{table}.");
    // Collect only matching keys while the read guard is held; delete after
    // releasing it. Unrelated visible row values need never be copied.
    let mut keys = None::<RowBatch<u8>>;
    super::validate::visit_visible(executor, |key, _| {
        if key.starts_with(prefix.as_bytes()) {
            keys.get_or_insert_with(RowBatch::new).push_row(key.iter().copied());
        }
        Ok(())
    })?;
    if let Some(keys) = keys {
        for key in keys.iter() {
            super::foreign_key::delete_raw_key(executor, key)?;
        }
    }
    let mem_prefix = format!("{table}.");
    executor.auto_increment_state.retain(|k, _| !k.starts_with(&mem_prefix));
    Ok(())
}
