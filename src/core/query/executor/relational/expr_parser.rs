//! Recursive-descent parser for extended SQL scalar and predicate expressions.

use super::ast::{BinOp, CastType, ScalarExpr, UnOp};
use super::lexer::Tok;
use crate::core::common::types::Decimal;
use crate::core::common::OxidbError;

const MAX_EXPR_DEPTH: usize = 64;
const MAX_EXPR_CHAIN: usize = 128;

pub(crate) use crate::core::query::sql::parser::Cursor;

impl Cursor<'_> {
    pub(crate) fn parse_expr(&mut self) -> Result<ScalarExpr, OxidbError> {
        self.nested(|cursor| cursor.parse_or(0))
    }

    fn parse_or(&mut self, depth: usize) -> Result<ScalarExpr, OxidbError> {
        check_depth(depth)?;
        let mut left = self.parse_and(depth + 1)?;
        let mut chain = 0usize;
        while self.eat_kw("OR") {
            check_chain(&mut chain)?;
            let right = self.parse_and(depth + 1)?;
            left =
                ScalarExpr::Binary { op: BinOp::Or, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_and(&mut self, depth: usize) -> Result<ScalarExpr, OxidbError> {
        check_depth(depth)?;
        let mut left = self.parse_not(depth + 1)?;
        let mut chain = 0usize;
        while self.eat_kw("AND") {
            check_chain(&mut chain)?;
            let right = self.parse_not(depth + 1)?;
            left =
                ScalarExpr::Binary { op: BinOp::And, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_not(&mut self, depth: usize) -> Result<ScalarExpr, OxidbError> {
        check_depth(depth)?;
        if self.is_kw("NOT") && self.peek_at(1).is_some_and(|l| l.is_kw("EXISTS")) {
            self.pos += 2;
            self.expect_tok(&Tok::LParen, "'('")?;
            let query = self.parse_query()?;
            self.expect_tok(&Tok::RParen, "')'")?;
            return Ok(ScalarExpr::Exists { query: Box::new(query), negated: true });
        }
        if self.eat_kw("NOT") {
            let inner = self.parse_not(depth + 1)?;
            return Ok(ScalarExpr::Unary { op: UnOp::Not, expr: Box::new(inner) });
        }
        if self.eat_kw("EXISTS") {
            self.expect_tok(&Tok::LParen, "'('")?;
            let query = self.parse_query()?;
            self.expect_tok(&Tok::RParen, "')'")?;
            return Ok(ScalarExpr::Exists { query: Box::new(query), negated: false });
        }
        self.parse_comparison(depth + 1)
    }

    fn parse_comparison(&mut self, depth: usize) -> Result<ScalarExpr, OxidbError> {
        check_depth(depth)?;
        let mut expr = self.parse_concat(depth + 1)?;
        let mut chain = 0usize;
        loop {
            if self.eat_kw("IS") {
                check_chain(&mut chain)?;
                let negated = self.eat_kw("NOT");
                if self.eat_kw("NULL") {
                    expr = ScalarExpr::IsNull { expr: Box::new(expr), negated };
                } else if self.eat_kw("TRUE") {
                    expr = ScalarExpr::IsBool { expr: Box::new(expr), value: true, negated };
                } else if self.eat_kw("FALSE") {
                    expr = ScalarExpr::IsBool { expr: Box::new(expr), value: false, negated };
                } else if self.eat_kw("DISTINCT") {
                    self.expect_kw("FROM")?;
                    let right = self.parse_concat(depth + 1)?;
                    expr = ScalarExpr::IsDistinctFrom {
                        left: Box::new(expr),
                        right: Box::new(right),
                        negated,
                    };
                } else {
                    return Err(OxidbError::SqlParsing(
                        "Expected NULL, TRUE, FALSE, or DISTINCT FROM after IS".into(),
                    ));
                }
                continue;
            }
            let negated = if self.is_kw("NOT")
                && self.peek_at(1).is_some_and(|l| {
                    l.is_kw("IN")
                        || l.is_kw("BETWEEN")
                        || l.is_kw("LIKE")
                        || l.is_kw("ILIKE")
                        || l.is_kw("REGEXP")
                        || l.is_kw("SIMILAR")
                }) {
                self.pos += 1;
                true
            } else {
                false
            };
            if self.eat_kw("BETWEEN") {
                check_chain(&mut chain)?;
                let low = self.parse_concat(depth + 1)?;
                self.expect_kw("AND")?;
                let high = self.parse_concat(depth + 1)?;
                expr = ScalarExpr::Between {
                    expr: Box::new(expr),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated,
                };
                continue;
            }
            if self.eat_kw("IN") {
                check_chain(&mut chain)?;
                self.expect_tok(&Tok::LParen, "'('")?;
                if self.is_kw("SELECT") || self.is_kw("WITH") {
                    let query = self.parse_query()?;
                    self.expect_tok(&Tok::RParen, "')'")?;
                    expr = ScalarExpr::InSubquery {
                        expr: Box::new(expr),
                        query: Box::new(query),
                        negated,
                    };
                    continue;
                }
                let mut list = Vec::new();
                if !self.eat_tok(&Tok::RParen) {
                    loop {
                        list.push(self.parse_expr()?);
                        if !self.eat_tok(&Tok::Comma) {
                            break;
                        }
                    }
                    self.expect_tok(&Tok::RParen, "')'")?;
                }
                expr = ScalarExpr::InList { expr: Box::new(expr), list, negated };
                continue;
            }
            if self.eat_kw("SIMILAR") {
                check_chain(&mut chain)?;
                self.expect_kw("TO")?;
                let pattern = self.parse_concat(depth + 1)?;
                expr = ScalarExpr::Func { name: "SIMILAR TO".into(), args: vec![expr, pattern] };
                if negated {
                    expr = ScalarExpr::Unary { op: UnOp::Not, expr: Box::new(expr) };
                }
                continue;
            }
            if self.eat_kw("REGEXP") {
                check_chain(&mut chain)?;
                let pattern = self.parse_concat(depth + 1)?;
                expr = ScalarExpr::Binary {
                    op: if negated { BinOp::RegexNotMatch } else { BinOp::RegexMatch },
                    left: Box::new(expr),
                    right: Box::new(pattern),
                };
                continue;
            }
            if self.eat_kw("LIKE") {
                check_chain(&mut chain)?;
                let pattern = self.parse_concat(depth + 1)?;
                expr = ScalarExpr::Like {
                    expr: Box::new(expr),
                    pattern: Box::new(pattern),
                    case_insensitive: false,
                    negated,
                };
                continue;
            }
            if self.eat_kw("ILIKE") {
                check_chain(&mut chain)?;
                let pattern = self.parse_concat(depth + 1)?;
                expr = ScalarExpr::Like {
                    expr: Box::new(expr),
                    pattern: Box::new(pattern),
                    case_insensitive: true,
                    negated,
                };
                continue;
            }
            let op = match self.peek().map(|l| &l.tok) {
                Some(Tok::Eq) => Some(BinOp::Eq),
                Some(Tok::NotEq) => Some(BinOp::NotEq),
                Some(Tok::NullSafeEq) => Some(BinOp::NullSafeEq),
                Some(Tok::Lt) => Some(BinOp::Lt),
                Some(Tok::Le) => Some(BinOp::Le),
                Some(Tok::Gt) => Some(BinOp::Gt),
                Some(Tok::Ge) => Some(BinOp::Ge),
                Some(Tok::JsonContains) => Some(BinOp::JsonContains),
                Some(Tok::RegexMatch) => Some(BinOp::RegexMatch),
                Some(Tok::RegexNotMatch) => Some(BinOp::RegexNotMatch),
                Some(Tok::RegexIMatch) => Some(BinOp::RegexIMatch),
                Some(Tok::RegexNotIMatch) => Some(BinOp::RegexNotIMatch),
                _ => None,
            };
            if let Some(op) = op {
                check_chain(&mut chain)?;
                self.pos += 1;
                let right = self.parse_concat(depth + 1)?;
                expr = ScalarExpr::Binary { op, left: Box::new(expr), right: Box::new(right) };
                continue;
            }
            break;
        }
        Ok(expr)
    }

    pub(super) fn parse_concat(&mut self, depth: usize) -> Result<ScalarExpr, OxidbError> {
        check_depth(depth)?;
        let mut left = self.parse_additive(depth + 1)?;
        let mut chain = 0usize;
        while self.eat_tok(&Tok::Concat) {
            check_chain(&mut chain)?;
            let right = self.parse_additive(depth + 1)?;
            left = ScalarExpr::Binary {
                op: BinOp::Concat,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_additive(&mut self, depth: usize) -> Result<ScalarExpr, OxidbError> {
        check_depth(depth)?;
        let mut left = self.parse_multiplicative(depth + 1)?;
        let mut chain = 0usize;
        loop {
            let op = match self.peek().map(|l| &l.tok) {
                Some(Tok::Plus) => BinOp::Add,
                Some(Tok::Minus) => BinOp::Sub,
                _ => break,
            };
            check_chain(&mut chain)?;
            self.pos += 1;
            let right = self.parse_multiplicative(depth + 1)?;
            left = ScalarExpr::Binary { op, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self, depth: usize) -> Result<ScalarExpr, OxidbError> {
        check_depth(depth)?;
        let mut left = self.parse_unary(depth + 1)?;
        let mut chain = 0usize;
        loop {
            let op = match self.peek().map(|l| &l.tok) {
                Some(Tok::Star) => BinOp::Mul,
                Some(Tok::Slash) => BinOp::Div,
                Some(Tok::Percent) => BinOp::Mod,
                _ => break,
            };
            check_chain(&mut chain)?;
            self.pos += 1;
            let right = self.parse_unary(depth + 1)?;
            left = ScalarExpr::Binary { op, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_unary(&mut self, depth: usize) -> Result<ScalarExpr, OxidbError> {
        check_depth(depth)?;
        if self.eat_tok(&Tok::Minus) {
            if matches!(
                self.peek().map(|l| &l.tok),
                Some(Tok::Num(raw)) if raw.trim_start_matches('0') == "9223372036854775808"
            ) && !matches!(
                self.tokens.get(self.pos + 1).map(|l| &l.tok),
                Some(Tok::DoubleColon | Tok::Arrow | Tok::ArrowText)
            ) {
                self.pos += 1;
                return Ok(ScalarExpr::Int(i64::MIN));
            }
            return Ok(ScalarExpr::Unary {
                op: UnOp::Neg,
                expr: Box::new(self.parse_unary(depth + 1)?),
            });
        }
        if self.eat_tok(&Tok::Plus) {
            return Ok(ScalarExpr::Unary {
                op: UnOp::Pos,
                expr: Box::new(self.parse_unary(depth + 1)?),
            });
        }
        self.parse_postfix(depth + 1)
    }

    fn parse_postfix(&mut self, depth: usize) -> Result<ScalarExpr, OxidbError> {
        let mut expr = self.parse_primary(depth + 1)?;
        let mut chain = 0usize;
        loop {
            if self.eat_tok(&Tok::DoubleColon) {
                check_chain(&mut chain)?;
                let target = self.parse_cast_type()?;
                expr = ScalarExpr::Cast { expr: Box::new(expr), target };
            } else if self.eat_tok(&Tok::Arrow) {
                check_chain(&mut chain)?;
                let key = self.parse_primary(depth + 1)?;
                expr = ScalarExpr::Binary {
                    op: BinOp::JsonArrow,
                    left: Box::new(expr),
                    right: Box::new(key),
                };
            } else if self.eat_tok(&Tok::ArrowText) {
                check_chain(&mut chain)?;
                let key = self.parse_primary(depth + 1)?;
                expr = ScalarExpr::Binary {
                    op: BinOp::JsonArrowText,
                    left: Box::new(expr),
                    right: Box::new(key),
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self, depth: usize) -> Result<ScalarExpr, OxidbError> {
        check_depth(depth)?;
        let lex = self
            .bump()
            .ok_or_else(|| OxidbError::SqlParsing("Unexpected end of expression".into()))?;
        match &lex.tok {
            Tok::Int(v) => Ok(ScalarExpr::Int(*v)),
            Tok::Num(raw) => {
                if raw.contains(['e', 'E']) {
                    let f: f64 = raw
                        .parse()
                        .map_err(|_| OxidbError::SqlParsing(format!("Invalid number '{raw}'")))?;
                    Ok(ScalarExpr::Float(f))
                } else {
                    match Decimal::parse_literal(raw) {
                        Ok(dec) => Ok(ScalarExpr::Decimal(dec)),
                        Err(_) => {
                            let f: f64 = raw.parse().map_err(|_| {
                                OxidbError::SqlParsing(format!("Invalid number '{raw}'"))
                            })?;
                            Ok(ScalarExpr::Float(f))
                        }
                    }
                }
            }
            Tok::Str(s) => Ok(ScalarExpr::Str(s.clone())),
            Tok::QuestionParam => {
                self.saw_question = true;
                if self.saw_dollar {
                    return Err(OxidbError::SqlParsing(
                        "Cannot mix '?' and '$n' parameter placeholders".into(),
                    ));
                }
                let idx = self.next_question_param;
                self.next_question_param += 1;
                Ok(ScalarExpr::Param(idx))
            }
            Tok::DollarParam(n) => {
                self.saw_dollar = true;
                if self.saw_question {
                    return Err(OxidbError::SqlParsing(
                        "Cannot mix '?' and '$n' parameter placeholders".into(),
                    ));
                }
                Ok(ScalarExpr::Param(*n - 1))
            }
            Tok::LParen => {
                if self.is_kw("SELECT") || self.is_kw("WITH") {
                    let query = self.parse_query()?;
                    self.expect_tok(&Tok::RParen, "')'")?;
                    Ok(ScalarExpr::ScalarSubquery(Box::new(query)))
                } else {
                    let inner = self.parse_expr()?;
                    self.expect_tok(&Tok::RParen, "')'")?;
                    Ok(inner)
                }
            }
            Tok::QuotedIdent(name) => self.parse_ident_tail(name.clone()),
            Tok::Word(raw) => {
                let up = lex.upper.as_str();
                match up {
                    "NULL" => Ok(ScalarExpr::Null),
                    "TRUE" => Ok(ScalarExpr::Bool(true)),
                    "FALSE" => Ok(ScalarExpr::Bool(false)),
                    "CURRENT_DATE" => {
                        Ok(ScalarExpr::Func { name: "CURRENT_DATE".into(), args: vec![] })
                    }
                    "CURRENT_TIMESTAMP" => {
                        Ok(ScalarExpr::Func { name: "CURRENT_TIMESTAMP".into(), args: vec![] })
                    }
                    "CASE" => self.parse_case(),
                    "CAST" => {
                        self.expect_tok(&Tok::LParen, "'('")?;
                        let inner = self.parse_expr()?;
                        self.expect_kw("AS")?;
                        let target = self.parse_cast_type()?;
                        self.expect_tok(&Tok::RParen, "')'")?;
                        Ok(ScalarExpr::Cast { expr: Box::new(inner), target })
                    }
                    "DATE" | "TIME" | "TIMESTAMP" | "TIMESTAMPTZ" | "INTERVAL"
                        if matches!(self.peek().map(|l| &l.tok), Some(Tok::Str(_))) =>
                    {
                        let Some(Tok::Str(lit)) = self.bump().map(|l| &l.tok) else {
                            return Err(OxidbError::SqlParsing("Expected string literal".into()));
                        };
                        let target = match up {
                            "DATE" => CastType::Date,
                            "TIME" => CastType::Time,
                            "TIMESTAMP" => CastType::Timestamp,
                            "TIMESTAMPTZ" => CastType::TimestampTz,
                            _ => CastType::Interval,
                        };
                        Ok(ScalarExpr::Cast {
                            expr: Box::new(ScalarExpr::Str(lit.clone())),
                            target,
                        })
                    }
                    _ if self.eat_tok(&Tok::LParen) => self.parse_call(up, raw),
                    _ => self.parse_ident_tail(raw.clone()),
                }
            }
            _ => Err(OxidbError::SqlParsing("Unexpected token in expression".into())),
        }
    }

    fn parse_ident_tail(&mut self, name: String) -> Result<ScalarExpr, OxidbError> {
        if self.eat_tok(&Tok::Dot) {
            let col = self.expect_ident()?;
            Ok(ScalarExpr::Column { table: Some(name), name: col })
        } else {
            Ok(ScalarExpr::Column { table: None, name })
        }
    }

    fn parse_case(&mut self) -> Result<ScalarExpr, OxidbError> {
        let operand = if self.is_kw("WHEN") { None } else { Some(Box::new(self.parse_expr()?)) };
        let mut when_then = Vec::new();
        while self.eat_kw("WHEN") {
            let cond = self.parse_expr()?;
            self.expect_kw("THEN")?;
            let val = self.parse_expr()?;
            when_then.push((cond, val));
        }
        if when_then.is_empty() {
            return Err(OxidbError::SqlParsing("CASE requires at least one WHEN branch".into()));
        }
        let else_expr = if self.eat_kw("ELSE") { Some(Box::new(self.parse_expr()?)) } else { None };
        self.expect_kw("END")?;
        Ok(ScalarExpr::Case { operand, when_then, else_expr })
    }
}

#[inline]
fn check_depth(depth: usize) -> Result<(), OxidbError> {
    if depth > MAX_EXPR_DEPTH {
        return Err(OxidbError::SqlParsing("Expression nesting depth exceeded".into()));
    }
    Ok(())
}

#[inline]
fn check_chain(chain: &mut usize) -> Result<(), OxidbError> {
    *chain += 1;
    if *chain > MAX_EXPR_CHAIN {
        return Err(OxidbError::SqlParsing("Expression operator chain depth exceeded".into()));
    }
    Ok(())
}
