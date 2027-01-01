use super::ast;
use crate::core::common::types::{ColumnType, Value};
use crate::core::common::OxidbError; // Changed
use crate::core::query::commands::{self, Command};
use crate::core::query::executor::ValueConverter;
use crate::core::types::{DataType, VectorData}; // Added VectorData

pub fn translate_ast_to_command(ast_statement: ast::Statement) -> Result<Command, OxidbError> {
    validate_select_shape(&ast_statement, false)?;
    translate_statement(
        ast_statement,
        &mut Binder { params: None::<&[Value]>, bound: 0, allow_decimal_predicate: false },
    )
}

pub(crate) fn translate_bound_ast<T: BindValue>(
    ast_statement: ast::Statement,
    params: &[T],
) -> Result<Command, OxidbError> {
    translate_bound_ast_mode(ast_statement, params, false)
}

pub(crate) fn translate_bound_ast_mode<T: BindValue>(
    ast_statement: ast::Statement,
    params: &[T],
    allow_decimal_predicate: bool,
) -> Result<Command, OxidbError> {
    validate_select_shape_mode(&ast_statement, allow_decimal_predicate, allow_decimal_predicate)?;
    let mut binder = Binder { params: Some(params), bound: 0, allow_decimal_predicate };
    let command = translate_statement(ast_statement, &mut binder)?;
    if binder.bound != params.len() {
        return Err(OxidbError::InvalidInput {
            message: format!(
                "Statement bound {} parameters but received {}",
                binder.bound,
                params.len()
            ),
        });
    }
    Ok(command)
}

/// Validate before translation discards syntax not represented by Command.
/// Both bound and unbound SQL reject shapes not executed end to end.
/// The parser AST still represents these forms for future implementation.
pub(crate) fn validate_select_shape(
    statement: &ast::Statement,
    strict_profile: bool,
) -> Result<(), OxidbError> {
    validate_select_shape_mode(statement, strict_profile, false)
}

pub(crate) fn validate_select_shape_mode(
    statement: &ast::Statement,
    strict_profile: bool,
    allow_decimal_order: bool,
) -> Result<(), OxidbError> {
    if matches!(statement, ast::Statement::Select(select) if
        select.columns.is_empty()
        || !select.joins.is_empty()
        || select.group_by.is_some()
        || select.having.is_some()
        || (!allow_decimal_order && select.order_by.is_some())
        || select.limit.is_some()
        || (strict_profile && select.from_clause.alias.is_some())
        || (select.columns.len() > 1
            && select.columns.iter().any(|col| matches!(col, ast::SelectColumn::Asterisk)))
        || select.columns.iter().any(|col| matches!(col,
            ast::SelectColumn::AggregateFunction { .. } | ast::SelectColumn::QualifiedAsterisk(_))))
    {
        return Err(OxidbError::NotImplemented {
            feature: if strict_profile {
                "transactional profile SELECT clause"
            } else {
                "SELECT clause is not implemented end to end"
            }
            .into(),
        });
    }
    Ok(())
}
pub(crate) trait BindValue {
    fn to_bound_value(&self) -> DataType;
}

impl BindValue for Value {
    fn to_bound_value(&self) -> DataType {
        ValueConverter::convert_value_to_datatype(self)
    }
}

impl BindValue for DataType {
    fn to_bound_value(&self) -> DataType {
        self.clone()
    }
}

struct Binder<'a, T> {
    params: Option<&'a [T]>,
    bound: usize,
    allow_decimal_predicate: bool,
}

impl<T: BindValue> Binder<'_, T> {
    fn bind(&mut self, index: u32) -> Result<DataType, OxidbError> {
        let Some(params) = &self.params else {
            return Err(OxidbError::InvalidInput {
                message: "Parameter placeholders require parameterized execution".to_string(),
            });
        };
        // The parser numbers placeholders in source order. Reject skipped clauses.
        if index as usize != self.bound {
            return Err(OxidbError::InvalidInput {
                message: "Parameter placeholder in an unsupported SQL clause".to_string(),
            });
        }
        let value = params.get(self.bound).ok_or(OxidbError::ParameterIndexOutOfBounds {
            index: self.bound,
            max: params.len(),
        })?;
        self.bound += 1;
        Ok(value.to_bound_value())
    }
}

