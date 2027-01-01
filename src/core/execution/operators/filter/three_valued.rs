//! Full SQL three-valued logic (`TRUE`, `FALSE`, `UNKNOWN`) predicate evaluation.

use super::{equal, order, FilterOperator};
use crate::core::common::OxidbError;
use crate::core::execution::Tuple;
use crate::core::optimizer::Expression;
use crate::core::types::{schema::Schema, DataType};
use std::sync::Arc;

/// SQL three-valued logic truth value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tribool {
    True,
    False,
    Unknown,
}

impl Tribool {
    pub(crate) const fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    pub(crate) const fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    pub(crate) const fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }

    pub(crate) const fn from_bool(value: bool) -> Self {
        if value {
            Self::True
        } else {
            Self::False
        }
    }
}

/// Evaluate a predicate expression iteratively under exact SQL 3VL semantics.
/// Avoids call-stack overflow on deeply nested predicates and eliminates
/// per-row heap allocations for simple leaf predicates and `AND`/`OR` dispatch.
pub(crate) fn eval_three_valued(
    tuple: &Tuple,
    predicate: &Expression,
    schema: Option<&Arc<Schema>>,
) -> Result<Tribool, OxidbError> {
    enum EvalFrame<'a> {
        Not,
        AndAfterLeft(&'a Expression),
        AndCombine(Tribool),
        OrAfterLeft(&'a Expression),
        OrCombine(Tribool),
    }

    let mut stack: Vec<EvalFrame<'_>> = Vec::new();
    let mut current = predicate;

    'eval: loop {
        let mut val = loop {
            match current {
                Expression::UnaryOp { op, expr } if op.eq_ignore_ascii_case("NOT") => {
                    stack.push(EvalFrame::Not);
                    current = expr;
                }
                Expression::BinaryOp { left, op, right } if op.eq_ignore_ascii_case("AND") => {
                    stack.push(EvalFrame::AndAfterLeft(right));
                    current = left;
                }
                Expression::BinaryOp { left, op, right } if op.eq_ignore_ascii_case("OR") => {
                    stack.push(EvalFrame::OrAfterLeft(right));
                    current = left;
                }
                Expression::BinaryOp { op, .. } => {
                    return Err(OxidbError::NotImplemented {
                        feature: format!("Logical operator '{op}' not implemented in BinaryOp."),
                    });
                }
                leaf => break eval_three_valued_leaf(tuple, leaf, schema)?,
            }
        };

        while let Some(frame) = stack.pop() {
            match frame {
                EvalFrame::Not => val = val.not(),
                EvalFrame::AndAfterLeft(right) => {
                    if val != Tribool::False {
                        stack.push(EvalFrame::AndCombine(val));
                        current = right;
                        continue 'eval;
                    }
                }
                EvalFrame::AndCombine(lhs) => val = lhs.and(val),
                EvalFrame::OrAfterLeft(right) => {
                    if val != Tribool::True {
                        stack.push(EvalFrame::OrCombine(val));
                        current = right;
                        continue 'eval;
                    }
                }
                EvalFrame::OrCombine(lhs) => val = lhs.or(val),
            }
        }

        return Ok(val);
    }
}

fn eval_three_valued_leaf(
    tuple: &Tuple,
    predicate: &Expression,
    schema: Option<&Arc<Schema>>,
) -> Result<Tribool, OxidbError> {
    match predicate {
        Expression::Literal(DataType::Boolean(b)) => Ok(Tribool::from_bool(*b)),
        Expression::Literal(DataType::Null) => Ok(Tribool::Unknown),
        Expression::Column(_) => {
            let val = FilterOperator::eval_operand(tuple, predicate, schema)?;
            match &*val {
                DataType::Boolean(b) => Ok(Tribool::from_bool(*b)),
                DataType::Null => Ok(Tribool::Unknown),
                other => Err(OxidbError::Type(format!(
                    "Expected BOOLEAN predicate column, found {}",
                    other.type_name()
                ))),
            }
        }
        Expression::CompareOp { left, op, right } => eval_compare(tuple, left, op, right, schema),
        Expression::InList { expr, list, negated } => {
            let lhs = FilterOperator::eval_operand(tuple, expr, schema)?;
            let mut saw_null = matches!(&*lhs, DataType::Null);
            let mut matched = false;
            for item in list {
                let rhs = FilterOperator::eval_operand(tuple, item, schema)?;
                if matches!(&*lhs, DataType::Null) || matches!(&*rhs, DataType::Null) {
                    saw_null = true;
                    continue;
                }
                if equal(&lhs, &rhs, "IN")? {
                    matched = true;
                    break;
                }
            }
            let result = if matched {
                Tribool::True
            } else if saw_null {
                Tribool::Unknown
            } else {
                Tribool::False
            };
            Ok(if *negated { result.not() } else { result })
        }
        Expression::Between { expr, low, high, negated } => {
            let val = FilterOperator::eval_operand(tuple, expr, schema)?;
            let low_val = FilterOperator::eval_operand(tuple, low, schema)?;
            let high_val = FilterOperator::eval_operand(tuple, high, schema)?;
            let ge_low = if matches!(&*val, DataType::Null) || matches!(&*low_val, DataType::Null) {
                Tribool::Unknown
            } else {
                Tribool::from_bool(order(&val, &low_val, "BETWEEN")?.is_ge())
            };
            let le_high = if matches!(&*val, DataType::Null) || matches!(&*high_val, DataType::Null)
            {
                Tribool::Unknown
            } else {
                Tribool::from_bool(order(&val, &high_val, "BETWEEN")?.is_le())
            };
            let result = ge_low.and(le_high);
            Ok(if *negated { result.not() } else { result })
        }
        Expression::Like { expr, pattern, case_insensitive, negated } => {
            let val = FilterOperator::eval_operand(tuple, expr, schema)?;
            let pat = FilterOperator::eval_operand(tuple, pattern, schema)?;
            let result = match (&*val, &*pat) {
                (DataType::Null, _) | (_, DataType::Null) => Tribool::Unknown,
                (DataType::String(text), DataType::String(pat_text)) => {
                    Tribool::from_bool(like_match(text, pat_text, *case_insensitive))
                }
                _ => {
                    return Err(OxidbError::Type(
                        "LIKE/ILIKE operands must be text or NULL".to_string(),
                    ));
                }
            };
            Ok(if *negated { result.not() } else { result })
        }
        Expression::IsDistinctFrom { left, right, negated } => {
            let lhs = FilterOperator::eval_operand(tuple, left, schema)?;
            let rhs = FilterOperator::eval_operand(tuple, right, schema)?;
            let distinct = match (&*lhs, &*rhs) {
                (DataType::Null, DataType::Null) => false,
                (DataType::Null, _) | (_, DataType::Null) => true,
                (a, b) => !equal(a, b, "IS DISTINCT FROM")?,
            };
            Ok(Tribool::from_bool(if *negated { !distinct } else { distinct }))
        }
        _ => Err(OxidbError::NotImplemented {
            feature: "This type of expression is not supported as a predicate yet for direct evaluation in filter".to_string(),
        }),
    }
}

