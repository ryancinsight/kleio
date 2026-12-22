//! Experimental callback-scoped, rebuilt Decimal index. Never installed as a
//! SQL index and never written inside the authoritative profile directory.
use super::Connection;
use crate::core::common::types::{ColumnType, Decimal, DecimalType};
use crate::core::common::OxidbError;
use crate::core::indexing::decimal_key::{DecimalIndexComparison, DecimalIndexKeyCodec};
use crate::core::query::executor::profile_rows::{
    collect_profile_schemas_iter, decode_profile_row,
};
use crate::core::types::DataType;
use std::collections::HashSet;

const MAX_VISIBLE_ENTRIES: usize = 100_000;
const MAX_VISIBLE_BYTES: usize = 64 * 1024 * 1024;
const MAX_INDEX_ROWS: usize = 1_024;

fn index_error(message: impl std::fmt::Display) -> OxidbError {
    OxidbError::Index(message.to_string())
}
/// Read-only, ephemeral derived index. Obtain a temporary borrow through the
/// connection's scoped callback; it cannot be retained for another revision.
pub struct DecimalIndexSnapshot {
    // Sorted, validated compact scratch is the index itself. No duplicated
    // posting lists, file-backed provider or independent durability authority.
    keys: Vec<([u8; 16], i64)>,
    table: String,
    column: String,
    spec: DecimalType,
    null_rows: usize,
}

impl DecimalIndexSnapshot {
    pub fn table(&self) -> &str {
        &self.table
    }
    pub fn column(&self) -> &str {
        &self.column
    }
    pub fn descriptor(&self) -> DecimalType {
        self.spec
    }
    pub fn indexed_rows(&self) -> usize {
        self.keys.len()
    }
    pub fn null_rows(&self) -> usize {
        self.null_rows
    }

    /// Return integer primary keys in exact numeric Decimal/PK order. NULL
    /// ordinary comparisons match nothing. At most 1,024 locators can return.
    pub fn lookup(
        &self,
        comparison: DecimalIndexComparison,
        threshold: Option<Decimal>,
    ) -> Result<Vec<i64>, OxidbError> {
        let codec = DecimalIndexKeyCodec::new(self.spec);
        let windows = codec.ranges(comparison, threshold).map_err(index_error)?.map(|range| {
            range.map(|range| {
                let first = self.keys.partition_point(|(key, _)| *key < range.first);
                let last = self.keys.partition_point(|(key, _)| *key <= range.last);
                (first, last)
            })
        });
        let mut result = Vec::new();
        let count = windows.iter().flatten().map(|(first, last)| last - first).sum();
        result.try_reserve_exact(count).map_err(index_error)?;
        for (first, last) in windows.into_iter().flatten() {
            result.extend(self.keys[first..last].iter().map(|(_, pk)| *pk));
        }
        Ok(result)
    }
}

struct Prepared {
    spec: DecimalType,
    keys: Vec<([u8; 16], i64)>,
    null_rows: usize,
}

