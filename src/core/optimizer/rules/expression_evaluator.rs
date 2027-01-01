//! Expression Evaluator Optimization Rule
//!
//! This rule performs compile-time evaluation of constant expressions,
//! focusing on boolean logic optimization and literal value simplification.
//!
//! Note: Full arithmetic expression evaluation (2 + 3 -> 5) requires extending
//! the AST to support `BinaryOp`, `UnaryOp`, and `FunctionCall` expression types.
//! This implementation works with the current AST structure.

use crate::core::common::OxidbError;
use crate::core::optimizer::rule::OptimizationRule;
use crate::core::query::sql::ast::{AstExpressionValue, AstLiteralValue, ConditionTree};

/// Rule that evaluates constant expressions at compile time
/// Follows SOLID's Single Responsibility Principle
#[derive(Debug)]
pub struct ExpressionEvaluator;

impl OptimizationRule for ExpressionEvaluator {
    fn apply(&self, condition: &ConditionTree) -> Result<ConditionTree, OxidbError> {
        self.evaluate_condition_tree(condition)
    }

    fn name(&self) -> &'static str {
        "ExpressionEvaluator"
    }
}

impl ExpressionEvaluator {
    /// Iteratively evaluate constants in a condition tree without risking call-stack overflow.
    fn evaluate_condition_tree(
        &self,
        condition: &ConditionTree,
    ) -> Result<ConditionTree, OxidbError> {
        enum Frame<'a> {
            Visit(&'a ConditionTree),
            BuildAnd,
            BuildOr,
            BuildNot,
        }

        let mut work = vec![Frame::Visit(condition)];
        let mut results: Vec<ConditionTree> = Vec::new();

        while let Some(frame) = work.pop() {
            match frame {
                Frame::Visit(node) => match node {
                    ConditionTree::And(left, right) => {
                        work.push(Frame::BuildAnd);
                        work.push(Frame::Visit(right));
                        work.push(Frame::Visit(left));
                    }
                    ConditionTree::Or(left, right) => {
                        work.push(Frame::BuildOr);
                        work.push(Frame::Visit(right));
                        work.push(Frame::Visit(left));
                    }
                    ConditionTree::Not(inner) => {
                        work.push(Frame::BuildNot);
                        work.push(Frame::Visit(inner));
                    }
                    ConditionTree::Comparison(comp) => {
                        if let Some(result) = self.evaluate_comparison(comp)? {
                            results.push(self.create_boolean_literal(result));
                        } else {
                            let simplified_comp = self.simplify_comparison(comp)?;
                            results.push(ConditionTree::Comparison(simplified_comp));
                        }
                    }
                    ConditionTree::InList { .. }
                    | ConditionTree::Between { .. }
                    | ConditionTree::Like { .. }
                    | ConditionTree::IsDistinctFrom { .. }
                    | ConditionTree::BooleanLiteral(_) => results.push(node.clone()),
                },
                Frame::BuildAnd => {
                    let evaluated_right = results.pop().ok_or_else(|| {
                        OxidbError::Internal("ExpressionEvaluator stack underflow".to_string())
                    })?;
                    let evaluated_left = results.pop().ok_or_else(|| {
                        OxidbError::Internal("ExpressionEvaluator stack underflow".to_string())
                    })?;
                    let left_bool = self.try_evaluate_to_boolean(&evaluated_left)?;
                    let right_bool = self.try_evaluate_to_boolean(&evaluated_right)?;
                    let folded = if left_bool == Some(false) || right_bool == Some(false) {
                        self.create_boolean_literal(false)
                    } else if left_bool == Some(true) {
                        evaluated_right
                    } else if right_bool == Some(true) {
                        evaluated_left
                    } else {
                        ConditionTree::And(Box::new(evaluated_left), Box::new(evaluated_right))
                    };
                    results.push(folded);
                }
                Frame::BuildOr => {
                    let evaluated_right = results.pop().ok_or_else(|| {
                        OxidbError::Internal("ExpressionEvaluator stack underflow".to_string())
                    })?;
                    let evaluated_left = results.pop().ok_or_else(|| {
                        OxidbError::Internal("ExpressionEvaluator stack underflow".to_string())
                    })?;
                    let left_bool = self.try_evaluate_to_boolean(&evaluated_left)?;
                    let right_bool = self.try_evaluate_to_boolean(&evaluated_right)?;
                    let folded = if left_bool == Some(true) || right_bool == Some(true) {
                        self.create_boolean_literal(true)
                    } else if left_bool == Some(false) {
                        evaluated_right
                    } else if right_bool == Some(false) {
                        evaluated_left
                    } else {
                        ConditionTree::Or(Box::new(evaluated_left), Box::new(evaluated_right))
                    };
                    results.push(folded);
                }
                Frame::BuildNot => {
                    let evaluated_inner = results.pop().ok_or_else(|| {
                        OxidbError::Internal("ExpressionEvaluator stack underflow".to_string())
                    })?;
                    let folded =
                        if let Some(inner_val) = self.try_evaluate_to_boolean(&evaluated_inner)? {
                            self.create_boolean_literal(!inner_val)
                        } else if let ConditionTree::Not(inner_inner) = evaluated_inner {
                            *inner_inner
                        } else {
                            ConditionTree::Not(Box::new(evaluated_inner))
                        };
                    results.push(folded);
                }
            }
        }

        results.pop().ok_or_else(|| {
            OxidbError::Internal("ExpressionEvaluator produced no result".to_string())
        })
    }

