//! Query parsing module.
//!
//! This module provides SQL query parsing functionality.

use crate::core::common::OxidbError;
use crate::core::query::commands::Command;
use crate::core::query::sql::ast::Statement;
use crate::core::query::sql::parser::SqlParser;
use crate::core::query::sql::tokenizer::Tokenizer;
use crate::core::query::sql::translator::{
    translate_ast_to_command, translate_bound_ast, validate_select_shape, BindValue,
};

/// Parse a query string into a Command.
///
/// This function parses SQL queries into internal command representations.
///
/// # Arguments
///
/// * `query_str` - The query string to parse
///
/// # Returns
///
/// * `Ok(Command)` - The parsed command
/// * `Err(OxidbError)` - If parsing fails
///
/// # Errors
///
/// This function will return an error if:
/// - SQL tokenization fails
/// - SQL parsing fails due to invalid syntax
pub fn parse_query(query_str: &str) -> Result<Command, OxidbError> {
    let (statement, _) = parse_statement(query_str)?;
    translate_ast_to_command(statement)
}

pub(crate) fn parse_query_transactional(query_str: &str) -> Result<Command, OxidbError> {
    let (statement, _) = parse_statement(query_str)?;
    validate_select_shape(&statement, true)?;
    translate_ast_to_command(statement)
}
pub(crate) fn parse_query_with_params(
    query_str: &str,
    params: &[impl BindValue],
) -> Result<Command, OxidbError> {
    parse_query_with_params_mode(query_str, params, false)
}

pub(crate) fn parse_query_with_params_transactional(
    query_str: &str,
    params: &[impl BindValue],
) -> Result<Command, OxidbError> {
    parse_query_with_params_mode(query_str, params, true)
}

fn parse_query_with_params_mode(
    query_str: &str,
    params: &[impl BindValue],
    strict_profile: bool,
) -> Result<Command, OxidbError> {
    let (statement, expected) = parse_statement(query_str)?;
    if expected != params.len() {
        return Err(OxidbError::InvalidInput {
            message: format!("Expected {expected} SQL parameters, received {}", params.len()),
        });
    }
    if strict_profile {
        validate_select_shape(&statement, true)?;
    }
    translate_bound_ast(statement, params)
}
/// Retain literal lexemes until the leased DECIMAL profile has its actual
/// schema. Preserve the existing arity and strict shape checks.
pub(crate) fn parse_decimal_statement(sql: &str, arity: usize) -> Result<Statement, OxidbError> {
    let (statement, expected) = parse_statement_mode(sql, true)?;
    if expected != arity {
        return Err(OxidbError::InvalidInput {
            message: format!("Expected {expected} SQL parameters, received {arity}"),
        });
    }
    super::sql::translator::validate_select_shape_mode(&statement, true, true)?;
    Ok(statement)
}

