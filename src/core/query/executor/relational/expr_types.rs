//! Function-call and `CAST` type parsing helpers for `expr_parser`.

use super::ast::{AggKind, CastType, ScalarExpr};
use super::expr_parser::Cursor;
use super::lexer::Tok;
use crate::core::common::OxidbError;

impl<'a> Cursor<'a> {
    pub(super) fn parse_call(&mut self, upper: &str, raw: &str) -> Result<ScalarExpr, OxidbError> {
        if let Some(kind) = match upper {
            "COUNT" => Some(AggKind::Count),
            "SUM" => Some(AggKind::Sum),
            "AVG" => Some(AggKind::Avg),
            "MIN" => Some(AggKind::Min),
            "MAX" => Some(AggKind::Max),
            _ => None,
        } {
            if kind == AggKind::Count && self.eat_tok(&Tok::Star) {
                self.expect_tok(&Tok::RParen, "')'")?;
                return Ok(ScalarExpr::Aggregate { kind, distinct: false, arg: None });
            }
            let distinct = self.eat_kw("DISTINCT");
            let arg = self.parse_expr()?;
            self.expect_tok(&Tok::RParen, "')'")?;
            return Ok(ScalarExpr::Aggregate { kind, distinct, arg: Some(Box::new(arg)) });
        }
        if upper == "POSITION" {
            let needle = self.parse_concat(0)?;
            let hay = if self.eat_kw("IN") {
                self.parse_concat(0)?
            } else {
                self.expect_tok(&Tok::Comma, "IN or ','")?;
                self.parse_expr()?
            };
            self.expect_tok(&Tok::RParen, "')'")?;
            return Ok(ScalarExpr::Func { name: "POSITION".into(), args: vec![needle, hay] });
        }
        let mut args = Vec::new();
        if !self.eat_tok(&Tok::RParen) {
            loop {
                args.push(self.parse_expr()?);
                if !self.eat_tok(&Tok::Comma) {
                    break;
                }
            }
            self.expect_tok(&Tok::RParen, "')'")?;
        }
        match upper {
            "COALESCE" => Ok(ScalarExpr::Coalesce(args)),
            "NULLIF" => {
                if args.len() != 2 {
                    return Err(OxidbError::SqlParsing(
                        "NULLIF requires exactly 2 arguments".into(),
                    ));
                }
                let mut iter = args.into_iter();
                let a = iter.next().ok_or_else(|| OxidbError::SqlParsing("missing arg".into()))?;
                let b = iter.next().ok_or_else(|| OxidbError::SqlParsing("missing arg".into()))?;
                Ok(ScalarExpr::NullIf(Box::new(a), Box::new(b)))
            }
            _ => Ok(ScalarExpr::Func { name: raw.to_ascii_uppercase(), args }),
        }
    }

    pub(super) fn parse_cast_type(&mut self) -> Result<CastType, OxidbError> {
        let name = self.expect_ident()?.to_ascii_uppercase();
        match name.as_str() {
            "INT" | "INTEGER" | "BIGINT" | "SMALLINT" => Ok(CastType::Integer),
            "FLOAT" | "REAL" | "FLOAT4" | "FLOAT8" => Ok(CastType::Float),
            "DOUBLE" => {
                let _ = self.eat_kw("PRECISION");
                Ok(CastType::Float)
            }
            "DECIMAL" | "NUMERIC" => {
                if self.eat_tok(&Tok::LParen) {
                    let p = self.parse_small_num("precision")?;
                    let s = if self.eat_tok(&Tok::Comma) {
                        Some(self.parse_small_num("scale")?)
                    } else {
                        Some(0)
                    };
                    self.expect_tok(&Tok::RParen, "')'")?;
                    Ok(CastType::Decimal { precision: Some(p), scale: s })
                } else {
                    Ok(CastType::Decimal { precision: None, scale: None })
                }
            }
            "TEXT" | "CHAR" | "BPCHAR" => Ok(CastType::Text),
            "VARCHAR" | "CHARACTER" => {
                if name == "CHARACTER" {
                    let _ = self.eat_kw("VARYING");
                }
                let len = if self.eat_tok(&Tok::LParen) {
                    let n = match self.bump().map(|l| &l.tok) {
                        Some(Tok::Int(v)) if *v >= 0 && *v <= i64::from(u32::MAX) => *v as u32,
                        _ => return Err(OxidbError::SqlParsing("Invalid VARCHAR length".into())),
                    };
                    self.expect_tok(&Tok::RParen, "')'")?;
                    Some(n)
                } else {
                    None
                };
                Ok(CastType::Varchar(len))
            }
            "BOOL" | "BOOLEAN" => Ok(CastType::Boolean),
            "BYTEA" | "BLOB" => Ok(CastType::Blob),
            "DATE" => Ok(CastType::Date),
            "TIME" => Ok(CastType::Time),
            "DATETIME" => Ok(CastType::Timestamp),
            "TIMESTAMP" => {
                if self.eat_kw("WITH") {
                    self.expect_kw("TIME")?;
                    self.expect_kw("ZONE")?;
                    Ok(CastType::TimestampTz)
                } else if self.eat_kw("WITHOUT") {
                    self.expect_kw("TIME")?;
                    self.expect_kw("ZONE")?;
                    Ok(CastType::Timestamp)
                } else {
                    Ok(CastType::Timestamp)
                }
            }
            "TIMESTAMPTZ" => Ok(CastType::TimestampTz),
            "INTERVAL" => Ok(CastType::Interval),
            "UUID" => Ok(CastType::Uuid),
            "JSON" | "JSONB" => Ok(CastType::Json),
            other => Err(OxidbError::SqlParsing(format!("Unsupported CAST type '{other}'"))),
        }
    }

    fn parse_small_num(&mut self, label: &str) -> Result<u8, OxidbError> {
        match self.bump().map(|l| &l.tok) {
            Some(Tok::Int(v)) if (0..=38).contains(v) => Ok(*v as u8),
            _ => Err(OxidbError::SqlParsing(format!("Invalid DECIMAL {label}"))),
        }
    }
}