    /// Evaluate a comparison if it involves only constants
    fn evaluate_comparison(
        &self,
        comp: &crate::core::query::sql::ast::Condition,
    ) -> Result<Option<bool>, OxidbError> {
        // Without schema nullability or literal-to-literal AST nodes, column comparisons
        // cannot be soundly folded (e.g., `col = col` is UNKNOWN when `col` is NULL, and
        // names like "true"/"null_column"/"non_null_column" are ordinary identifiers).
        let _ = comp;
        Ok(None)
    }

    /// Simplify a comparison by normalizing literals and operators
    fn simplify_comparison(
        &self,
        comp: &crate::core::query::sql::ast::Condition,
    ) -> Result<crate::core::query::sql::ast::Condition, OxidbError> {
        let mut simplified = comp.clone();

        // Normalize boolean literals
        if let AstExpressionValue::Literal(AstLiteralValue::Boolean(val)) = &comp.value {
            match (&comp.operator[..], val) {
                // x = true -> x
                ("=", true) => {
                    // Convert to a positive assertion (this would need query plan context)
                    // For now, keep as-is
                }
                // x = false -> NOT x
                ("=", false) => {
                    // Convert to a negative assertion (this would need query plan context)
                    // For now, keep as-is
                }
                // x != true -> NOT x
                ("!=", true) => {
                    // Convert to a negative assertion
                    // For now, keep as-is
                }
                // x != false -> x
                ("!=", false) => {
                    // Convert to a positive assertion
                    // For now, keep as-is
                }
                _ => {}
            }
        }

        // Normalize exact whole-number decimal literals (e.g. "42.0" -> "42") without lossy f64
        // casts, leaving pure integer literals, values >= 2^53, and nonzero fractions intact.
        if let AstExpressionValue::Literal(AstLiteralValue::Number(num_str)) = &comp.value {
            if let Some((int_part, frac_part)) = num_str.split_once('.') {
                if !frac_part.is_empty() && frac_part.bytes().all(|b| b == b'0') {
                    if let Ok(int_val) = int_part.parse::<i64>() {
                        if int_val.unsigned_abs() < (1_u64 << 53) {
                            simplified.value = AstExpressionValue::Literal(
                                AstLiteralValue::Number(int_val.to_string()),
                            );
                        }
                    }
                }
            }
        }

        Ok(simplified)
    }

