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
        DataType::Decimal(value) => Ok(AstLiteralValue::Decimal(*value)),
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
    // For admitted ASCII names none of the historical replacements can
    // affect the namespace. Integer Debug/Display both use signed decimal
    // digits, so render once without allocating the replacement strings.
    if let DataType::Integer(integer) = value {
        if unambiguous_legacy_namespace(table, column) {
            return format!("{table}_pk_{column}_{integer}").into_bytes();
        }
    }
    // Unqualified identifiers and noninteger legacy values retain their
    // original byte encoding (including the raw KV special case).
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
pub(crate) fn validate_primary_locator(
    table: &str,
    primary: &crate::core::common::types::ColumnDef,
    value: &DataType,
    key: &[u8],
) -> Result<(), OxidbError> {
    let invalid = || OxidbError::Execution("SQL row locator ownership could not be proven".into());
    let marker = b"_pk_";
    if !unambiguous_legacy_namespace(table, &primary.name)
        || !super::profile_rows::profile_value_matches(&primary.data_type, value)
        || value == &DataType::Null
        || key.windows(marker.len()).filter(|window| *window == marker).count() != 1
        || key != legacy_sql_primary_key(table, &primary.name, value)
    {
        return Err(invalid());
    }
    Ok(())
}

pub(crate) fn checked_indexed_update_key(
    table: &str,
    primary: &crate::core::common::types::ColumnDef,
    predicate: &crate::core::optimizer::SimplePredicate,
    key: Vec<u8>,
    row: &crate::core::types::JsonSafeMap,
) -> Result<Vec<u8>, OxidbError> {
    let invalid = || {
        OxidbError::Execution(
            "Indexed SQL mutation could not validate its row locator or predicate".into(),
        )
    };
    let value = row.0.get(primary.name.as_bytes()).ok_or_else(invalid)?;
    validate_primary_locator(table, primary, value, &key)?;
    if predicate.operator != "="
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

#[cfg(test)]
mod integer_locator_compatibility_tests {
    use super::*;

    // Historical implementation retained as an independent byte oracle,
    // never called by production fast-path code.
    fn historical(table: &str, column: &str, value: &DataType) -> Vec<u8> {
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

    #[test]
    fn fast_integer_locator_is_byte_exact_for_signed_namespaces_and_fallback_values() {
        let names = [
            "a",
            "ab",
            "A",
            "IntegerRecords",
            "StringRecords",
            "index",
            "unique",
            "a0",
            "a_b",
            "_lead",
            "x9_Y",
            "_pk_",
            "x_pk_y",
            "_kv_key",
            "",
            "Integer(",
            "String(\"",
            "a)b",
            "a-b",
            "a.b",
            "a b",
            "é",
            "雪",
            "a\nb",
        ];
        let mut integers = vec![
            i64::MIN,
            i64::MIN + 1,
            -1000000000000000000,
            -1,
            0,
            1,
            10,
            100,
            i64::MAX - 1,
            i64::MAX,
        ];
        for shift in 0..63 {
            let power = 1_i64 << shift;
            integers.extend([power, power - 1, -power, -power + 1]);
        }
        let mut state = 0xaac8_7319_fbc3_1d20_u64;
        for _ in 0..64 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            integers.push(state as i64);
        }
        for table in names {
            for column in names {
                for integer in &integers {
                    let value = DataType::Integer(*integer);
                    let actual = legacy_sql_primary_key(table, column, &value);
                    assert_eq!(
                        actual,
                        historical(table, column, &value),
                        "{table:?} {column:?} {integer}"
                    );
                    if unambiguous_legacy_namespace(table, column) {
                        assert_eq!(actual, format!("{table}_pk_{column}_{integer}").as_bytes());
                    }
                }
                for value in [
                    DataType::Null,
                    DataType::Boolean(true),
                    DataType::Boolean(false),
                    DataType::String("ordinary".into()),
                    DataType::String("Integer(3) String(\"hi\")".into()),
                    DataType::String("雪\"\n".into()),
                    DataType::RawBytes(vec![0, 1, 255]),
                ] {
                    assert_eq!(
                        legacy_sql_primary_key(table, column, &value),
                        historical(table, column, &value)
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "manual paired native release locator timing"]
    fn compare_exact_integer_locator_rendering() {
        let keys: Vec<_> = (0..100_000_i64)
            .map(|id| {
                (
                    if id % 3 == 0 { "IntegerRecords" } else { "StringRecords" },
                    if id % 2 == 0 { "primary_key" } else { "id" },
                    DataType::Integer(id.wrapping_mul(982451653).wrapping_sub(i64::MAX)),
                )
            })
            .collect();
        let run = |fast: bool| {
            let start = std::time::Instant::now();
            let mut checksum = 0_u64;
            for (table, column, value) in &keys {
                let key = if fast {
                    legacy_sql_primary_key(
                        std::hint::black_box(table),
                        std::hint::black_box(column),
                        std::hint::black_box(value),
                    )
                } else {
                    historical(
                        std::hint::black_box(table),
                        std::hint::black_box(column),
                        std::hint::black_box(value),
                    )
                };
                checksum = checksum
                    .wrapping_add(u64::from(*std::hint::black_box(&key).last().unwrap()))
                    .wrapping_add(key.len() as u64);
            }
            (checksum, start.elapsed().as_nanos())
        };
        let expected = run(false).0;
        assert_eq!(run(true).0, expected);
        for pair in 0..5 {
            for fast in [pair % 2 == 0, pair % 2 != 0] {
                let (checksum, ns) = run(fast);
                assert_eq!(checksum, expected);
                eprintln!("locator fast={fast} rows=100000 ns={ns}");
            }
        }
    }
}
