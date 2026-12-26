use super::{data_type_to_value, Connection, QueryResult};
use crate::core::common::types::Value;
use crate::core::common::OxidbError;
use crate::core::query::commands::{
    Command, ConditionValue, SelectColumnSpec, SqlConditionTree, SqlSimpleCondition,
};
use crate::core::query::executor::profile_rows::{collect_profile_schemas, decode_profile_row};
use crate::core::storage::engine::SimpleFileKvStore;
use crate::core::types::{DataType, Schema};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Receipt after a reviewed legacy snapshot has been imported, closed,
/// reopened and compared through the typed SQL and primary-key interfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyMigrationReceipt {
    pub profile_directory: PathBuf,
    pub tables: usize,
    pub rows: usize,
}

pub(super) struct ReviewedTable {
    pub(super) schema: Schema,
    pub(super) rows: BTreeMap<i64, Vec<DataType>>,
}

impl Connection {
    /// Import an explicitly reviewed, detached legacy main snapshot into a
    /// new leased profile v1. This is not crash recovery or reinterpretation
    /// of a legacy WAL: the original file has no trustworthy historical
    /// decision evidence. The caller must review and close the source and
    /// supply a standalone immutable copy of the intended committed rows.
    ///
    /// Preflight is read-only and completes before creating the absent
    /// destination root. A staged profile under that exclusive root is
    /// published as the "profile" child only after a closed/reopened SQL
    /// and primary-key comparison. The original source is never altered.
    /// A failed import is not published; any staging evidence is retained.
    pub fn migrate_reviewed_legacy_snapshot(
        source_snapshot: impl AsRef<Path>,
        destination_root: impl AsRef<Path>,
    ) -> Result<LegacyMigrationReceipt, OxidbError> {
        let source = source_snapshot.as_ref();
        let destination = destination_root.as_ref();
        let tables = prepare_reviewed_tables(source)?;
        import_reviewed_tables(&tables, destination, false)
    }
}

pub(super) fn write_import_transaction(
    db: &mut Connection,
    tables: &BTreeMap<String, ReviewedTable>,
    mut after_row: impl FnMut(usize) -> Result<(), OxidbError>,
) -> Result<(), OxidbError> {
    db.execute("BEGIN")?;
    let write_result = (|| {
        let mut count = 0usize;
        for (name, table) in tables {
            db.query_command(Command::CreateTable {
                table_name: name.clone(),
                columns: table.schema.columns.clone(),
                if_not_exists: false,
            })?;
            for row in table.rows.values() {
                db.query_command(Command::SqlInsert {
                    table_name: name.clone(),
                    columns: None,
                    values: crate::core::query::row_batch::RowBatch::from_single(row.clone()),
                })?;
                count = count
                    .checked_add(1)
                    .ok_or_else(|| OxidbError::Storage("Migration row count overflow".into()))?;
                after_row(count)?;
            }
        }
        Ok::<(), OxidbError>(())
    })();
    if let Err(error) = write_result {
        if let Err(rollback) = db.execute("ROLLBACK") {
            return Err(OxidbError::Storage(format!(
                "Migration write failed: {error}; rollback outcome uncertain: {rollback}"
            )));
        }
        return Err(error);
    }
    db.execute("COMMIT")?;
    Ok(())
}

