//! Join syntax shares table, alias and expression productions with SELECT.
use super::ast::{JoinKind, JoinSpec};
use super::expr_parser::Cursor;
use super::lexer::Tok;
use crate::core::common::OxidbError;
impl Cursor<'_> {
    pub(super) fn parse_optional_join(&mut self) -> Result<Option<JoinSpec>, OxidbError> {
        let natural = self.eat_kw("NATURAL");
        let kind = if !natural && self.eat_tok(&Tok::Comma) {
            let lateral = self.eat_kw("LATERAL");
            let source = self.parse_table_source()?;
            return Ok(Some(JoinSpec {
                kind: JoinKind::Cross,
                source,
                on: None,
                using: None,
                lateral,
            }));
        } else if self.eat_kw("CROSS") {
            self.expect_kw("JOIN")?;
            JoinKind::Cross
        } else if self.eat_kw("INNER") {
            self.expect_kw("JOIN")?;
            JoinKind::Inner
        } else if self.eat_kw("LEFT") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            JoinKind::Left
        } else if self.eat_kw("RIGHT") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            JoinKind::Right
        } else if self.eat_kw("FULL") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            JoinKind::Full
        } else if self.eat_kw("JOIN") {
            JoinKind::Inner
        } else if natural {
            return Err(OxidbError::SqlParsing("Expected JOIN after NATURAL".into()));
        } else {
            return Ok(None);
        };
        let lateral = self.eat_kw("LATERAL");
        let source = self.parse_table_source()?;
        let mut using = None;
        let on = if natural {
            if kind == JoinKind::Cross {
                return Err(OxidbError::SqlParsing("Invalid NATURAL CROSS JOIN".into()));
            }
            using = Some(Box::default());
            None
        } else if kind == JoinKind::Cross {
            None
        } else if self.eat_kw("USING") {
            self.expect_tok(&Tok::LParen, "'('")?;
            let mut keys = Vec::new();
            loop {
                keys.push(self.expect_ident()?);
                if !self.eat_tok(&Tok::Comma) {
                    break;
                }
            }
            self.expect_tok(&Tok::RParen, "')'")?;
            using = Some(keys.into_boxed_slice());
            None
        } else {
            self.expect_kw("ON")?;
            Some(self.parse_expr()?)
        };
        Ok(Some(JoinSpec { kind, source, on, using, lateral }))
    }
}