pub(crate) fn parse_query_decimal_deferred(
    sql: &str,
    params: &[crate::core::common::types::Value],
) -> Result<Command, OxidbError> {
    Ok(Command::ParameterizedSql {
        statement: parse_decimal_statement(sql, params.len())?,
        parameters: params.to_vec(),
    })
}
fn parse_statement(query_str: &str) -> Result<(Statement, usize), OxidbError> {
    parse_statement_mode(query_str, false)
}
fn parse_statement_mode(
    query_str: &str,
    decimal_profile: bool,
) -> Result<(Statement, usize), OxidbError> {
    // Tokenize the query
    let mut tokenizer = if decimal_profile {
        Tokenizer::new_decimal_profile(query_str)
    } else {
        Tokenizer::new(query_str)
    };
    let tokens = tokenizer
        .tokenize()
        .map_err(|e| OxidbError::SqlParsing(format!("SQL tokenizer error: {e}")))?;

    // Parse SQL
    let mut parser = if decimal_profile {
        SqlParser::new_decimal_profile(tokens)
    } else {
        SqlParser::new(tokens)
    };
    let statement =
        parser.parse().map_err(|e| OxidbError::SqlParsing(format!("SQL parse error: {e}")))?;

    Ok((statement, parser.parameter_count()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::query::commands::SelectColumnSpec;

    #[test]
    fn test_parse_sql_select() {
        let result = parse_query("SELECT * FROM users");
        match result {
            Ok(Command::Select { columns, source, condition, order_by: _, limit: _ }) => {
                assert_eq!(columns, SelectColumnSpec::All);
                assert_eq!(source, "users");
                assert!(condition.is_none());
            }
            _ => assert!(false, "Expected SELECT command for simple SQL"),
        }
    }

    #[test]
    fn test_parse_sql_select_with_where() {
        let result = parse_query("SELECT name, age FROM users WHERE age > 18");
        match result {
            Ok(Command::Select { columns, source, condition, order_by: _, limit: _ }) => {
                assert_eq!(
                    columns,
                    SelectColumnSpec::Specific(vec!["name".to_string(), "age".to_string()])
                );
                assert_eq!(source, "users");
                assert!(condition.is_some());
            }
            _ => assert!(false, "Expected SELECT command for SQL with WHERE"),
        }
    }

    #[test]
    fn test_parse_sql_update() {
        let result = parse_query("UPDATE users SET name = 'John', age = 30 WHERE id = 1");
        match result {
            Ok(Command::Update { source, assignments, condition }) => {
                assert_eq!(source, "users");
                assert_eq!(assignments.len(), 2);
                assert_eq!(assignments[0].column, "name");
                assert_eq!(assignments[1].column, "age");
                assert!(condition.is_some());
            }
            _ => assert!(false, "Expected UPDATE command for SQL"),
        }
    }

    #[test]
    fn test_parse_sql_insert() {
        let result = parse_query("INSERT INTO users (name, age) VALUES ('Alice', 25)");
        match result {
            Ok(Command::SqlInsert { table_name, columns, values }) => {
                assert_eq!(table_name, "users");
                assert_eq!(columns, Some(vec!["name".to_string(), "age".to_string()]));
                assert_eq!(values.len(), 1);
            }
            _ => assert!(false, "Expected SqlInsert command"),
        }
    }

    #[test]
    fn test_parse_sql_delete() {
        let result = parse_query("DELETE FROM users WHERE id = 1");
        match result {
            Ok(Command::SqlDelete { table_name, condition }) => {
                assert_eq!(table_name, "users");
                assert!(condition.is_some());
            }
            _ => assert!(false, "Expected SqlDelete command"),
        }
    }

    #[test]
    fn test_parse_sql_create_table() {
        let result = parse_query("CREATE TABLE users (id INTEGER, name TEXT)");
        match result {
            Ok(Command::CreateTable { table_name, columns }) => {
                assert_eq!(table_name, "users");
                assert_eq!(columns.len(), 2);
            }
            _ => assert!(false, "Expected CreateTable command"),
        }
    }

    #[test]
    fn test_parse_transaction_commands() {
        // Transaction commands are now handled through SQL
        let result = parse_query("BEGIN");
        assert!(matches!(result, Ok(Command::BeginTransaction)));

        let result = parse_query("COMMIT");
        assert!(matches!(result, Ok(Command::CommitTransaction)));

        let result = parse_query("ROLLBACK");
        assert!(matches!(result, Ok(Command::RollbackTransaction)));
    }

    #[test]
    fn test_parse_invalid_sql() {
        let result = parse_query("INVALID SQL QUERY");
        match result {
            Err(OxidbError::SqlParsing(msg)) => {
                assert!(msg.contains("SQL"));
            }
            _ => assert!(false, "Expected SQL parsing error"),
        }
    }

    #[test]
    fn test_parse_empty_query() {
        let result = parse_query("");
        assert!(matches!(result, Err(OxidbError::SqlParsing(_))));
    }
}