fn translate_statement(
    ast_statement: ast::Statement,
    binder: &mut Binder<'_, impl BindValue>,
) -> Result<Command, OxidbError> {
    match ast_statement {
        ast::Statement::Select(select_ast) => {
            // Extract columns
            let columns = select_ast.columns;
            let columns_spec = translate_select_columns(columns);
            let condition_cmd = match select_ast.condition {
                Some(cond_tree_ast) => {
                    Some(translate_condition_tree_to_sql_condition_tree(&cond_tree_ast, binder)?)
                }
                None => None,
            };
            let order_by_cmd = match select_ast.order_by {
                Some(order_by_ast_list) => order_by_ast_list
                    .iter()
                    .map(translate_order_by_expr)
                    .collect::<Result<Vec<commands::SqlOrderByExpr>, OxidbError>>()
                    .map(Some)?,
                None => None,
            };

            let limit_cmd = match select_ast.limit {
                Some(ast::AstLiteralValue::Number(n_str)) => {
                    n_str.parse::<u64>().map(Some).map_err(|_| {
                        OxidbError::SqlParsing(format!(
                            "Invalid numeric literal '{n_str}' for LIMIT clause"
                        ))
                    })?
                }
                Some(other_literal) => {
                    return Err(OxidbError::SqlParsing(format!(
                        "LIMIT clause expects a numeric literal, found {other_literal:?}"
                    )));
                }
                None => None,
            };

            Ok(Command::Select {
                columns: columns_spec,
                source: select_ast.from_clause.name.clone(), // Changed from select_ast.source
                // Note: select_ast.joins is ignored here as Command::Select doesn't support it.
                condition: condition_cmd,
                order_by: order_by_cmd,
                limit: limit_cmd,
            })
        }
        ast::Statement::Update(update_ast) => {
            let assignments_cmd = update_ast
                .assignments
                .iter()
                .map(|assignment| translate_assignment_to_sql_assignment(assignment, binder))
                .collect::<Result<Vec<_>, _>>()?;
            let condition_cmd = match update_ast.condition {
                Some(cond_tree_ast) => {
                    Some(translate_condition_tree_to_sql_condition_tree(&cond_tree_ast, binder)?)
                }
                None => None,
            };
            Ok(Command::Update {
                source: update_ast.source,
                assignments: assignments_cmd,
                condition: condition_cmd,
            })
        }
        ast::Statement::CreateTable(create_ast) => {
            let mut command_columns = Vec::new();
            for ast_col_def in create_ast.columns {
                let data_type = match ast_col_def.data_type {
                    ast::AstDataType::Integer => ColumnType::Integer,
                    ast::AstDataType::Decimal(spec) => ColumnType::Decimal(spec),
                    ast::AstDataType::Text => ColumnType::Text,
                    ast::AstDataType::Boolean => ColumnType::Boolean,
                    ast::AstDataType::Float => ColumnType::Float,
                    ast::AstDataType::Blob => ColumnType::Blob,
                    ast::AstDataType::Varchar(n) => ColumnType::Varchar(n),
                    ast::AstDataType::Date => ColumnType::Date,
                    ast::AstDataType::Time => ColumnType::Time,
                    ast::AstDataType::Timestamp => ColumnType::Timestamp,
                    ast::AstDataType::TimestampTz => ColumnType::TimestampTz,
                    ast::AstDataType::Interval => ColumnType::Interval,
                    ast::AstDataType::Uuid => ColumnType::Uuid,
                    ast::AstDataType::Json => ColumnType::Json,
                    ast::AstDataType::Jsonb => ColumnType::Jsonb,
                    ast::AstDataType::Numeric => ColumnType::Numeric,
                    ast::AstDataType::Vector { dimension } => {
                        ColumnType::Vector(Some(dimension as usize))
                    }
                };

                let mut is_primary_key = false;
                let mut is_unique = false;
                let mut is_nullable = true; // Default to nullable
                let mut is_auto_increment = false;

                for constraint in ast_col_def.constraints {
                    match constraint {
                        ast::AstColumnConstraint::PrimaryKey => {
                            is_primary_key = true;
                            is_unique = true; // Primary key implies unique
                            is_nullable = false; // Primary key implies not nullable
                        }
                        ast::AstColumnConstraint::Unique => {
                            is_unique = true;
                        }
                        ast::AstColumnConstraint::NotNull => {
                            is_nullable = false;
                        }
                        ast::AstColumnConstraint::AutoIncrement => {
                            is_auto_increment = true;
                            // AUTOINCREMENT typically implies NOT NULL
                            is_nullable = false;
                        }
                    }
                }

                // If PrimaryKey was set, it already set is_nullable to false and is_unique to true.
                // If NotNull was set explicitly, is_nullable is false.
                // If Unique was set explicitly, is_unique is true.
                // This order of processing within the loop and then using the flags should be fine.

                command_columns.push(crate::core::types::schema::ColumnDef {
                    name: ast_col_def.name,
                    data_type,
                    is_primary_key,
                    is_unique,
                    is_nullable,
                    is_auto_increment,
                    default_expr: None,
                    check_expr: None,
                    sequence: None,
                });
            }
            Ok(Command::CreateTable {
                table_name: create_ast.table_name,
                columns: command_columns,
                if_not_exists: create_ast.if_not_exists,
            })
        }
        ast::Statement::Insert(insert_ast) => {
            let mut translated_values_list = crate::core::query::row_batch::RowBatch::with_capacity(
                insert_ast.values.len(),
                insert_ast.values.cells().len(),
            );
            for row_values_ast in &insert_ast.values {
                translated_values_list.try_push_row(
                    row_values_ast
                        .iter()
                        .map(|val_ast| translate_expression_value(val_ast, binder)),
                )?;
            }
            Ok(Command::SqlInsert {
                table_name: insert_ast.table_name,
                columns: insert_ast.columns,
                values: translated_values_list,
            })
        }
        ast::Statement::Delete(delete_stmt) => {
            let condition_cmd = match delete_stmt.condition {
                Some(cond_tree_ast) => {
                    Some(translate_condition_tree_to_sql_condition_tree(&cond_tree_ast, binder)?)
                }
                None => None,
            };
            Ok(Command::SqlDelete { table_name: delete_stmt.table_name, condition: condition_cmd })
        }
        ast::Statement::CreateIndex { name, table, column, unique } => {
            Ok(Command::CreateIndex { name, table, column, unique })
        }
        ast::Statement::DropIndex { name } => Ok(Command::DropIndex { name }),
        ast::Statement::DropTable(drop_stmt) => Ok(Command::DropTable {
            table_name: drop_stmt.table_name,
            if_exists: drop_stmt.if_exists,
        }),
        ast::Statement::TransactionBegin => Ok(Command::BeginTransaction),
        ast::Statement::TransactionCommit => Ok(Command::CommitTransaction),
        ast::Statement::TransactionRollback => Ok(Command::RollbackTransaction),
        ast::Statement::Vacuum => Ok(Command::Vacuum),
    }
}