fn eval_compare(
    tuple: &Tuple,
    left: &Expression,
    op: &str,
    right: &Expression,
    schema: Option<&Arc<Schema>>,
) -> Result<Tribool, OxidbError> {
    let left_val = FilterOperator::eval_operand(tuple, left, schema)?;
    if matches!(op, "IS NULL" | "IS NOT NULL") {
        if !matches!(right, Expression::Literal(DataType::Null)) {
            return Err(OxidbError::InvalidInput {
                message: format!("{op} predicate requires a literal NULL operand"),
            });
        }
        let is_null = matches!(&*left_val, DataType::Null);
        return Ok(Tribool::from_bool(if op == "IS NULL" { is_null } else { !is_null }));
    }
    let right_val = FilterOperator::eval_operand(tuple, right, schema)?;
    if op == "<=>" {
        let eq = match (&*left_val, &*right_val) {
            (DataType::Null, DataType::Null) => true,
            (DataType::Null, _) | (_, DataType::Null) => false,
            (a, b) => equal(a, b, op)?,
        };
        return Ok(Tribool::from_bool(eq));
    }
    if matches!(op, "=" | "!=" | "<>" | "<" | ">" | "<=" | ">=")
        && (matches!(&*left_val, DataType::Null) || matches!(&*right_val, DataType::Null))
    {
        return Ok(Tribool::Unknown);
    }
    match op {
        "=" => equal(&left_val, &right_val, op).map(Tribool::from_bool),
        "!=" | "<>" => equal(&left_val, &right_val, op).map(|eq| Tribool::from_bool(!eq)),
        ">" => Ok(Tribool::from_bool(order(&left_val, &right_val, op)?.is_gt())),
        "<" => Ok(Tribool::from_bool(order(&left_val, &right_val, op)?.is_lt())),
        ">=" => Ok(Tribool::from_bool(order(&left_val, &right_val, op)?.is_ge())),
        "<=" => Ok(Tribool::from_bool(order(&left_val, &right_val, op)?.is_le())),
        _ => Err(OxidbError::NotImplemented {
            feature: format!("Operator '{op}' not implemented in CompareOp."),
        }),
    }
}

/// Match a SQL `LIKE`/`ILIKE` pattern (`%`, `_`, backslash escape) iteratively
/// without exponential backtracking.
pub(crate) fn like_match(text: &str, pattern: &str, case_insensitive: bool) -> bool {
    enum PatToken {
        Percent,
        AnyOne,
        Char(char),
    }

    let text_chars: Vec<char> = if case_insensitive {
        text.to_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    let pat_owned = if case_insensitive { pattern.to_lowercase() } else { String::new() };
    let pat_src = if case_insensitive { pat_owned.as_str() } else { pattern };
    let mut pat_tokens = Vec::new();
    let mut chars = pat_src.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some(escaped) => pat_tokens.push(PatToken::Char(escaped)),
                None => pat_tokens.push(PatToken::Char('\\')),
            },
            '%' => {
                if !matches!(pat_tokens.last(), Some(PatToken::Percent)) {
                    pat_tokens.push(PatToken::Percent);
                }
            }
            '_' => pat_tokens.push(PatToken::AnyOne),
            other => pat_tokens.push(PatToken::Char(other)),
        }
    }

    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text_chars.len() {
        if pi < pat_tokens.len() {
            match pat_tokens[pi] {
                PatToken::Percent => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                PatToken::AnyOne => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                PatToken::Char(expected) if expected == text_chars[ti] => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                PatToken::Char(_) => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < pat_tokens.len() && matches!(pat_tokens[pi], PatToken::Percent) {
        pi += 1;
    }
    pi == pat_tokens.len()
}
