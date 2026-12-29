//! Column-type and constraint-expression parsing helpers for `ddl_parser`.

use super::super::relational::lexer::Tok;
use crate::core::common::types::{ColumnType, DecimalType};
use crate::core::common::OxidbError;
use crate::core::query::sql::parser::Cursor;
use crate::core::types::constraints::SequenceSpec;

impl Cursor<'_> {
    pub(super) fn parse_column_type(
        &mut self,
    ) -> Result<(ColumnType, Option<SequenceSpec>, bool), OxidbError> {
        let raw = self.expect_ident()?.to_ascii_uppercase();
        let (dt, seq, nullable) = match raw.as_str() {
            "SERIAL" | "BIGSERIAL" | "SMALLSERIAL" => {
                (ColumnType::Integer, Some(SequenceSpec::Serial), false)
            }
            "INT" | "INTEGER" | "BIGINT" | "SMALLINT" => (ColumnType::Integer, None, true),
            "TEXT" | "CLOB" => (ColumnType::Text, None, true),
            "VARCHAR" | "CHAR" | "CHARACTER" => {
                if raw == "CHARACTER" {
                    let _ = self.eat_kw("VARYING");
                }
                let dt = if self.eat_tok(&Tok::LParen) {
                    let Some(Tok::Int(n)) = self.tokens.get(self.pos).map(|l| &l.tok) else {
                        return Err(OxidbError::SqlParsing("Expected VARCHAR length".into()));
                    };
                    self.pos += 1;
                    self.expect_tok(&Tok::RParen, "')'")?;
                    ColumnType::Varchar(
                        u32::try_from(*n).ok().filter(|size| *size > 0).ok_or_else(|| {
                            OxidbError::SqlParsing("VARCHAR length out of range".into())
                        })?,
                    )
                } else {
                    ColumnType::Text
                };
                (dt, None, true)
            }
            "BOOL" | "BOOLEAN" => (ColumnType::Boolean, None, true),
            "FLOAT" | "REAL" | "FLOAT4" | "FLOAT8" => (ColumnType::Float, None, true),
            "DOUBLE" => {
                let _ = self.eat_kw("PRECISION");
                (ColumnType::Float, None, true)
            }
            "BLOB" | "BYTEA" | "BINARY" | "VARBINARY" => (ColumnType::Blob, None, true),
            "DECIMAL" | "NUMERIC" => {
                let dt = if self.eat_tok(&Tok::LParen) {
                    let p = self.read_byte()?;
                    let s = if self.eat_tok(&Tok::Comma) { self.read_byte()? } else { 0 };
                    self.expect_tok(&Tok::RParen, "')'")?;
                    ColumnType::Decimal(
                        DecimalType::new(p, s)
                            .map_err(|e| OxidbError::SqlParsing(e.to_string()))?,
                    )
                } else {
                    ColumnType::Numeric
                };
                (dt, None, true)
            }
            "DATE" => (ColumnType::Date, None, true),
            "TIME" => (ColumnType::Time, None, true),
            "DATETIME" => (ColumnType::Timestamp, None, true),
            "TIMESTAMP" => {
                let tz = if self.eat_kw("WITH") {
                    self.expect_kw("TIME")?;
                    self.expect_kw("ZONE")?;
                    true
                } else if self.eat_kw("WITHOUT") {
                    self.expect_kw("TIME")?;
                    self.expect_kw("ZONE")?;
                    false
                } else {
                    false
                };
                (if tz { ColumnType::TimestampTz } else { ColumnType::Timestamp }, None, true)
            }
            "TIMESTAMPTZ" => (ColumnType::TimestampTz, None, true),
            "INTERVAL" => (ColumnType::Interval, None, true),
            "UUID" => (ColumnType::Uuid, None, true),
            "JSON" => (ColumnType::Json, None, true),
            "JSONB" => (ColumnType::Jsonb, None, true),
            other => {
                return Err(OxidbError::SqlParsing(format!("Unsupported column type '{other}'")))
            }
        };
        Ok((dt, seq, nullable))
    }

    fn read_byte(&mut self) -> Result<u8, OxidbError> {
        let Some(Tok::Int(v)) = self.tokens.get(self.pos).map(|l| &l.tok) else {
            return Err(OxidbError::SqlParsing("Expected integer precision/scale".into()));
        };
        self.pos += 1;
        u8::try_from(*v).map_err(|_| OxidbError::SqlParsing("Precision/scale out of range".into()))
    }

    pub(super) fn capture_paren_expr(&mut self) -> Result<String, OxidbError> {
        self.expect_tok(&Tok::LParen, "'('")?;
        let mut depth = 1usize;
        let mut parts = Vec::new();
        while depth > 0 {
            let lex = self
                .tokens
                .get(self.pos)
                .ok_or_else(|| OxidbError::SqlParsing("Unclosed '(' in constraint".into()))?;
            self.pos += 1;
            match &lex.tok {
                Tok::LParen => {
                    depth += 1;
                    parts.push("(".into());
                }
                Tok::RParen => {
                    depth -= 1;
                    if depth > 0 {
                        parts.push(")".into());
                    }
                }
                other => parts.push(tok_to_sql(other)),
            }
        }
        Ok(parts.join(" "))
    }

    pub(super) fn capture_default_expr(&mut self) -> Result<String, OxidbError> {
        let mut parts = Vec::new();
        let mut depth = 0usize;
        while let Some(lex) = self.peek() {
            if depth == 0
                && (matches!(lex.tok, Tok::Comma | Tok::RParen | Tok::Semicolon)
                    || matches!(
                        lex.upper.as_str(),
                        "NOT"
                            | "PRIMARY"
                            | "UNIQUE"
                            | "CHECK"
                            | "REFERENCES"
                            | "GENERATED"
                            | "CONSTRAINT"
                    ) && matches!(lex.tok, Tok::Word(_)))
            {
                break;
            }
            match &lex.tok {
                Tok::LParen => depth += 1,
                Tok::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            parts.push(tok_to_sql(&lex.tok));
            self.pos += 1;
        }
        if parts.is_empty() {
            return Err(OxidbError::SqlParsing("Expected expression after DEFAULT".into()));
        }
        Ok(parts.join(" "))
    }
}