    /// Try to evaluate a condition tree to a boolean value
    fn try_evaluate_to_boolean(
        &self,
        condition: &ConditionTree,
    ) -> Result<Option<bool>, OxidbError> {
        match condition {
            ConditionTree::Comparison(comp) => {
                // Check for our special constant boolean format
                if comp.column == "constant" && comp.operator == "=" {
                    if let AstExpressionValue::Literal(AstLiteralValue::Boolean(val)) = &comp.value
                    {
                        return Ok(Some(*val));
                    }
                }

                // Try to evaluate the comparison
                self.evaluate_comparison(comp)
            }
            _ => Ok(None),
        }
    }

    /// Create a boolean literal condition
    fn create_boolean_literal(&self, value: bool) -> ConditionTree {
        ConditionTree::Comparison(crate::core::query::sql::ast::Condition {
            column: "constant".to_string(),
            operator: "=".to_string(),
            value: AstExpressionValue::Literal(AstLiteralValue::Boolean(value)),
        })
    }

    /// Check if a condition is a tautology (always true)
    pub fn is_tautology(&self, condition: &ConditionTree) -> Result<bool, OxidbError> {
        match self.try_evaluate_to_boolean(condition)? {
            Some(true) => Ok(true),
            _ => Ok(false),
        }
    }

