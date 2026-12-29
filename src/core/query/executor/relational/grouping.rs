//! Expand grouping masks once per statement, partition one set at a time.
//! The mask is independent of data NULLs and preserves repeated GROUPING SETS.
use super::ast::ScalarExpr;
use super::eval::{resolve_column_index, ColInfo};
use super::expr_parser::Cursor;
use super::lexer::Tok;
use crate::core::common::OxidbError;

type Grouping = (Vec<ScalarExpr>, Option<Box<[u64]>>);

impl Cursor<'_> {
    pub(super) fn parse_grouping(&mut self) -> Result<Grouping, OxidbError> {
        let mut keys = Vec::new();
        if self.is_kw("GROUPING") && self.peek_at(1).is_some_and(|t| t.is_kw("SETS")) {
            self.pos += 2;
            self.expect_tok(&Tok::LParen, "'('")?;
            let mut sets = Vec::new();
            loop {
                let tuple = self.eat_tok(&Tok::LParen);
                let mut mask = 0;
                if !tuple || !self.eat_tok(&Tok::RParen) {
                    loop {
                        let expr = self.parse_expr()?;
                        let pos =
                            keys.iter().position(|key| same(key, &expr)).unwrap_or_else(|| {
                                keys.push(expr);
                                keys.len() - 1
                            });
                        check_size(keys.len())?;
                        mask |= 1u64 << pos;
                        if !tuple || !self.eat_tok(&Tok::Comma) {
                            break;
                        }
                    }
                    if tuple {
                        self.expect_tok(&Tok::RParen, "')'")?;
                    }
                }
                sets.push(mask);
                if !self.eat_tok(&Tok::Comma) {
                    break;
                }
            }
            self.expect_tok(&Tok::RParen, "')'")?;
            return Ok((keys, Some(sets.into_boxed_slice())));
        }
        let cube = self.is_kw("CUBE");
        let expanded =
            (cube || self.is_kw("ROLLUP")) && self.peek_at(1).is_some_and(|t| t.tok == Tok::LParen);
        if expanded {
            self.pos += 2;
        }
        loop {
            keys.push(self.parse_expr()?);
            if !self.eat_tok(&Tok::Comma) {
                break;
            }
        }
        if expanded {
            self.expect_tok(&Tok::RParen, "')'")?;
        } else if self.eat_kw("WITH") {
            self.expect_kw("ROLLUP")?;
        } else {
            return Ok((keys, None));
        }
        check_size(keys.len())?;
        let masks: Vec<u64> = if expanded && cube {
            if keys.len() > 12 {
                return Err(OxidbError::SqlParsing("CUBE exceeds 4096 grouping sets".into()));
            }
            (0..1u64 << keys.len()).rev().collect()
        } else {
            (0..=keys.len()).rev().map(|i| (1u64 << i) - 1).collect()
        };
        Ok((keys, Some(masks.into_boxed_slice())))
    }
}

fn same(a: &ScalarExpr, b: &ScalarExpr) -> bool {
    matches!((a,b),(ScalarExpr::Column {table:t,name:x},ScalarExpr::Column {table:u,name:y})
        if t == u && x.eq_ignore_ascii_case(y))
}

fn check_size(size: usize) -> Result<(), OxidbError> {
    if size > 63 {
        return Err(OxidbError::SqlParsing("Too many grouping keys".into()));
    }
    Ok(())
}

pub(super) fn slot(key: &ScalarExpr, layout: &[ColInfo]) -> Result<usize, OxidbError> {
    if let ScalarExpr::Column { table, name } = key {
        resolve_column_index(layout, table.as_deref(), name)
    } else {
        Err(OxidbError::SqlParsing("Grouping sets require column references".into()))
    }
}

pub(super) fn grouping_value(
    args: &[ScalarExpr],
    ctx: &super::eval::EvalCtx<'_>,
) -> Result<crate::core::types::DataType, OxidbError> {
    use crate::core::types::DataType;
    let keys = ctx
        .grouping
        .ok_or_else(|| OxidbError::SqlParsing("GROUPING outside grouping sets".into()))?;
    if args.is_empty() || args.len() > 63 {
        return Err(OxidbError::SqlParsing("Invalid GROUPING arity".into()));
    }
    let mut result = 0;
    for arg in args {
        let slot = slot(arg, ctx.layout)?;
        let (_, absent) = keys
            .iter()
            .find(|(i, _)| *i == slot)
            .ok_or_else(|| OxidbError::SqlParsing("Unknown grouping key".into()))?;
        result = 2 * result + i64::from(*absent);
    }
    Ok(DataType::Integer(result))
}