fn translate_order_by_expr(
    ast_expr: &ast::OrderByExpr,
) -> Result<commands::SqlOrderByExpr, OxidbError> {
    let direction = match ast_expr.direction {
        Some(ast::OrderDirection::Asc) => Some(commands::SqlOrderDirection::Asc),
        Some(ast::OrderDirection::Desc) => Some(commands::SqlOrderDirection::Desc),
        None => None,
    };
    Ok(commands::SqlOrderByExpr {
        expression: ast_expr.expression.clone(), // Assuming expression is a String (column name for now)
        direction,
    })
}

// Helper function to convert DataType back to AstLiteralValue (subset)
// This is needed for reconstructing AST parts in the executor for now.
pub fn translate_datatype_to_ast_literal(
    data_type: &DataType,
) -> Result<ast::AstLiteralValue, OxidbError> {
    match data_type {
        DataType::String(s) => Ok(ast::AstLiteralValue::String(s.clone())),
        DataType::Integer(i) => Ok(ast::AstLiteralValue::Number(i.to_string())),
        DataType::Decimal(value)=>Ok(ast::AstLiteralValue::Decimal(*value)),
        DataType::Float(f) => Ok(ast::AstLiteralValue::Float(*f)),
        DataType::Boolean(b) => Ok(ast::AstLiteralValue::Boolean(*b)),
        DataType::Null => Ok(ast::AstLiteralValue::Null),
                    DataType::RawBytes(bytes) => Ok(ast::AstLiteralValue::String(crate::core::common::hex::encode(bytes))),
        DataType::Date(d) => Ok(ast::AstLiteralValue::String(d.to_string())),
        DataType::Time(t) => Ok(ast::AstLiteralValue::String(t.to_string())),
        DataType::Timestamp(ts) => Ok(ast::AstLiteralValue::String(ts.to_string())),
        DataType::TimestampTz(ts) => Ok(ast::AstLiteralValue::String(ts.to_string())),
        DataType::Interval(iv) => Ok(ast::AstLiteralValue::String(iv.to_string())),
        DataType::Uuid(bytes) => Ok(ast::AstLiteralValue::String(
            uuid::Uuid::from_bytes(*bytes).hyphenated().to_string(),
        )),
        DataType::Map(_) | DataType::JsonBlob(_) => Err(OxidbError::SqlParsing(
            "Cannot translate complex DataType (Map/JsonBlob) to simple AST literal for conditions.".to_string(),
        )),
        DataType::Vector(vec) => {
            // Convert vector to a string representation for AST compatibility
            let vec_str = format!("[{}]", vec.0.data.iter().map(std::string::ToString::to_string).collect::<Vec<_>>().join(","));
            Ok(ast::AstLiteralValue::String(vec_str))
        },
    }
}

// Translate an expression value (literal, parameter, or column reference)
fn translate_expression_value(
    expr: &ast::AstExpressionValue,
    binder: &mut Binder<'_, impl BindValue>,
) -> Result<DataType, OxidbError> {
    match expr {
        ast::AstExpressionValue::Literal(literal) => translate_literal(literal),
        ast::AstExpressionValue::Parameter(index) => binder.bind(*index),
        ast::AstExpressionValue::ColumnIdentifier(col_name) => {
            // Column references in VALUES clauses are not typically supported
            Err(OxidbError::InvalidInput {
                message: format!("Column reference '{col_name}' not supported in this context"),
            })
        }
    }
}