    /// Check if a condition is a contradiction (always false)
    pub fn is_contradiction(&self, condition: &ConditionTree) -> Result<bool, OxidbError> {
        match self.try_evaluate_to_boolean(condition)? {
            Some(false) => Ok(true),
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::query::sql::ast::{AstExpressionValue, AstLiteralValue, Condition};

    #[test]
    fn test_boolean_and_folding() {
        let rule = ExpressionEvaluator;

        let condition = ConditionTree::And(
            Box::new(rule.create_boolean_literal(true)),
            Box::new(rule.create_boolean_literal(false)),
        );

        let result = rule.apply(&condition).unwrap();

        // Should fold to false
        if let Some(val) = rule.try_evaluate_to_boolean(&result).unwrap() {
            assert!(!val);
        } else {
            panic!("Expected boolean result");
        }
    }

    #[test]
    fn test_boolean_or_folding() {
        let rule = ExpressionEvaluator;

        let condition = ConditionTree::Or(
            Box::new(rule.create_boolean_literal(true)),
            Box::new(rule.create_boolean_literal(false)),
        );

        let result = rule.apply(&condition).unwrap();

        // Should fold to true
        if let Some(val) = rule.try_evaluate_to_boolean(&result).unwrap() {
            assert!(val);
        } else {
            panic!("Expected boolean result");
        }
    }

    #[test]
    fn test_boolean_not_folding() {
        let rule = ExpressionEvaluator;

        let condition = ConditionTree::Not(Box::new(rule.create_boolean_literal(true)));

        let result = rule.apply(&condition).unwrap();

        // Should fold to false
        if let Some(val) = rule.try_evaluate_to_boolean(&result).unwrap() {
            assert!(!val);
        } else {
            panic!("Expected boolean result");
        }
    }

    #[test]
    fn test_double_negation_elimination() {
        let rule = ExpressionEvaluator;

        let original_condition = rule.create_boolean_literal(true);
        let double_negated =
            ConditionTree::Not(Box::new(ConditionTree::Not(Box::new(original_condition.clone()))));

        let result = rule.apply(&double_negated).unwrap();

        // Should eliminate double negation and return original
        assert_eq!(result, original_condition);
    }

    #[test]
    fn test_and_short_circuit_false() {
        let rule = ExpressionEvaluator;

        // false AND anything -> false
        let condition = ConditionTree::And(
            Box::new(rule.create_boolean_literal(false)),
            Box::new(ConditionTree::Comparison(Condition {
                column: "some_column".to_string(),
                operator: "=".to_string(),
                value: AstExpressionValue::Literal(AstLiteralValue::Number("42".to_string())),
            })),
        );

        let result = rule.apply(&condition).unwrap();

        // Should short-circuit to false
        if let Some(val) = rule.try_evaluate_to_boolean(&result).unwrap() {
            assert!(!val);
        } else {
            panic!("Expected boolean result");
        }
    }

    #[test]
    fn test_or_short_circuit_true() {
        let rule = ExpressionEvaluator;

        // true OR anything -> true
        let condition = ConditionTree::Or(
            Box::new(rule.create_boolean_literal(true)),
            Box::new(ConditionTree::Comparison(Condition {
                column: "some_column".to_string(),
                operator: "=".to_string(),
                value: AstExpressionValue::Literal(AstLiteralValue::Number("42".to_string())),
            })),
        );

        let result = rule.apply(&condition).unwrap();

        // Should short-circuit to true
        if let Some(val) = rule.try_evaluate_to_boolean(&result).unwrap() {
            assert!(val);
        } else {
            panic!("Expected boolean result");
        }
    }

    #[test]
    fn test_self_comparison_folding() {
        let rule = ExpressionEvaluator;

        // column = column must NOT fold to true because NULL = NULL is UNKNOWN in SQL
        let condition = ConditionTree::Comparison(Condition {
            column: "test_column".to_string(),
            operator: "=".to_string(),
            value: AstExpressionValue::ColumnIdentifier("test_column".to_string()),
        });

        let result = rule.apply(&condition).unwrap();
        assert_eq!(result, condition);
    }

    #[test]
    fn test_self_comparison_inequality() {
        let rule = ExpressionEvaluator;

        // column != column must NOT fold to false because NULL != NULL is UNKNOWN in SQL
        let condition = ConditionTree::Comparison(Condition {
            column: "test_column".to_string(),
            operator: "!=".to_string(),
            value: AstExpressionValue::ColumnIdentifier("test_column".to_string()),
        });

        let result = rule.apply(&condition).unwrap();
        assert_eq!(result, condition);
    }

    #[test]
    fn test_tautology_detection() {
        let rule = ExpressionEvaluator;

        let tautology = rule.create_boolean_literal(true);
        assert!(rule.is_tautology(&tautology).unwrap());

        let not_tautology = rule.create_boolean_literal(false);
        assert!(!rule.is_tautology(&not_tautology).unwrap());
    }

    #[test]
    fn test_contradiction_detection() {
        let rule = ExpressionEvaluator;

        let contradiction = rule.create_boolean_literal(false);
        assert!(rule.is_contradiction(&contradiction).unwrap());

        let not_contradiction = rule.create_boolean_literal(true);
        assert!(!rule.is_contradiction(&not_contradiction).unwrap());
    }

    #[test]
    fn test_number_literal_normalization() {
        let rule = ExpressionEvaluator;

        let condition = ConditionTree::Comparison(Condition {
            column: "test_column".to_string(),
            operator: "=".to_string(),
            value: AstExpressionValue::Literal(AstLiteralValue::Number("42.0".to_string())),
        });

        let result = rule.apply(&condition).unwrap();

        // Should normalize 42.0 to 42
        if let ConditionTree::Comparison(comp) = result {
            if let AstExpressionValue::Literal(AstLiteralValue::Number(num)) = comp.value {
                assert_eq!(num, "42");
            }
        }

        // Must preserve integer literals and floats outside exact f64 integer range
        for raw in [
            "9007199254740993",
            "9223372036854775808",
            "9007199254740993.0",
            "42.00000000000000001",
        ] {
            let cond = ConditionTree::Comparison(Condition {
                column: "test_column".to_string(),
                operator: "=".to_string(),
                value: AstExpressionValue::Literal(AstLiteralValue::Number(raw.to_string())),
            });
            assert_eq!(rule.apply(&cond).unwrap(), cond, "must not rewrite {raw}");
        }
    }
}