fn prepare<'a, I>(rows: I, table: &str, column: &str, unique: bool) -> Result<Prepared, OxidbError>
where
    I: Iterator<Item = (&'a [u8], &'a [u8])> + Clone,
{
    // Preflight before allocating schema/row scratch.
    let mut entries = 0_usize;
    let mut bytes = 0_usize;
    for (key, value) in rows.clone() {
        entries =
            entries.checked_add(1).ok_or_else(|| index_error("Visible entry bound exceeded"))?;
        bytes = bytes
            .checked_add(key.len())
            .and_then(|n| n.checked_add(value.len()))
            .ok_or_else(|| index_error("Visible byte bound exceeded"))?;
        if entries > MAX_VISIBLE_ENTRIES || bytes > MAX_VISIBLE_BYTES {
            return Err(index_error(
                "Derived Decimal visible scan exceeds 100,000 entries or 64 MiB",
            ));
        }
    }
    let schemas = collect_profile_schemas_iter(rows.clone(), true)?;
    let schema = schemas.get(table).ok_or_else(|| index_error("Unknown Decimal snapshot table"))?;
    let (column_index, definition) = schema
        .columns
        .iter()
        .enumerate()
        .find(|(_, definition)| definition.name == column)
        .ok_or_else(|| index_error("Unknown Decimal snapshot column"))?;
    let ColumnType::Decimal(spec) = definition.data_type else {
        return Err(index_error("Snapshot column is not DECIMAL"));
    };
    let codec = DecimalIndexKeyCodec::new(spec);
    let mut keys = Vec::new();
    let mut null_rows = 0;
    let mut owner_rows = 0;
    for (key, value) in rows {
        if key.starts_with(b"schema:") {
            continue;
        }
        let (row_table, pk, mut values) = decode_profile_row(key, value, &schemas)?;
        if row_table != table {
            continue;
        }
        if owner_rows == MAX_INDEX_ROWS {
            return Err(index_error("Derived Decimal index exceeds 1,024 owning rows"));
        }
        owner_rows += 1;
        match values.swap_remove(column_index) {
            DataType::Null => null_rows += 1,
            DataType::Decimal(value) => {
                let key = codec
                    .encode(Some(value))
                    .map_err(index_error)?
                    .ok_or_else(|| index_error("Explicit Decimal key missing"))?;
                if keys.len() == keys.capacity() {
                    let additional = keys.capacity().max(4).min(MAX_INDEX_ROWS - keys.len());
                    keys.try_reserve_exact(additional).map_err(index_error)?;
                }
                keys.push((key, pk));
            }
            _ => return Err(index_error("Snapshot row disagrees with declared Decimal type")),
        }
    }
    keys.sort_unstable();
    for pair in keys.windows(2) {
        if pair[0] == pair[1] {
            return Err(index_error("Duplicate canonical Decimal row locator"));
        }
        if unique && pair[0].0 == pair[1].0 {
            return Err(OxidbError::ConstraintViolation("Duplicate nonnull Decimal value".into()));
        }
    }
    Ok(Prepared { spec, keys, null_rows })
}

fn build(prepared: Prepared, table: &str, column: &str) -> DecimalIndexSnapshot {
    DecimalIndexSnapshot {
        keys: prepared.keys,
        table: table.into(),
        column: column.into(),
        spec: prepared.spec,
        null_rows: prepared.null_rows,
    }
}
impl Connection {
    /// Build a temporary exact Decimal secondary lookup from one authoritative
    /// committed v2 snapshot and lend it only to the callback. This does not
    /// alter SQL schema, create a persistent index, enforce a future SQL
    /// constraint, or accelerate future query execution. Active transactions
    /// are rejected; after SQL mutation a new callback rebuilds the snapshot.
    ///
    /// A borrow cannot escape the callback:
    /// ```compile_fail
    /// use kleio::{Connection, DecimalIndexSnapshot};
    /// fn escape(db: &mut Connection) -> &DecimalIndexSnapshot {
    ///     db.with_decimal_index_snapshot("samples", "amount", false,
    ///        |snapshot| Ok(snapshot)).unwrap()
    /// }
    /// ```
    pub fn with_decimal_index_snapshot<R>(
        &mut self,
        table: &str,
        column: &str,
        validate_unique: bool,
        use_snapshot: impl FnOnce(&DecimalIndexSnapshot) -> Result<R, OxidbError>,
    ) -> Result<R, OxidbError> {
        if !self.executor.physical_authority
            || !self.executor.decimal_profile
            || self.executor.poisoned
            || self.executor.transaction_manager.current_active_transaction_id().is_some()
        {
            return Err(index_error(
                "Derived Decimal snapshot requires an idle healthy leased v2 connection",
            ));
        }
        let committed: HashSet<_> = self
            .executor
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0)
            .collect();
        let prepared = {
            let store = self
                .executor
                .store
                .read()
                .map_err(|error| OxidbError::LockTimeout(error.to_string()))?;
            // Two fresh iterators share the read lock and visibility set. A
            // cloneable iterator factory avoids materializing the whole store.
            let rows = store.visible_rows(0, &committed);
            prepare(rows, table, column, validate_unique)?
        };
        let snapshot = build(prepared, table, column);
        use_snapshot(&snapshot)
    }
}

#[cfg(test)]
mod tests;