pub(super) fn import_reviewed_tables(
    tables: &BTreeMap<String, ReviewedTable>,
    destination: &Path,
    decimal: bool,
) -> Result<LegacyMigrationReceipt, OxidbError> {
    // Reject enclosing profiles before creating even the staging root.
    super::profile_admission::reject_leased_profile_ancestor(destination)?;
    // Exclusive creation, not create_dir_all or overwrite of an existing root.
    std::fs::create_dir(destination)?;
    let staging = destination.join("staging");
    let published = destination.join("profile");
    let open = |path: &Path| {
        if decimal {
            Connection::open_decimal_transactional(path)
        } else {
            Connection::open_transactional(path)
        }
    };
    let mut db = open(&staging)?;
    write_import_transaction(&mut db, tables, |_| Ok(()))?;
    drop(db);
    let mut verified = open(&staging)?;
    verify_imported_tables(&mut verified, tables)?;
    drop(verified);
    match std::fs::symlink_metadata(&published) {
        Ok(_) => {
            return Err(OxidbError::Storage("Migration publication target already exists".into()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    std::fs::rename(&staging, &published)?;
    Ok(LegacyMigrationReceipt {
        profile_directory: published,
        tables: tables.len(),
        rows: tables.values().map(|table| table.rows.len()).sum(),
    })
}
fn prepare_reviewed_tables(source: &Path) -> Result<BTreeMap<String, ReviewedTable>, OxidbError> {
    let raw_rows = SimpleFileKvStore::read_reviewed_legacy_snapshot(source)?;
    let schemas = collect_profile_schemas(&raw_rows)?;
    let mut rows_by_table: BTreeMap<String, BTreeMap<i64, Vec<DataType>>> = BTreeMap::new();
    for (key, bytes) in raw_rows {
        if key.starts_with(b"schema:") {
            continue;
        }
        let (table, pk, values) = decode_profile_row(&key, &bytes, &schemas)?;
        if rows_by_table.entry(table.to_owned()).or_default().insert(pk, values).is_some() {
            return Err(OxidbError::Storage(
                "Duplicate canonical primary key in reviewed snapshot".into(),
            ));
        }
    }
    Ok(schemas
        .into_iter()
        .map(|(table, schema)| {
            let rows = rows_by_table.remove(&table).unwrap_or_default();
            (table, ReviewedTable { schema, rows })
        })
        .collect())
}

fn exact_values_equal(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| match (a, b) {
            (Value::Decimal(a), Value::Decimal(b)) => {
                a.coefficient() == b.coefficient() && a.scale() == b.scale()
            }
            _ => a == b,
        })
}

fn verify_imported_tables(
    connection: &mut Connection,
    expected: &BTreeMap<String, ReviewedTable>,
) -> Result<(), OxidbError> {
    for (name, table) in expected {
        if connection.executor.get_table_schema(name)?.as_deref() != Some(&table.schema) {
            return Err(OxidbError::Storage("Migrated schema constraints or types differ".into()));
        }
        let primary =
            table.schema.columns.iter().position(|col| col.is_primary_key).ok_or_else(|| {
                OxidbError::Storage("Missing primary key schema after migration".into())
            })?;
        let primary_name = &table.schema.columns[primary].name;
        let expected_columns: Vec<_> =
            table.schema.columns.iter().map(|col| col.name.clone()).collect();
        let QueryResult::Data(all) = connection.query_command(Command::Select {
            columns: SelectColumnSpec::All,
            source: name.clone(),
            condition: None,
            order_by: None,
            limit: None,
        })?
        else {
            return Err(OxidbError::Storage(
                "Migration verification did not produce a typed scan".into(),
            ));
        };
        if all.columns != expected_columns || all.rows.len() != table.rows.len() {
            return Err(OxidbError::Storage("Migrated table schema or row count differs".into()));
        }
        let mut observed = HashMap::new();
        for row in all.rows {
            let Some(Value::Integer(pk)) = row.values.get(primary) else {
                return Err(OxidbError::Storage(
                    "Migrated scan produced an invalid primary key".into(),
                ));
            };
            if observed.insert(*pk, row.values).is_some() {
                return Err(OxidbError::Storage(
                    "Migrated scan produced duplicate primary key".into(),
                ));
            }
        }
        for (&pk, expected_values) in &table.rows {
            let expected_values: Vec<_> =
                expected_values.iter().cloned().map(data_type_to_value).collect();
            if !observed
                .get(&pk)
                .is_some_and(|observed| exact_values_equal(observed, &expected_values))
            {
                return Err(OxidbError::Storage(
                    "Migrated typed scan differs from reviewed rows".into(),
                ));
            }
            let QueryResult::Data(indexed) = connection.query_command(Command::Select {
                columns: SelectColumnSpec::All,
                source: name.clone(),
                condition: Some(SqlConditionTree::Comparison(SqlSimpleCondition {
                    column: primary_name.clone(),
                    operator: "=".into(),
                    value: ConditionValue::Literal(DataType::Integer(pk)),
                })),
                order_by: None,
                limit: None,
            })?
            else {
                return Err(OxidbError::Storage(
                    "Migration primary-key lookup did not produce rows".into(),
                ));
            };
            if indexed.columns != expected_columns
                || indexed.rows.len() != 1
                || !exact_values_equal(&indexed.rows[0].values, &expected_values)
            {
                return Err(OxidbError::Storage(
                    "Migrated primary-key lookup differs from reviewed rows".into(),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_comparison_preserves_numeric_storage_types() {
        let integer = [Value::Integer(1024)];
        let float = [Value::Float(1024.0)];
        assert!(exact_values_equal(&integer, &integer));
        assert!(exact_values_equal(&float, &float));
        assert!(!exact_values_equal(&integer, &float));
        assert!(!exact_values_equal(&float, &integer));
    }
}
