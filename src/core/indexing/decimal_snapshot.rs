//! Shared immutable derived Decimal lookup. Keys are never persisted;
//! v3 stores only the authoritative catalog descriptor in the physical WAL.
use crate::core::common::types::{ColumnType, Decimal, DecimalType};
use crate::core::common::OxidbError;
use crate::core::indexing::decimal_key::{DecimalIndexComparison, DecimalIndexKeyCodec};
use crate::core::query::executor::profile_rows::{
    collect_profile_schemas_iter, decode_profile_row,
};
use crate::core::types::DataType;

pub(crate) const MAX_VISIBLE_ENTRIES: usize = 100_000;
pub(crate) const MAX_VISIBLE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_INDEX_ROWS: usize = 1_024;

pub(crate) fn index_error(message: impl std::fmt::Display) -> OxidbError {
    OxidbError::Index(message.to_string())
}
/// Read-only derived index. Obtain a temporary borrow through a connection
/// callback; it cannot be retained for another revision.
#[derive(Debug)]
pub struct DecimalIndexSnapshot {
    // Sorted, validated compact scratch is the index itself. No duplicated
    // posting lists, file-backed provider or independent durability authority.
    keys: Vec<([u8; 16], i64)>,
    table: String,
    column: String,
    spec: DecimalType,
    null_keys: Vec<i64>,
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
        self.null_keys.len()
    }

    /// Exact IS NULL primary locators in signed integer order.
    pub fn null_primary_keys(&self) -> &[i64] {
        &self.null_keys
    }

    /// Exact IS NOT NULL primary locators in numeric Decimal/PK order.
    pub fn nonnull_primary_keys(&self) -> impl Iterator<Item = i64> + '_ {
        self.keys.iter().map(|(_, pk)| *pk)
    }

    /// Return integer primary keys in exact numeric Decimal/PK order. NULL
    /// ordinary comparisons match nothing. At most 1,024 locators can return.
    pub fn lookup(
        &self,
        comparison: DecimalIndexComparison,
        threshold: Option<Decimal>,
    ) -> Result<Vec<i64>, OxidbError> {
        let selection = self.plan_lookup(comparison, threshold)?;
        let mut result = Vec::new();
        result.try_reserve_exact(selection.len()).map_err(index_error)?;
        result.extend(selection.primary_keys());
        Ok(result)
    }

    /// Resolve at most two index windows without allocating candidate keys.
    /// Callers can inspect the exact cardinality before choosing an access path.
    pub(crate) fn plan_lookup(
        &self,
        comparison: DecimalIndexComparison,
        threshold: Option<Decimal>,
    ) -> Result<DecimalLookup<'_>, OxidbError> {
        let codec = DecimalIndexKeyCodec::new(self.spec);
        let windows = codec.ranges(comparison, threshold).map_err(index_error)?.map(|range| {
            range.map(|range| {
                let first = self.keys.partition_point(|(key, _)| *key < range.first);
                let last = self.keys.partition_point(|(key, _)| *key <= range.last);
                (first, last)
            })
        });
        let count = windows.iter().flatten().map(|(first, last)| last - first).sum();
        Ok(DecimalLookup { keys: &self.keys, windows, count })
    }
}

/// Borrowed, allocation-free selection of exact numeric windows.
pub(crate) struct DecimalLookup<'a> {
    keys: &'a [([u8; 16], i64)],
    windows: [Option<(usize, usize)>; 2],
    count: usize,
}

impl DecimalLookup<'_> {
    pub(crate) fn len(&self) -> usize {
        self.count
    }

    pub(crate) fn primary_keys(&self) -> impl Iterator<Item = i64> + '_ {
        self.windows
            .iter()
            .flatten()
            .flat_map(|&(first, last)| self.keys[first..last].iter().map(|(_, pk)| *pk))
    }
}

pub(crate) struct Prepared {
    spec: DecimalType,
    keys: Vec<([u8; 16], i64)>,
    null_keys: Vec<i64>,
}

pub(crate) fn prepare<'a, I>(
    rows: I,
    table: &str,
    column: &str,
    unique: bool,
) -> Result<Prepared, OxidbError>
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
    let mut null_keys = Vec::new();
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
            DataType::Null => {
                if null_keys.len() == null_keys.capacity() {
                    let additional =
                        null_keys.capacity().max(4).min(MAX_INDEX_ROWS - null_keys.len());
                    null_keys.try_reserve_exact(additional).map_err(index_error)?;
                }
                null_keys.push(pk);
            }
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
    null_keys.sort_unstable();
    for pair in keys.windows(2) {
        if pair[0] == pair[1] {
            return Err(index_error("Duplicate canonical Decimal row locator"));
        }
        if unique && pair[0].0 == pair[1].0 {
            return Err(OxidbError::ConstraintViolation("Duplicate nonnull Decimal value".into()));
        }
    }
    Ok(Prepared { spec, keys, null_keys })
}

pub(crate) fn build(prepared: Prepared, table: &str, column: &str) -> DecimalIndexSnapshot {
    DecimalIndexSnapshot {
        keys: prepared.keys,
        table: table.into(),
        column: column.into(),
        spec: prepared.spec,
        null_keys: prepared.null_keys,
    }
}
