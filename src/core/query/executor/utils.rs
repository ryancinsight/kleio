use crate::core::common::OxidbError; // Changed
use crate::core::query::sql::ast::AstLiteralValue;
use crate::core::types::DataType; // Ensure this path is correct

// This function was already here from previous refactoring, ensure it's pub
pub fn compare_data_types(
    val1: &DataType,
    val2: &DataType,
    operator: &str,
) -> Result<bool, OxidbError> {
    // Changed
    match operator {
        "=" => Ok(val1 == val2),
        "!=" => Ok(val1 != val2),
        "<" | "<=" | ">" | ">=" => {
            match (val1, val2) {
                (DataType::Integer(i1), DataType::Integer(i2)) => match operator {
                    "<" => Ok(i1 < i2),
                    "<=" => Ok(i1 <= i2),
                    ">" => Ok(i1 > i2),
                    ">=" => Ok(i1 >= i2),
                    _ => unreachable!(),
                },
                (DataType::Float(f1), DataType::Float(f2)) => match operator {
                    "<" => Ok(f1.0 < f2.0),
                    "<=" => Ok(f1.0 <= f2.0),
                    ">" => Ok(f1.0 > f2.0),
                    ">=" => Ok(f1.0 >= f2.0),
                    _ => unreachable!(),
                },
                (DataType::Integer(i1), DataType::Float(f2)) => {
                    #[allow(clippy::cast_precision_loss)]
                    let f1 = *i1 as f64;
                    match operator {
                        "<" => Ok(f1 < f2.0),
                        "<=" => Ok(f1 <= f2.0),
                        ">" => Ok(f1 > f2.0),
                        ">=" => Ok(f1 >= f2.0),
                        _ => unreachable!(),
                    }
                }
                (DataType::Float(f1), DataType::Integer(i2)) => {
                    #[allow(clippy::cast_precision_loss)]
                    let f2 = *i2 as f64;
                    match operator {
                        "<" => Ok(f1.0 < f2),
                        "<=" => Ok(f1.0 <= f2),
                        ">" => Ok(f1.0 > f2),
                        ">=" => Ok(f1.0 >= f2),
                        _ => unreachable!(),
                    }
                }
                (DataType::String(s1), DataType::String(s2)) => match operator {
                    "<" => Ok(s1 < s2),
                    "<=" => Ok(s1 <= s2),
                    ">" => Ok(s1 > s2),
                    ">=" => Ok(s1 >= s2),
                    _ => unreachable!(),
                },
                (DataType::Null, _) | (_, DataType::Null) => Err(OxidbError::SqlParsing(format!( // Changed
                    "Ordered comparison ('{operator}') with NULL is not supported directly. Use IS NULL or IS NOT NULL."
                ))),
                _ => Err(OxidbError::Type(format!( // Changed
                    "Cannot apply ordered operator '{operator}' between {val1:?} and {val2:?}"
                ))),
            }
        }
        _ => Err(OxidbError::SqlParsing(format!("Unsupported operator: {operator}"))), // Changed
    }
}

// New helper function as planned
pub fn datatype_to_ast_literal(data_type: &DataType) -> Result<AstLiteralValue, OxidbError> {
    // Changed
    match data_type {
        DataType::Integer(i) => Ok(AstLiteralValue::Number(i.to_string())),
        DataType::String(s) => Ok(AstLiteralValue::String(s.clone())),
        DataType::Boolean(b) => Ok(AstLiteralValue::Boolean(*b)),
        DataType::Float(f) => Ok(AstLiteralValue::Number(f.0.to_string())), // Consider precision if needed
        DataType::Null => Ok(AstLiteralValue::Null),
        DataType::Map(_) => Err(OxidbError::NotImplemented{feature: // Changed
            "Cannot convert Map DataType to AstLiteralValue for SQL conditions".to_string(),
        }),
        DataType::JsonBlob(json_val) => {
            // Convert serde_json::Value to a string representation for AstLiteralValue::String
            // This might need refinement based on how JSON literals are handled in SQL (e.g., direct JSON type vs. string)
            Ok(AstLiteralValue::String(json_val.0.to_string()))
        }
        DataType::RawBytes(bytes) => {
            // Represent bytes as a hex string literal or handle as an error
            // For now, let's convert to a hex string, assuming it might be used in some contexts.
            // This might not be directly usable in all SQL condition contexts without specific function calls.
            Ok(AstLiteralValue::String(crate::core::common::hex::encode(bytes)))
        }
        DataType::Vector(vec) => {
            // Convert vector to a string representation for AST compatibility
            let vec_str = format!(
                "[{}]",
                vec.0
                    .data
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            );
            Ok(AstLiteralValue::String(vec_str))
        }
    }
}

