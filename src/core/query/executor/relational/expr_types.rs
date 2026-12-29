//! Function-call and `CAST` type parsing helpers for `expr_parser`.

use super::ast::{AggKind, CastType, ScalarExpr, WindowFunc, WindowSpec};
use super::expr_parser::Cursor;
use super::lexer::Tok;
use crate::core::common::OxidbError;

impl<'a> Cursor<'a> {
    pub(super) fn parse_call(&mut self, upper: &str, raw: &str) -> Result<ScalarExpr, OxidbError> {
        if upper == "EXTRACT" {
            let field = self.expect_ident()?;
            self.expect_kw("FROM")?;
            let expr = self.parse_expr()?;
            self.expect_tok(&Tok::RParen, "')'")?;
            return Ok(ScalarExpr::Func {
                name: "EXTRACT".into(),
                args: vec![ScalarExpr::Str(field), expr],
            });
        }
        if matches!(
            upper,
            "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "LAG" | "LEAD" | "FIRST_VALUE" | "LAST_VALUE"
        ) {
            let func = self.parse_window_func(upper)?;
            let over = self.parse_over_clause()?;
            return Ok(ScalarExpr::Window { func: Box::new(func), over });
        }
        if let Some(kind) = match upper {
            "ARRAY_AGG" => Some(AggKind::ArrayAgg),
            "COUNT" => Some(AggKind::Count),
            "SUM" => Some(AggKind::Sum),
            "AVG" => Some(AggKind::Avg),
            "MIN" => Some(AggKind::Min),
            "MAX" => Some(AggKind::Max),
            "STRING_AGG" | "GROUP_CONCAT" => Some(AggKind::StringAgg),
            _ => None,
        } {
            let (distinct, arg, delim) = if kind == AggKind::Count && self.eat_tok(&Tok::Star) {
                self.expect_tok(&Tok::RParen, "')'")?;
                (false, None, None)
            } else {
                let distinct = self.eat_kw("DISTINCT");
                let arg = self.parse_expr()?;
                let delim = if kind == AggKind::StringAgg && self.eat_tok(&Tok::Comma) {
                    Some(Box::new(self.parse_expr()?))
                } else if kind == AggKind::StringAgg {
                    Some(Box::new(ScalarExpr::Str(",".into())))
                } else {
                    None
                };
                self.expect_tok(&Tok::RParen, "')'")?;
                (distinct, Some(Box::new(arg)), delim)
            };
            let filter = if self.eat_kw("FILTER") {
                self.expect_tok(&Tok::LParen, "'('")?;
                self.expect_kw("WHERE")?;
                let cond = self.parse_expr()?;
                self.expect_tok(&Tok::RParen, "')'")?;
                Some(Box::new(cond))
            } else {
                None
            };
            if self.is_kw("OVER") {
                let over = self.parse_over_clause()?;
                return Ok(ScalarExpr::Window {
                    func: Box::new(WindowFunc::Agg { kind, distinct, arg, delim, filter }),
                    over,
                });
            }
            return Ok(ScalarExpr::Aggregate { kind, distinct, arg, delim, filter });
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
            _ => {
                if let Some(lookup) = self.lookup {
                    if let Some(bytes) = lookup(&super::routine::key(upper))? {
                        let definition = super::routine::compile(&bytes)?;
                        if definition.arity() != args.len() {
                            return Err(OxidbError::SqlParsing(format!(
                                "Wrong argument count for {raw}"
                            )));
                        }
                        return Ok(ScalarExpr::Routine { definition: Box::new(definition), args });
                    }
                }
                Ok(ScalarExpr::Func { name: raw.to_ascii_uppercase(), args })
            }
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

    fn parse_window_func(&mut self, upper: &str) -> Result<WindowFunc, OxidbError> {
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
            "ROW_NUMBER" => Ok(WindowFunc::RowNumber),
            "RANK" => Ok(WindowFunc::Rank),
            "DENSE_RANK" => Ok(WindowFunc::DenseRank),
            "FIRST_VALUE" => {
                let expr = args.into_iter().next().ok_or_else(|| {
                    OxidbError::SqlParsing("FIRST_VALUE requires 1 argument".into())
                })?;
                Ok(WindowFunc::FirstValue(Box::new(expr)))
            }
            "LAST_VALUE" => {
                let expr = args.into_iter().next().ok_or_else(|| {
                    OxidbError::SqlParsing("LAST_VALUE requires 1 argument".into())
                })?;
                Ok(WindowFunc::LastValue(Box::new(expr)))
            }
            "LAG" | "LEAD" => {
                let mut iter = args.into_iter();
                let expr = iter.next().ok_or_else(|| {
                    OxidbError::SqlParsing(format!("{upper} requires at least 1 argument"))
                })?;
                let offset = match iter.next() {
                    None => 1usize,
                    Some(ScalarExpr::Int(n)) if n >= 0 => n as usize,
                    _ => {
                        return Err(OxidbError::SqlParsing(format!(
                            "{upper} offset must be a non-negative integer"
                        )));
                    }
                };
                let default = iter.next().map(Box::new);
                if upper == "LAG" {
                    Ok(WindowFunc::Lag { expr: Box::new(expr), offset, default })
                } else {
                    Ok(WindowFunc::Lead { expr: Box::new(expr), offset, default })
                }
            }
            _ => Err(OxidbError::SqlParsing(format!("Unknown window function '{upper}'"))),
        }
    }

    fn parse_over_clause(&mut self) -> Result<WindowSpec, OxidbError> {
        self.expect_kw("OVER")?;
        self.expect_tok(&Tok::LParen, "'('")?;
        let mut partition_by = Vec::new();
        if self.eat_kw("PARTITION") {
            self.expect_kw("BY")?;
            loop {
                partition_by.push(self.parse_expr()?);
                if !self.eat_tok(&Tok::Comma) {
                    break;
                }
            }
        }
        let order_by = self.parse_optional_order_by()?;
        let frame = self.parse_frame(&order_by)?;
        self.expect_tok(&Tok::RParen, "')'")?;
        Ok(WindowSpec { partition_by: partition_by.into_boxed_slice(), order_by, frame })
    }

    fn parse_small_num(&mut self, label: &str) -> Result<u8, OxidbError> {
        match self.bump().map(|l| &l.tok) {
            Some(Tok::Int(v)) if (0..=38).contains(v) => Ok(*v as u8),
            _ => Err(OxidbError::SqlParsing(format!("Invalid DECIMAL {label}"))),
        }
    }
}