pub(crate) fn tok_to_sql(tok: &Tok) -> String {
    match tok {
        Tok::Word(s) => s.clone(),
        Tok::QuotedIdent(s) => format!("\"{}\"", s.replace('"', "\"\"")),
        Tok::Str(s) => format!("'{}'", s.replace('\'', "''")),
        Tok::Int(i) => i.to_string(),
        Tok::Num(n) => n.clone(),
        Tok::QuestionParam => "?".into(),
        Tok::DollarParam(n) => format!("${n}"),
        Tok::LParen => "(".into(),
        Tok::RParen => ")".into(),
        Tok::Comma => ",".into(),
        Tok::Dot => ".".into(),
        Tok::Semicolon => ";".into(),
        Tok::Star => "*".into(),
        Tok::Plus => "+".into(),
        Tok::Minus => "-".into(),
        Tok::Slash => "/".into(),
        Tok::Percent => "%".into(),
        Tok::Eq => "=".into(),
        Tok::NotEq => "<>".into(),
        Tok::NullSafeEq => "<=>".into(),
        Tok::Lt => "<".into(),
        Tok::Le => "<=".into(),
        Tok::Gt => ">".into(),
        Tok::Ge => ">=".into(),
        Tok::Concat => "||".into(),
        Tok::DoubleColon => "::".into(),
        Tok::Arrow => "->".into(),
        Tok::ArrowText => "->>".into(),
        Tok::JsonContains => "@>".into(),
        Tok::RegexMatch => "~".into(),
        Tok::RegexNotMatch => "!~".into(),
        Tok::RegexIMatch => "~*".into(),
        Tok::RegexNotIMatch => "!~*".into(),
    }
}
