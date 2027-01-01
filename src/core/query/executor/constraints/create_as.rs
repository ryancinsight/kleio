//! CREATE TABLE AS owns the result before writing the destination. All
//! row writes and the schema change use the caller's transaction.
use super::super::relational::{ast::ExtQuery, execute_query, TableData};
use super::super::QueryExecutor;
use super::ddl_ops::exec_create_table;
use super::foreign_key::put_raw_key;
use super::row_codec::{encode_row_key, encode_row_map};
use crate::core::common::types::ColumnType;
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::{schema::ColumnDef, DataType};
use std::collections::HashMap;

pub(super) fn infer(data: &TableData, slot: usize) -> Result<ColumnType, OxidbError> {
    for row in &data.rows {
        return Ok(match &row.cells()[slot] {
            DataType::Integer(_) => ColumnType::Integer,
            DataType::Float(_) => ColumnType::Float,
            DataType::String(_) => ColumnType::Text,
            DataType::Boolean(_) => ColumnType::Boolean,
            DataType::RawBytes(_) => ColumnType::Blob,
            DataType::Decimal(_) => ColumnType::Numeric,
            DataType::Date(_) => ColumnType::Date,
            DataType::Time(_) => ColumnType::Time,
            DataType::Timestamp(_) => ColumnType::Timestamp,
            DataType::TimestampTz(_) => ColumnType::TimestampTz,
            DataType::Interval(_) => ColumnType::Interval,
            DataType::JsonBlob(_) => ColumnType::Jsonb,
            DataType::Uuid(_) => ColumnType::Uuid,
            DataType::Null => continue,
            _ => return Err(OxidbError::Type("Unsupported CTAS value".into())),
        });
    }
    Err(OxidbError::Type("Cannot infer type of empty or all-NULL CTAS column".into()))
}

pub(super) fn create_as<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    name: String,
    optional: bool,
    query: &ExtQuery,
) -> Result<(), OxidbError> {
    if optional && executor.get_table_schema(&name)?.is_some() {
        return Ok(());
    }
    let data = execute_query(executor, query, &[], &HashMap::new())?;
    let mut cols = Vec::with_capacity(data.layout.len());
    for (i, column) in data.column_names().into_iter().enumerate() {
        cols.push(ColumnDef::new(column, infer(&data, i)?, true));
    }
    exec_create_table(executor, name.clone(), false, cols, Vec::new())?;
    let schema =
        executor.get_table_schema(&name)?.ok_or_else(|| OxidbError::TableNotFound(name.clone()))?;
    for row in data.rows {
        let mut map = HashMap::with_capacity(schema.columns.len());
        for (col, value) in schema.columns.iter().zip(row.into_boxed().into_vec()) {
            let value = super::super::parity_types::coerce_and_validate(
                &col.data_type,
                value,
                &name,
                &col.name,
            )?;
            map.insert(col.name.as_bytes().to_vec(), value);
        }
        let key = encode_row_key(&name, &schema, &map)?;
        put_raw_key(executor, key, encode_row_map(&map)?)?;
    }
    Ok(())
}