pub(crate) fn parse_sql_number_literal(n_str: &str) -> Result<DataType, OxidbError> {
    let digits = n_str.strip_prefix(['+', '-']).unwrap_or(n_str);
    let is_integer_syntax = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    if is_integer_syntax {
        return n_str.parse::<i64>().map(DataType::Integer).map_err(|_| {
            OxidbError::SqlParsing(format!("Integer literal '{n_str}' is out of i64 range"))
        });
    }
    let f_val = n_str
        .parse::<f64>()
        .map_err(|_| OxidbError::SqlParsing(format!("Cannot parse numeric literal '{n_str}'")))?;
    if !f_val.is_finite() {
        return Err(OxidbError::SqlParsing(format!(
            "Numeric literal '{n_str}' is out of finite f64 range"
        )));
    }
    Ok(DataType::Float(crate::core::types::OrderedFloat(f_val)))
}

fn translate_literal(literal: &ast::AstLiteralValue) -> Result<DataType, OxidbError> {
    // Changed
    match literal {
        ast::AstLiteralValue::String(s) => Ok(DataType::String(s.clone())),
        ast::AstLiteralValue::Number(n_str) => parse_sql_number_literal(n_str),
        ast::AstLiteralValue::Boolean(b) => Ok(DataType::Boolean(*b)),
        ast::AstLiteralValue::Decimal(value) => Ok(DataType::Decimal(*value)),
        ast::AstLiteralValue::Float(value) => Ok(DataType::Float(*value)),
        ast::AstLiteralValue::Null => Ok(DataType::Null),
        ast::AstLiteralValue::Vector(elements_ast) => {
            let mut float_elements = Vec::with_capacity(elements_ast.len());
            for el_ast in elements_ast {
                match translate_literal(el_ast)? {
                    DataType::Integer(i) => float_elements.push(i as f32),
                    DataType::Float(f) => float_elements.push(f.0 as f32),
                    // DataType::Number(s) => { // If translate_literal returned Number variant
                    //    match s.parse::<f32>() {
                    //        Ok(f) => float_elements.push(f),
                    //        Err(_) => return Err(OxidbError::SqlParsing(format!(
                    //            "Invalid numeric string '{}' in vector literal", s
                    //        ))),
                    //    }
                    // }
                    other_type => {
                        return Err(OxidbError::SqlParsing(format!(
                        "Vector literal elements must be numbers, found type {:?} (value: {:?})",
                        other_type.type_name(), other_type
                    )))
                    }
                }
            }
            let dimension = float_elements.len() as u32;
            // VectorData::new performs validation if dimension matches data length,
            // which it will by construction here.
            VectorData::new(dimension, float_elements)
                .map(|v| DataType::Vector(crate::core::types::HashableVectorData(v)))
                .ok_or_else(|| OxidbError::SqlParsing(
                    "Failed to create VectorData from parsed elements (dimension mismatch, should not happen here)".to_string()
                ))
        }
    }
}

fn translate_condition_operand(
    expr: &ast::AstExpressionValue,
    binder: &mut Binder<'_, impl BindValue>,
) -> Result<commands::ConditionValue, OxidbError> {
    match expr {
        ast::AstExpressionValue::Literal(literal_val) => {
            Ok(commands::ConditionValue::Literal(translate_literal(literal_val)?))
        }
        ast::AstExpressionValue::Parameter(index) => {
            let value = binder.bind(*index)?;
            Ok(commands::ConditionValue::Literal(value))
        }
        ast::AstExpressionValue::ColumnIdentifier(col_name) => {
            Ok(commands::ConditionValue::Column(col_name.clone()))
        }
    }
}

