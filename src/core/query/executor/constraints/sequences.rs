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

/// Collected sequence keys, separated from the row keys before mutation.
pub(super) struct TableSequenceKeys<'a> {
    table: &'a str,
    prefix: String,
    keys: Option<RowBatch<u8>>,
}

impl<'a> TableSequenceKeys<'a> {
    pub(super) fn new(table: &'a str) -> Self {
        Self { table, prefix: format!("{SEQ_PREFIX}{table}."), keys: None }
    }

    pub(super) fn observe(&mut self, key: &[u8]) {
        if key.starts_with(self.prefix.as_bytes()) {
            self.keys.get_or_insert_with(RowBatch::new).push_row(key.iter().copied());
        }
    }

    pub(super) fn delete<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
        self,
        executor: &mut super::super::QueryExecutor<S>,
    ) -> Result<(), OxidbError> {
        if let Some(keys) = self.keys {
            for key in keys.iter() {
                super::foreign_key::delete_raw_key(executor, key)?;
            }
        }
        let mem_prefix = format!("{}.", self.table);
        executor.auto_increment_state.retain(|k, _| !k.starts_with(&mem_prefix));
        Ok(())
    }
}

/// Delete sequence metadata belonging to `table`.
pub(crate) fn drop_table_seqs<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
) -> Result<(), OxidbError> {
    let mut keys = TableSequenceKeys::new(table);
    super::validate::visit_visible(executor, |key, _| {
        keys.observe(key);
        Ok(())
    })?;
    keys.delete(executor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collected_sequence_keys_are_exact_prefix_and_stable() {
        let mut keys = TableSequenceKeys::new("item");
        for key in [
            b"sys:seq:items.id".as_slice(),
            b"sys:seq:item.second",
            b"item_pk_id_1",
            b"sys:other:item.id",
            b"sys:seq:item.first",
        ] {
            keys.observe(key);
        }
        let keys = keys.keys.unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(&keys[0], b"sys:seq:item.second");
        assert_eq!(&keys[1], b"sys:seq:item.first");
    }
}
