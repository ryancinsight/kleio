use crate::core::common::{serialization::deserialize_data_type, OxidbError};
use crate::core::execution::Tuple;
use crate::core::types::{schema::Schema, DataType};

/// Decode a stored row as typed SQL cells in schema order.
pub(super) fn hydrate(key: &[u8], bytes: &[u8], schema: &Schema) -> Result<Tuple, OxidbError> {
    let row = deserialize_data_type(bytes).map_err(|err| {
        OxidbError::Deserialization(format!(
            "Failed to deserialize row data for key {:?}: {err}",
            String::from_utf8_lossy(key)
        ))
    })?;
    let DataType::Map(map) = row else {
        return Err(OxidbError::Internal(format!("Expected row map for key {key:?}")));
    };
    Ok(schema
        .columns
        .iter()
        .map(|column| map.0.get(column.name.as_bytes()).cloned().unwrap_or(DataType::Null))
        .collect())
}