// Renamed and updated to translate ConditionTree
fn translate_condition_tree_to_sql_condition_tree(
    ast_tree: &ast::ConditionTree,
    binder: &mut Binder<'_, impl BindValue>,
) -> Result<commands::SqlConditionTree, OxidbError> {
    enum Frame<'a> {
        Visit(&'a ast::ConditionTree),
        BuildAnd,
        BuildOr,
        BuildNot,
    }

    let mut work = vec![Frame::Visit(ast_tree)];
    let mut results: Vec<commands::SqlConditionTree> = Vec::new();

    while let Some(frame) = work.pop() {
        match frame {
            Frame::Visit(node) => match node {
                ast::ConditionTree::Comparison(ast_cond) => {
                    let value = match &ast_cond.value {
                        ast::AstExpressionValue::Literal(literal_val) => {
                            commands::ConditionValue::Literal(translate_literal(literal_val)?)
                        }
                        ast::AstExpressionValue::Parameter(index) => {
                            let value = binder.bind(*index)?;
                            let exact_predicate = binder.allow_decimal_predicate
                                && matches!(value, DataType::Decimal(_) | DataType::Null);
                            if !matches!(
                                ast_cond.operator.as_str(),
                                "=" | "!=" | "<>" | "<" | ">" | "<=" | ">=" | "<=>"
                            ) && !exact_predicate
                            {
                                return Err(OxidbError::NotImplemented {
                                    feature: "bound non-equality predicate".to_string(),
                                });
                            }
                            // The SELECT optimizer re-literalizes predicates; guard types it may reinterpret.
                            if !exact_predicate
                                && !matches!(
                                    value,
                                    DataType::Integer(_)
                                        | DataType::String(_)
                                        | DataType::Boolean(_)
                                        | DataType::Null
                                )
                            {
                                return Err(OxidbError::NotImplemented {
                                    feature: format!("bound {} predicate", value.type_name()),
                                });
                            }
                            commands::ConditionValue::Literal(value)
                        }
                        ast::AstExpressionValue::ColumnIdentifier(col_name) => {
                            commands::ConditionValue::Column(col_name.clone())
                        }
                    };
                    results.push(commands::SqlConditionTree::Comparison(
                        commands::SqlSimpleCondition {
                            column: ast_cond.column.clone(),
                            operator: ast_cond.operator.clone(),
                            value,
                        },
                    ));
                }
                ast::ConditionTree::And(left_ast, right_ast) => {
                    work.push(Frame::BuildAnd);
                    work.push(Frame::Visit(right_ast));
                    work.push(Frame::Visit(left_ast));
                }
                ast::ConditionTree::Or(left_ast, right_ast) => {
                    work.push(Frame::BuildOr);
                    work.push(Frame::Visit(right_ast));
                    work.push(Frame::Visit(left_ast));
                }
                ast::ConditionTree::Not(ast_cond) => {
                    work.push(Frame::BuildNot);
                    work.push(Frame::Visit(ast_cond));
                }
                ast::ConditionTree::InList { column, values, negated } => {
                    let mut translated = Vec::with_capacity(values.len());
                    for value in values {
                        translated.push(translate_condition_operand(value, binder)?);
                    }
                    results.push(commands::SqlConditionTree::InList {
                        column: column.clone(),
                        values: translated,
                        negated: *negated,
                    });
                }
                ast::ConditionTree::Between { column, low, high, negated } => {
                    results.push(commands::SqlConditionTree::Between {
                        column: column.clone(),
                        low: translate_condition_operand(low, binder)?,
                        high: translate_condition_operand(high, binder)?,
                        negated: *negated,
                    });
                }
                ast::ConditionTree::Like { column, pattern, case_insensitive, negated } => {
                    results.push(commands::SqlConditionTree::Like {
                        column: column.clone(),
                        pattern: translate_condition_operand(pattern, binder)?,
                        case_insensitive: *case_insensitive,
                        negated: *negated,
                    });
                }
                ast::ConditionTree::IsDistinctFrom { left, right, negated } => {
                    results.push(commands::SqlConditionTree::IsDistinctFrom {
                        left: translate_condition_operand(left, binder)?,
                        right: translate_condition_operand(right, binder)?,
                        negated: *negated,
                    });
                }
                ast::ConditionTree::BooleanLiteral(value) => {
                    results.push(commands::SqlConditionTree::BooleanLiteral(*value));
                }
            },
            Frame::BuildAnd => {
                let right = results.pop().ok_or_else(|| {
                    OxidbError::Internal("Condition translation stack underflow".to_string())
                })?;
                let left = results.pop().ok_or_else(|| {
                    OxidbError::Internal("Condition translation stack underflow".to_string())
                })?;
                results.push(commands::SqlConditionTree::And(Box::new(left), Box::new(right)));
            }
            Frame::BuildOr => {
                let right = results.pop().ok_or_else(|| {
                    OxidbError::Internal("Condition translation stack underflow".to_string())
                })?;
                let left = results.pop().ok_or_else(|| {
                    OxidbError::Internal("Condition translation stack underflow".to_string())
                })?;
                results.push(commands::SqlConditionTree::Or(Box::new(left), Box::new(right)));
            }
            Frame::BuildNot => {
                let inner = results.pop().ok_or_else(|| {
                    OxidbError::Internal("Condition translation stack underflow".to_string())
                })?;
                results.push(commands::SqlConditionTree::Not(Box::new(inner)));
            }
        }
    }

    results
        .pop()
        .ok_or_else(|| OxidbError::Internal("Condition translation produced no result".to_string()))
}

