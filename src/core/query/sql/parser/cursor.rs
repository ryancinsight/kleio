//! Shared SQL grammar cursor. Statement-specific productions extend this type.
use crate::core::common::OxidbError;
use crate::core::query::executor::relational::lexer::{Lexeme, Tok};

type Lookup<'a> = dyn Fn(&Vec<u8>) -> Result<Option<Vec<u8>>, OxidbError> + 'a;

pub(crate) struct Cursor<'a> {
    pub(crate) lookup: Option<&'a Lookup<'a>>,
    nesting: usize,
    pub(crate) tokens: &'a [Lexeme],
    pub(crate) pos: usize,
    pub(crate) next_question_param: usize,
    pub(crate) saw_question: bool,
    pub(crate) saw_dollar: bool,
}

impl<'a> Cursor<'a> {
    pub(crate) const fn new(tokens: &'a [Lexeme]) -> Self {
        Self {
            tokens,
            lookup: None,
            nesting: 0,
            pos: 0,
            next_question_param: 0,
            saw_question: false,
            saw_dollar: false,
        }
    }

    pub(crate) fn nested<T>(
        &mut self,
        parse: impl FnOnce(&mut Self) -> Result<T, OxidbError>,
    ) -> Result<T, OxidbError> {
        if self.nesting >= 32 {
            return Err(OxidbError::SqlParsing("SQL nesting limit exceeded".into()));
        }
        self.nesting += 1;
        let result = parse(self);
        self.nesting -= 1;
        result
    }

    pub(crate) fn peek(&self) -> Option<&'a Lexeme> {
        self.tokens.get(self.pos)
    }

    pub(crate) fn peek_at(&self, offset: usize) -> Option<&'a Lexeme> {
        self.tokens.get(self.pos + offset)
    }

    pub(crate) fn bump(&mut self) -> Option<&'a Lexeme> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    pub(crate) fn is_kw(&self, kw: &str) -> bool {
        self.peek().is_some_and(|l| l.is_kw(kw))
    }

    pub(crate) fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    pub(crate) fn expect_kw(&mut self, kw: &str) -> Result<(), OxidbError> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(OxidbError::SqlParsing(format!("Expected keyword {kw}")))
        }
    }

    pub(crate) fn eat_tok(&mut self, expected: &Tok) -> bool {
        if self.peek().is_some_and(|l| &l.tok == expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    pub(crate) fn expect_tok(&mut self, expected: &Tok, label: &str) -> Result<(), OxidbError> {
        if self.eat_tok(expected) {
            Ok(())
        } else {
            Err(OxidbError::SqlParsing(format!("Expected {label}")))
        }
    }

    pub(crate) fn expect_ident(&mut self) -> Result<String, OxidbError> {
        match self.bump().map(|l| &l.tok) {
            Some(Tok::Word(s) | Tok::QuotedIdent(s)) => Ok(s.clone()),
            _ => Err(OxidbError::SqlParsing("Expected identifier".into())),
        }
    }

    pub(crate) fn relation_name(&mut self) -> Result<String, OxidbError> {
        let first = self.expect_ident()?;
        if !self.eat_tok(&Tok::Dot) {
            return Ok(first);
        }
        let table = self.expect_ident()?;
        if first.eq_ignore_ascii_case("public") {
            return Ok(table);
        }
        Ok(format!("{first}.{table}"))
    }

    pub(crate) fn finish(&mut self) -> Result<(), OxidbError> {
        let _ = self.eat_tok(&Tok::Semicolon);
        if self.peek().is_some() {
            return Err(OxidbError::SqlParsing("Unexpected trailing SQL tokens".into()));
        }
        Ok(())
    }
}
