//! Extended SQL WHERE predicate parsing (`IN`, `BETWEEN`, `LIKE`/`ILIKE`,
//! `IS [NOT] DISTINCT FROM`, `<=>`, `<>`, and boolean literals).

use super::core::SqlParser;
use crate::core::query::sql::ast::{AstExpressionValue, AstLiteralValue, Condition, ConditionTree};
use crate::core::query::sql::errors::SqlParseError;
use crate::core::query::sql::tokenizer::Token;

const MAX_PREDICATE_DEPTH: usize = 64;
const MAX_PREDICATE_CHAIN_DEPTH: usize = crate::core::query::commands::SqlConditionTree::MAX_DEPTH;

impl SqlParser {
    pub(super) fn parse_predicate_factor(
        &mut self,
        depth: usize,
    ) -> Result<ConditionTree, SqlParseError> {
        if depth > MAX_PREDICATE_DEPTH {
            return Err(SqlParseError::UnexpectedToken {
                expected: "expression within nesting limit".to_string(),
                found: format!("{:?}", self.peek().unwrap_or(&Token::EOF)),
                position: self.current_token_pos(),
            });
        }
        if self.peek_is_identifier_str("NOT") {
            self.consume_any().ok_or(SqlParseError::UnexpectedEOF)?;
            let condition = self.parse_predicate_factor(depth + 1)?;
            return Ok(ConditionTree::Not(Box::new(condition)));
        }
        if self.match_token(Token::LParen) {
            self.consume(Token::LParen)?;
            let condition = self.parse_predicate_or(depth + 1)?;
            self.consume(Token::RParen)?;
            return Ok(condition);
        }
        if let Some(Token::BooleanLiteral(value)) = self.peek() {
            let value = *value;
            self.consume_any();
            return Ok(ConditionTree::BooleanLiteral(value));
        }
        if self.peek_is_identifier_str("TRUE") && self.peek_nth(1) != Some(&Token::Dot) {
            self.consume_any();
            return Ok(ConditionTree::BooleanLiteral(true));
        }
        if self.peek_is_identifier_str("FALSE") && self.peek_nth(1) != Some(&Token::Dot) {
            self.consume_any();
            return Ok(ConditionTree::BooleanLiteral(false));
        }
        let column =
            self.parse_qualified_identifier("Expected column name, 'NOT', or '(' for condition")?;
        self.parse_predicate_rhs(column)
    }

    pub(super) fn parse_predicate_and(
        &mut self,
        depth: usize,
    ) -> Result<ConditionTree, SqlParseError> {
        let mut left = self.parse_predicate_factor(depth)?;
        let mut chain = 0usize;
        while self.peek_is_identifier_str("AND") {
            chain += 1;
            if depth.saturating_add(chain) > MAX_PREDICATE_CHAIN_DEPTH {
                return Err(SqlParseError::UnexpectedToken {
                    expected: "expression within nesting limit".to_string(),
                    found: "AND".to_string(),
                    position: self.current_token_pos(),
                });
            }
            self.consume_any().ok_or(SqlParseError::UnexpectedEOF)?;
            let right = self.parse_predicate_factor(depth)?;
            left = ConditionTree::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    pub(super) fn parse_predicate_or(
        &mut self,
        depth: usize,
    ) -> Result<ConditionTree, SqlParseError> {
        let mut left = self.parse_predicate_and(depth)?;
        let mut chain = 0usize;
        while self.peek_is_identifier_str("OR") {
            chain += 1;
            if depth.saturating_add(chain) > MAX_PREDICATE_CHAIN_DEPTH {
                return Err(SqlParseError::UnexpectedToken {
                    expected: "expression within nesting limit".to_string(),
                    found: "OR".to_string(),
                    position: self.current_token_pos(),
                });
            }
            self.consume_any().ok_or(SqlParseError::UnexpectedEOF)?;
            let right = self.parse_predicate_and(depth)?;
            left = ConditionTree::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_predicate_rhs(&mut self, column: String) -> Result<ConditionTree, SqlParseError> {
        if self.peek_is_identifier_str("IS") {
            self.consume_any().ok_or(SqlParseError::UnexpectedEOF)?;
            let negated = if self.peek_is_identifier_str("NOT") {
                self.consume_any().ok_or(SqlParseError::UnexpectedEOF)?;
                true
            } else {
                false
            };
            if self.peek_is_identifier_str("DISTINCT") {
                self.consume_any().ok_or(SqlParseError::UnexpectedEOF)?;
                self.consume(Token::From)?;
                let right =
                    self.parse_expression_value("Expected operand after IS [NOT] DISTINCT FROM")?;
                return Ok(ConditionTree::IsDistinctFrom {
                    left: AstExpressionValue::ColumnIdentifier(column),
                    right,
                    negated,
                });
            }
            self.expect_specific_identifier("NULL", "Expected NULL after IS [NOT]")?;
            let operator = if negated { "IS NOT NULL".to_string() } else { "IS NULL".to_string() };
            return Ok(ConditionTree::Comparison(Condition {
                column,
                operator,
                value: AstExpressionValue::Literal(AstLiteralValue::Null),
            }));
        }

        let negated = if self.peek_is_identifier_str("NOT") {
            self.consume_any().ok_or(SqlParseError::UnexpectedEOF)?;
            true
        } else {
            false
        };

        if self.peek_is_identifier_str("IN") {
            self.consume_any().ok_or(SqlParseError::UnexpectedEOF)?;
            self.consume(Token::LParen)?;
            let mut values = Vec::new();
            if self.match_token(Token::RParen) {
                return Err(SqlParseError::UnexpectedToken {
                    expected: "at least one value inside IN (...)".to_string(),
                    found: "RParen".to_string(),
                    position: self.current_token_pos(),
                });
            }
            loop {
                values.push(self.parse_expression_value("Expected value in IN list")?);
                if !self.match_token(Token::Comma) {
                    break;
                }
                self.consume(Token::Comma)?;
            }
            self.consume(Token::RParen)?;
            return Ok(ConditionTree::InList { column, values, negated });
        }

        if self.peek_is_identifier_str("BETWEEN") {
            self.consume_any().ok_or(SqlParseError::UnexpectedEOF)?;
            let low = self.parse_expression_value("Expected lower bound after BETWEEN")?;
            self.expect_specific_identifier("AND", "Expected AND in BETWEEN predicate")?;
            let high = self.parse_expression_value("Expected upper bound after BETWEEN ... AND")?;
            return Ok(ConditionTree::Between { column, low, high, negated });
        }

        if self.peek_is_identifier_str("LIKE") || self.peek_is_identifier_str("ILIKE") {
            let case_insensitive = self.peek_is_identifier_str("ILIKE");
            self.consume_any().ok_or(SqlParseError::UnexpectedEOF)?;
            let pattern = self.parse_expression_value("Expected pattern after LIKE/ILIKE")?;
            return Ok(ConditionTree::Like { column, pattern, case_insensitive, negated });
        }

        if negated {
            return Err(SqlParseError::UnexpectedToken {
                expected: "IN, BETWEEN, LIKE, or ILIKE after NOT".to_string(),
                found: format!("{:?}", self.peek().unwrap_or(&Token::EOF)),
                position: self.current_token_pos(),
            });
        }

        let operator = self.expect_operator_any(
            &["=", "!=", "<>", "<", ">", "<=", ">=", "<=>"],
            "Expected comparison operator in condition",
        )?;
        let rhs_value = self.parse_expression_value(
            "Expected literal, parameter (?), or column identifier for RHS of condition",
        )?;
        Ok(ConditionTree::Comparison(Condition { column, operator, value: rhs_value }))
    }
}