fn translate_assignment_to_sql_assignment(
    ast_assignment: &ast::Assignment,
    binder: &mut Binder<'_, impl BindValue>,
) -> Result<commands::SqlAssignment, OxidbError> {
    // Changed
    let value = translate_expression_value(&ast_assignment.value, binder)?;
    Ok(commands::SqlAssignment { column: ast_assignment.column.clone(), value })
}

fn translate_select_columns(ast_columns: Vec<ast::SelectColumn>) -> commands::SelectColumnSpec {
    if ast_columns.iter().any(|col| matches!(col, ast::SelectColumn::Asterisk)) {
        return commands::SelectColumnSpec::All;
    }

    let specific_columns: Vec<String> = ast_columns
        .into_iter()
        .filter_map(|col| match col {
            ast::SelectColumn::ColumnName(name) => Some(name),
            ast::SelectColumn::Asterisk => None,
            ast::SelectColumn::AggregateFunction { .. } => {
                // TODO: Implement aggregate function translation
                None
            }
            ast::SelectColumn::QualifiedAsterisk(_) => {
                // This case should be handled earlier or filtered out here as we are collecting specific columns.
                // If we reach here with QualifiedAsterisk in a mixed list (which we don't fully support yet as per optimizer),
                // we treat it as not a specific column name.
                None
            }
        })
        .collect();

    // Use iterator-based logic to avoid intermediate collections
    match specific_columns.is_empty() {
        true => commands::SelectColumnSpec::All,
        false => commands::SelectColumnSpec::Specific(specific_columns),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::DataType;

    // Use aliased imports for ast items used in tests to avoid conflict with `super::ast`
    use crate::core::query::sql::ast::{
        Assignment as TestAssignment, AstLiteralValue as TestAstLiteralValue,
        Condition as TestCondition, SelectColumn as TestSelectColumn,
        SelectStatement as TestSelectStatement, Statement as TestStatement,
        UpdateStatement as TestUpdateStatement,
    };

    #[test]
    fn test_translate_literal_string() {
        let ast_literal = TestAstLiteralValue::String("hello".to_string());
        assert!(matches!(translate_literal(&ast_literal), Ok(DataType::String(s)) if s == "hello"));
    }

    #[test]
    fn test_translate_literal_integer() {
        let ast_literal = TestAstLiteralValue::Number("123".to_string());
        assert!(matches!(translate_literal(&ast_literal), Ok(DataType::Integer(123))));
    }

    #[test]
    fn test_translate_literal_float() {
        let ast_literal = TestAstLiteralValue::Number("123.45".to_string());
        assert!(
            matches!(translate_literal(&ast_literal), Ok(DataType::Float(f)) if (f.0 - 123.45).abs() < f64::EPSILON)
        );
    }

    #[test]
    fn test_translate_literal_negative_integer() {
        let ast_literal = TestAstLiteralValue::Number("-50".to_string());
        assert!(matches!(translate_literal(&ast_literal), Ok(DataType::Integer(-50))));
    }

    #[test]
    fn test_translate_literal_negative_float() {
        let ast_literal = TestAstLiteralValue::Number("-50.75".to_string());
        assert!(
            matches!(translate_literal(&ast_literal), Ok(DataType::Float(f)) if (f.0 - -50.75).abs() < f64::EPSILON)
        );
    }

    #[test]
    fn test_translate_literal_invalid_number() {
        let ast_literal = TestAstLiteralValue::Number("abc".to_string());
        match translate_literal(&ast_literal) {
            Err(OxidbError::SqlParsing(msg)) => {
                // Changed
                assert!(msg.contains("Cannot parse numeric literal 'abc'"));
            }
            _ => panic!("Expected SqlParsing error for unparsable number string."), // Changed
        }
    }

    #[test]
    fn test_translate_literal_number_with_alpha_suffix() {
        let ast_literal = TestAstLiteralValue::Number("123xyz".to_string());
        match translate_literal(&ast_literal) {
            Err(OxidbError::SqlParsing(msg)) => {
                // Changed
                assert!(msg.contains("Cannot parse numeric literal '123xyz'"));
            }
            _ => panic!("Expected SqlParsing error for unparsable number string."), // Changed
        }
    }

    #[test]
    fn test_translate_literal_boolean_true() {
        let ast_literal = TestAstLiteralValue::Boolean(true);
        assert!(matches!(translate_literal(&ast_literal), Ok(DataType::Boolean(true))));
    }

    #[test]
    fn test_translate_literal_boolean_false() {
        let ast_literal = TestAstLiteralValue::Boolean(false);
        assert!(matches!(translate_literal(&ast_literal), Ok(DataType::Boolean(false))));
    }

    #[test]
    fn test_translate_literal_null() {
        let ast_literal = TestAstLiteralValue::Null;
        assert!(matches!(translate_literal(&ast_literal), Ok(DataType::Null)));
    }

    #[test]
    fn test_translate_condition_simple_equals() {
        let ast_cond_tree = ast::ConditionTree::Comparison(TestCondition {
            column: "name".to_string(),
            operator: "=".to_string(),
            value: ast::AstExpressionValue::Literal(TestAstLiteralValue::String(
                "test_user".to_string(),
            )),
        });
        let expected_sql_cond_tree =
            commands::SqlConditionTree::Comparison(commands::SqlSimpleCondition {
                column: "name".to_string(),
                operator: "=".to_string(),
                value: commands::ConditionValue::Literal(DataType::String("test_user".to_string())),
            });
        match translate_condition_tree_to_sql_condition_tree(
            &ast_cond_tree,
            &mut Binder { params: None::<&[Value]>, bound: 0, allow_decimal_predicate: false },
        ) {
            Ok(res_cond_tree) => assert_eq!(res_cond_tree, expected_sql_cond_tree),
            Err(e) => panic!("Translation failed: {:?}", e),
        }
    }

    #[test]
    fn test_translate_condition_with_numeric_value() {
        let ast_cond_tree = ast::ConditionTree::Comparison(TestCondition {
            column: "age".to_string(),
            operator: ">".to_string(),
            value: ast::AstExpressionValue::Literal(TestAstLiteralValue::Number("30".to_string())),
        });
        let expected_sql_cond_tree =
            commands::SqlConditionTree::Comparison(commands::SqlSimpleCondition {
                column: "age".to_string(),
                operator: ">".to_string(),
                value: commands::ConditionValue::Literal(DataType::Integer(30)),
            });
        match translate_condition_tree_to_sql_condition_tree(
            &ast_cond_tree,
            &mut Binder { params: None::<&[Value]>, bound: 0, allow_decimal_predicate: false },
        ) {
            Ok(res_cond_tree) => assert_eq!(res_cond_tree, expected_sql_cond_tree),
            Err(e) => panic!("Translation failed: {:?}", e),
        }
    }

    #[test]
    fn test_translate_condition_column_comparison() {
        let ast_cond_tree = ast::ConditionTree::Comparison(TestCondition {
            column: "salary".to_string(),
            operator: ">".to_string(),
            value: ast::AstExpressionValue::ColumnIdentifier("avg_salary".to_string()),
        });
        let expected_sql_cond_tree =
            commands::SqlConditionTree::Comparison(commands::SqlSimpleCondition {
                column: "salary".to_string(),
                operator: ">".to_string(),
                value: commands::ConditionValue::Column("avg_salary".to_string()),
            });
        match translate_condition_tree_to_sql_condition_tree(
            &ast_cond_tree,
            &mut Binder { params: None::<&[Value]>, bound: 0, allow_decimal_predicate: false },
        ) {
            Ok(res_cond_tree) => assert_eq!(res_cond_tree, expected_sql_cond_tree),
            Err(e) => panic!("Translation failed: {:?}", e),
        }
    }

    #[test]
    fn test_translate_assignment_string() {
        let ast_assign = TestAssignment {
            column: "email".to_string(),
            value: ast::AstExpressionValue::Literal(TestAstLiteralValue::String(
                "new@example.com".to_string(),
            )),
        };
        let expected_sql_assign = commands::SqlAssignment {
            column: "email".to_string(),
            value: DataType::String("new@example.com".to_string()),
        };
        assert!(
            matches!(translate_assignment_to_sql_assignment(&ast_assign, &mut Binder { params: None::<&[Value]>, bound: 0, allow_decimal_predicate: false }), Ok(ref res_assign) if *res_assign == expected_sql_assign)
        );
    }

    #[test]
    fn test_translate_assignment_boolean() {
        let ast_assign = TestAssignment {
            column: "is_active".to_string(),
            value: ast::AstExpressionValue::Literal(TestAstLiteralValue::Boolean(true)),
        };
        let expected_sql_assign = commands::SqlAssignment {
            column: "is_active".to_string(),
            value: DataType::Boolean(true),
        };
        assert!(
            matches!(translate_assignment_to_sql_assignment(&ast_assign, &mut Binder { params: None::<&[Value]>, bound: 0, allow_decimal_predicate: false }), Ok(ref res_assign) if *res_assign == expected_sql_assign)
        );
    }

    #[test]
    fn test_translate_select_columns_all() {
        let ast_cols = vec![TestSelectColumn::Asterisk];
        assert_eq!(translate_select_columns(ast_cols), commands::SelectColumnSpec::All);
    }

    #[test]
    fn test_translate_select_columns_specific() {
        let ast_cols = vec![
            TestSelectColumn::ColumnName("id".to_string()),
            TestSelectColumn::ColumnName("name".to_string()),
        ];
        let expected_spec =
            commands::SelectColumnSpec::Specific(vec!["id".to_string(), "name".to_string()]);
        assert_eq!(translate_select_columns(ast_cols), expected_spec);
    }

    #[test]
    fn test_translate_select_columns_specific_with_asterisk_first() {
        let ast_cols =
            vec![TestSelectColumn::Asterisk, TestSelectColumn::ColumnName("id".to_string())];
        assert_eq!(translate_select_columns(ast_cols), commands::SelectColumnSpec::All);
    }

    #[test]
    fn test_translate_select_columns_specific_with_asterisk_last() {
        let ast_cols =
            vec![TestSelectColumn::ColumnName("id".to_string()), TestSelectColumn::Asterisk];
        assert_eq!(translate_select_columns(ast_cols), commands::SelectColumnSpec::All);
    }

    #[test]
    fn test_translate_select_columns_empty() {
        let ast_cols = vec![];
        assert_eq!(translate_select_columns(ast_cols), commands::SelectColumnSpec::All);
    }

    #[test]
    fn test_translate_ast_select_simple() {
        let ast_stmt = TestStatement::Select(TestSelectStatement {
            columns: vec![TestSelectColumn::Asterisk],
            from_clause: ast::TableReference { name: "users".to_string(), alias: None },
            joins: Vec::new(),
            condition: None,
            group_by: None, // Added missing field
            having: None,   // Added missing field
            order_by: None, // Added
            limit: None,    // Added
        });
        let command = translate_ast_to_command(ast_stmt).unwrap();
        match command {
            Command::Select { columns, source, condition, order_by, limit } => {
                // Added
                assert_eq!(columns, commands::SelectColumnSpec::All);
                assert_eq!(source, "users");
                assert!(condition.is_none());
                assert!(order_by.is_none()); // Added
                assert!(limit.is_none()); // Added
            }
            _ => panic!("Expected Command::Select"),
        }
    }

    #[test]
    fn test_translate_ast_select_with_condition() {
        let ast_stmt = TestStatement::Select(TestSelectStatement {
            columns: vec![TestSelectColumn::ColumnName("email".to_string())],
            from_clause: ast::TableReference {
                // Corrected
                name: "customers".to_string(),
                alias: None,
            },
            joins: Vec::new(), // Corrected
            condition: Some(ast::ConditionTree::Comparison(TestCondition {
                column: "id".to_string(),
                operator: "=".to_string(),
                value: ast::AstExpressionValue::Literal(TestAstLiteralValue::Number(
                    "101".to_string(),
                )),
            })),
            group_by: None, // Added missing field
            having: None,   // Added missing field
            order_by: None,
            limit: None,
        });
        let command = translate_ast_to_command(ast_stmt).unwrap();
        match command {
            Command::Select { columns, source, condition, order_by, limit } => {
                assert_eq!(
                    columns,
                    commands::SelectColumnSpec::Specific(vec!["email".to_string()])
                );
                assert_eq!(source, "customers");
                assert!(condition.is_some());
                if let Some(commands::SqlConditionTree::Comparison(simple_cond)) = condition {
                    assert_eq!(simple_cond.column, "id");
                    assert_eq!(simple_cond.operator, "=");
                    assert_eq!(
                        simple_cond.value,
                        commands::ConditionValue::Literal(DataType::Integer(101))
                    );
                } else {
                    panic!("Expected Comparison condition tree variant");
                }
                assert!(order_by.is_none());
                assert!(limit.is_none());
            }
            _ => panic!("Expected Command::Select"),
        }
    }

    #[test]
    fn test_translate_ast_update_simple() {
        let ast_stmt = TestStatement::Update(TestUpdateStatement {
            source: "products".to_string(),
            assignments: vec![TestAssignment {
                column: "price".to_string(),
                value: ast::AstExpressionValue::Literal(TestAstLiteralValue::Number(
                    "19.99".to_string(),
                )),
            }],
            condition: Some(ast::ConditionTree::Comparison(TestCondition {
                column: "product_id".to_string(),
                operator: "=".to_string(),
                value: ast::AstExpressionValue::Literal(TestAstLiteralValue::String(
                    "XYZ123".to_string(),
                )),
            })),
        });
        let command = translate_ast_to_command(ast_stmt).unwrap();
        match command {
            Command::Update { source, assignments, condition } => {
                assert_eq!(source, "products");
                assert_eq!(assignments.len(), 1);
                assert_eq!(assignments[0].column, "price");
                assert_eq!(
                    assignments[0].value,
                    DataType::Float(crate::core::types::OrderedFloat(19.99))
                );
                assert!(condition.is_some());
                if let Some(commands::SqlConditionTree::Comparison(simple_cond)) = condition {
                    assert_eq!(simple_cond.column, "product_id");
                    assert_eq!(
                        simple_cond.value,
                        commands::ConditionValue::Literal(DataType::String("XYZ123".to_string()))
                    );
                } else {
                    panic!("Expected Comparison condition tree variant for Update");
                }
            }
            _ => panic!("Expected Command::Update"),
        }
    }
}