/// The persisted SQL key encoding used by INSERT. Keep legacy bytes unchanged.
pub(super) fn unambiguous_legacy_namespace(table: &str, column: &str) -> bool {
    let identifier = |name: &str| {
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    identifier(table)
        && identifier(column)
        && !table.contains("_pk_")
        && !column.contains("_pk_")
        && column != "_kv_key"
}
pub(crate) fn legacy_sql_primary_key(table: &str, column: &str, value: &DataType) -> Vec<u8> {
    if let DataType::String(text) = value {
        if column == "_kv_key" {
            return text.as_bytes().to_vec();
        }
    }
    format!("{table}_pk_{column}_{value:?}")
        .replace("Integer(", "")
        .replace("String(\"", "")
        .replace("\")", "")
        .replace(')', "")
        .into_bytes()
}

/// Validate an indexed candidate against the table's PK and the original filter.
pub(super) fn checked_indexed_update_key(
    table: &str,
    primary: &crate::core::common::types::ColumnDef,
    predicate: &crate::core::optimizer::SimplePredicate,
    key: Vec<u8>,
    row: &crate::core::types::JsonSafeMap,
) -> Result<Vec<u8>, OxidbError> {
    use crate::core::common::types::ColumnType;
    let invalid =
        || OxidbError::Execution("Indexed UPDATE could not validate its row locator".into());
    let primary_value = row.0.get(primary.name.as_bytes()).ok_or_else(invalid)?;
    let primary_type_matches = matches!(
        (&primary.data_type, primary_value),
        (ColumnType::Integer, DataType::Integer(_))
            | (ColumnType::Text, DataType::String(_))
            | (ColumnType::Boolean, DataType::Boolean(_))
            | (ColumnType::Float, DataType::Float(_))
            | (ColumnType::Blob, DataType::RawBytes(_))
            | (ColumnType::Vector(_), DataType::Vector(_))
    );
    let marker = b"_pk_";
    // Raw text keys are unscoped. Multiple markers permit more than one
    // table boundary in the legacy encoding. Neither can prove ownership.
    if !primary_type_matches
        || (primary.name == "_kv_key" && matches!(primary_value, DataType::String(_)))
        || !key.strip_prefix(table.as_bytes()).is_some_and(|suffix| suffix.starts_with(marker))
        || key.windows(marker.len()).filter(|window| *window == marker).count() != 1
        || key != legacy_sql_primary_key(table, &primary.name, primary_value)
        || predicate.operator != "="
        || predicate.value == DataType::Null
        || row.0.get(predicate.column.as_bytes()) != Some(&predicate.value)
    {
        return Err(invalid());
    }
    Ok(key)
}

#[cfg(test)]
mod indexed_update_locator_tests {
    use super::*;
    use crate::core::common::types::{ColumnDef, ColumnType};
    use crate::core::optimizer::SimplePredicate;
    use crate::core::types::JsonSafeMap;

    #[test]
    fn checks_indexed_update_ownership_and_predicate() {
        let primary = ColumnDef {
            name: "id".into(),
            data_type: ColumnType::Integer,
            is_primary_key: true,
            is_unique: true,
            is_nullable: false,
            is_auto_increment: false,
        };
        let row = JsonSafeMap([(b"id".to_vec(), DataType::Integer(42))].into());
        let matching = SimplePredicate {
            column: "id".into(),
            operator: "=".into(),
            value: DataType::Integer(42),
        };
        let stale = SimplePredicate { value: DataType::Integer(43), ..matching.clone() };
        let key = legacy_sql_primary_key("target", "id", &DataType::Integer(42));
        let other = legacy_sql_primary_key("archive", "id", &DataType::Integer(42));
        let unverified = legacy_sql_primary_key("old_pk_name", "id", &DataType::Integer(42));
        assert_eq!(
            checked_indexed_update_key("target", &primary, &matching, key.clone(), &row).unwrap(),
            key
        );
        assert!(checked_indexed_update_key("target", &primary, &matching, other, &row).is_err());
        assert!(checked_indexed_update_key("target", &primary, &stale, key, &row).is_err());
        assert!(checked_indexed_update_key("old_pk_name", &primary, &matching, unverified, &row)
            .is_err());
    }
}
