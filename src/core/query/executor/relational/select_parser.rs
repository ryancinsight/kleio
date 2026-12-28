//! Parser for `WITH [RECURSIVE]`, `SELECT`, `JOIN`, `GROUP BY`, `HAVING`,
//! set operations (`UNION`/`INTERSECT`/`EXCEPT`), `ORDER BY`, `LIMIT`/`OFFSET`.

use super::ast::{
    CteDef, ExtQuery, JoinKind, JoinSpec, NullsOrder, OrderItem, QueryBody, ScalarExpr, SelectItem,
    SelectStmt, SetOpKind, SourceKind, TableSource,
};
use super::expr_parser::Cursor;
use super::lexer::Tok;
use crate::core::common::OxidbError;

const RESERVED_ALIAS_KWS: &[&str] = &[
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "JOIN",
    "ON",
    "NATURAL",
    "OUTER",
    "INTO",
    "SET",
    "VALUES",
    "RETURNING",
    "WINDOW",
];

impl<'a> Cursor<'a> {
    pub(crate) fn parse_query(&mut self) -> Result<ExtQuery, OxidbError> {
        let mut ctes = Vec::new();
        let mut recursive = false;
        if self.eat_kw("WITH") {
            recursive = self.eat_kw("RECURSIVE");
            loop {
                let name = self.expect_ident()?;
                let mut column_aliases = Vec::new();
                if self.eat_tok(&Tok::LParen) {
                    loop {
                        column_aliases.push(self.expect_ident()?);
                        if !self.eat_tok(&Tok::Comma) {
                            break;
                        }
                    }
                    self.expect_tok(&Tok::RParen, "')'")?;
                }
                self.expect_kw("AS")?;
                self.expect_tok(&Tok::LParen, "'('")?;
                let inner = self.parse_query()?;
                self.expect_tok(&Tok::RParen, "')'")?;
                ctes.push(CteDef { name, column_aliases, query: Box::new(inner) });
                if !self.eat_tok(&Tok::Comma) {
                    break;
                }
            }
        }
        let body = self.parse_set_op_union()?;
        let order_by = self.parse_optional_order_by()?;
        let (limit, offset) = self.parse_optional_limit_offset()?;
        Ok(ExtQuery { ctes, recursive, body, order_by, limit, offset })
    }

    fn parse_set_op_union(&mut self) -> Result<QueryBody, OxidbError> {
        let mut left = self.parse_set_op_intersect()?;
        loop {
            let kind = if self.eat_kw("UNION") {
                if self.eat_kw("ALL") {
                    SetOpKind::UnionAll
                } else {
                    let _ = self.eat_kw("DISTINCT");
                    SetOpKind::Union
                }
            } else if self.eat_kw("EXCEPT") {
                if self.eat_kw("ALL") {
                    SetOpKind::ExceptAll
                } else {
                    let _ = self.eat_kw("DISTINCT");
                    SetOpKind::Except
                }
            } else {
                break;
            };
            let right = self.parse_set_op_intersect()?;
            left = QueryBody::SetOp { kind, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_set_op_intersect(&mut self) -> Result<QueryBody, OxidbError> {
        let mut left = self.parse_select_term()?;
        while self.eat_kw("INTERSECT") {
            let kind = if self.eat_kw("ALL") {
                SetOpKind::IntersectAll
            } else {
                let _ = self.eat_kw("DISTINCT");
                SetOpKind::Intersect
            };
            let right = self.parse_select_term()?;
            left = QueryBody::SetOp { kind, left: Box::new(left), right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_select_term(&mut self) -> Result<QueryBody, OxidbError> {
        if self.eat_tok(&Tok::LParen) {
            let inner = self.parse_query()?;
            self.expect_tok(&Tok::RParen, "')'")?;
            if inner.ctes.is_empty()
                && inner.order_by.is_empty()
                && inner.limit.is_none()
                && inner.offset.is_none()
            {
                return Ok(inner.body);
            }
            return Ok(QueryBody::Select(Box::new(SelectStmt {
                distinct: false,
                items: vec![SelectItem::Wildcard],
                from: Some(TableSource {
                    kind: SourceKind::Subquery(Box::new(inner)),
                    alias: None,
                }),
                joins: Vec::new(),
                where_clause: None,
                group_by: Vec::new(),
                having: None,
                order_by: Vec::new(),
                limit: None,
                offset: None,
            })));
        }
        Ok(QueryBody::Select(Box::new(self.parse_select_stmt()?)))
    }

    fn parse_select_stmt(&mut self) -> Result<SelectStmt, OxidbError> {
        self.expect_kw("SELECT")?;
        let distinct = if self.eat_kw("DISTINCT") {
            true
        } else {
            let _ = self.eat_kw("ALL");
            false
        };
        let items = self.parse_select_items()?;
        let (from, joins) = if self.eat_kw("FROM") {
            let first = self.parse_table_source()?;
            let mut joins = Vec::new();
            while let Some(join) = self.parse_optional_join()? {
                joins.push(join);
            }
            (Some(first), joins)
        } else {
            (None, Vec::new())
        };
        let where_clause = if self.eat_kw("WHERE") { Some(self.parse_expr()?) } else { None };
        let mut group_by = Vec::new();
        if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                group_by.push(self.parse_expr()?);
                if !self.eat_tok(&Tok::Comma) {
                    break;
                }
            }
        }
        let having = if self.eat_kw("HAVING") { Some(self.parse_expr()?) } else { None };
        // Keep trailing ORDER BY / LIMIT / OFFSET on outer ExtQuery when part of a compound query.
        Ok(SelectStmt {
            distinct,
            items,
            from,
            joins,
            where_clause,
            group_by,
            having,
            order_by: Vec::new(),
            limit: None,
            offset: None,
        })
    }

    fn parse_select_items(&mut self) -> Result<Vec<SelectItem>, OxidbError> {
        let mut items = Vec::new();
        loop {
            if self.eat_tok(&Tok::Star) {
                items.push(SelectItem::Wildcard);
            } else if matches!(
                self.peek().map(|l| &l.tok),
                Some(Tok::Word(_) | Tok::QuotedIdent(_))
            ) && matches!(self.peek_at(1).map(|l| &l.tok), Some(Tok::Dot))
                && matches!(self.peek_at(2).map(|l| &l.tok), Some(Tok::Star))
            {
                let table = self.expect_ident()?;
                self.pos += 2; // consume `.` and `*`
                items.push(SelectItem::QualifiedWildcard(table));
            } else {
                let expr = self.parse_expr()?;
                let alias = self.parse_optional_alias(true)?;
                items.push(SelectItem::Expr { expr, alias });
            }
            if !self.eat_tok(&Tok::Comma) {
                break;
            }
        }
        if items.is_empty() {
            return Err(OxidbError::SqlParsing("SELECT list cannot be empty".into()));
        }
        Ok(items)
    }

    fn parse_table_source(&mut self) -> Result<TableSource, OxidbError> {
        let kind = if self.eat_tok(&Tok::LParen) {
            let sub = self.parse_query()?;
            self.expect_tok(&Tok::RParen, "')'")?;
            SourceKind::Subquery(Box::new(sub))
        } else {
            let first = self.expect_ident()?;
            let name = if self.eat_tok(&Tok::Dot) {
                format!("{first}.{}", self.expect_ident()?)
            } else {
                first
            };
            SourceKind::Table(name)
        };
        let alias = self.parse_optional_alias(false)?;
        Ok(TableSource { kind, alias })
    }

    fn parse_optional_alias(
        &mut self,
        allow_expr_alias: bool,
    ) -> Result<Option<String>, OxidbError> {
        if self.eat_kw("AS") {
            return Ok(Some(self.expect_ident()?));
        }
        let Some(next) = self.peek() else {
            return Ok(None);
        };
        match &next.tok {
            Tok::QuotedIdent(s) => {
                let alias = s.clone();
                self.pos += 1;
                Ok(Some(alias))
            }
            Tok::Word(s) => {
                let up = next.upper.as_str();
                if RESERVED_ALIAS_KWS.contains(&up)
                    || (allow_expr_alias
                        && matches!(up, "AND" | "OR" | "NOT" | "END" | "THEN" | "ELSE"))
                {
                    Ok(None)
                } else {
                    let alias = s.clone();
                    self.pos += 1;
                    Ok(Some(alias))
                }
            }
            _ => Ok(None),
        }
    }

    fn parse_optional_join(&mut self) -> Result<Option<JoinSpec>, OxidbError> {
        let kind = if self.eat_tok(&Tok::Comma) {
            let source = self.parse_table_source()?;
            return Ok(Some(JoinSpec { kind: JoinKind::Cross, source, on: None }));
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
        } else {
            return Ok(None);
        };
        let source = self.parse_table_source()?;
        let on = if kind == JoinKind::Cross {
            if self.is_kw("ON") {
                return Err(OxidbError::SqlParsing("CROSS JOIN cannot have an ON clause".into()));
            }
            None
        } else {
            self.expect_kw("ON")?;
            Some(self.parse_expr()?)
        };
        Ok(Some(JoinSpec { kind, source, on }))
    }

    pub(super) fn parse_optional_order_by(&mut self) -> Result<Vec<OrderItem>, OxidbError> {
        let mut items = Vec::new();
        if !self.eat_kw("ORDER") {
            return Ok(items);
        }
        self.expect_kw("BY")?;
        loop {
            let expr = self.parse_expr()?;
            let descending = if self.eat_kw("DESC") {
                true
            } else {
                let _ = self.eat_kw("ASC");
                false
            };
            let nulls = if self.eat_kw("NULLS") {
                if self.eat_kw("FIRST") {
                    Some(NullsOrder::First)
                } else if self.eat_kw("LAST") {
                    Some(NullsOrder::Last)
                } else {
                    return Err(OxidbError::SqlParsing(
                        "Expected FIRST or LAST after NULLS".into(),
                    ));
                }
            } else {
                None
            };
            items.push(OrderItem { expr, descending, nulls });
            if !self.eat_tok(&Tok::Comma) {
                break;
            }
        }
        Ok(items)
    }

    fn parse_optional_limit_offset(
        &mut self,
    ) -> Result<(Option<ScalarExpr>, Option<ScalarExpr>), OxidbError> {
        let mut limit = None;
        let mut offset = None;
        for _ in 0..2 {
            if limit.is_none() && self.eat_kw("LIMIT") {
                if !self.eat_kw("ALL") {
                    limit = Some(self.parse_expr()?);
                }
            } else if offset.is_none() && self.eat_kw("OFFSET") {
                offset = Some(self.parse_expr()?);
                let _ = self.eat_kw("ROWS") || self.eat_kw("ROW");
            } else {
                break;
            }
        }
        Ok((limit, offset))
    }
}

/// Detect whether `sql` is a `SELECT` or `WITH` query requiring the extended relational engine.
pub(super) fn should_route_to_relational(tokens: &[super::lexer::Lexeme]) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    if first.is_kw("WITH") {
        return true;
    }
    if !first.is_kw("SELECT") {
        return false;
    }
    // Check for any feature outside the narrow single-table SELECT path.
    let mut saw_from = false;
    let mut saw_star_in_select = false;
    let mut select_items_count = 0usize;
    let mut paren_depth = 0usize;
    for (idx, lex) in tokens.iter().enumerate() {
        match lex.tok {
            Tok::LParen => {
                paren_depth += 1;
                if let Some(prev) = tokens.get(idx.wrapping_sub(1)) {
                    if prev.is_kw("COUNT")
                        || prev.is_kw("SUM")
                        || prev.is_kw("AVG")
                        || prev.is_kw("MIN")
                        || prev.is_kw("MAX")
                        || prev.is_kw("COALESCE")
                        || prev.is_kw("NULLIF")
                        || prev.is_kw("CAST")
                        || matches!(prev.tok, Tok::Word(_))
                            && !matches!(
                                prev.upper.as_str(),
                                "AND" | "OR" | "NOT" | "IN" | "WHERE" | "ON" | "AS"
                            )
                    {
                        return true;
                    }
                }
            }
            Tok::RParen => paren_depth = paren_depth.saturating_sub(1),
            Tok::Concat | Tok::DoubleColon | Tok::Plus | Tok::Minus | Tok::Slash | Tok::Percent => {
                if paren_depth == 0 || !saw_from {
                    return true;
                }
            }
            Tok::Star => {
                if !saw_from {
                    saw_star_in_select = true;
                } else {
                    return true;
                }
            }
            Tok::Dot => return true,
            Tok::DollarParam(_) => return true,
            Tok::Comma if !saw_from && paren_depth == 0 => select_items_count += 1,
            Tok::Comma if saw_from && paren_depth == 0 => return true,
            _ => {}
        }
        if lex.is_kw("FROM") && paren_depth == 0 {
            saw_from = true;
            // Check for table alias: `FROM t alias` or `FROM t AS alias`
            if let Some(after_tbl) = tokens.get(idx + 2) {
                if after_tbl.is_kw("AS")
                    || (matches!(after_tbl.tok, Tok::Word(_) | Tok::QuotedIdent(_))
                        && !matches!(
                            after_tbl.upper.as_str(),
                            "WHERE"
                                | "GROUP"
                                | "HAVING"
                                | "ORDER"
                                | "LIMIT"
                                | "OFFSET"
                                | "UNION"
                                | "INTERSECT"
                                | "EXCEPT"
                                | "INNER"
                                | "LEFT"
                                | "RIGHT"
                                | "FULL"
                                | "CROSS"
                                | "JOIN"
                        ))
                {
                    return true;
                }
            }
            continue;
        }
        if lex.is_kw("DISTINCT")
            || lex.is_kw("JOIN")
            || lex.is_kw("GROUP")
            || lex.is_kw("HAVING")
            || lex.is_kw("ORDER")
            || lex.is_kw("LIMIT")
            || lex.is_kw("OFFSET")
            || lex.is_kw("UNION")
            || lex.is_kw("INTERSECT")
            || lex.is_kw("EXCEPT")
            || lex.is_kw("CASE")
            || lex.is_kw("CAST")
            || lex.is_kw("AS") && !saw_from
        {
            return true;
        }
        if (lex.is_kw("TRUE") || lex.is_kw("FALSE")) && lex.upper == "IS" {
            return true;
        }
    }
    if !saw_from {
        return true;
    }
    if saw_star_in_select && select_items_count > 0 {
        return true;
    }
    // Check `IS [NOT] TRUE/FALSE` and `SELECT col alias`
    for win in tokens.windows(2) {
        if win[0].is_kw("IS") && (win[1].is_kw("TRUE") || win[1].is_kw("FALSE")) {
            return true;
        }
    }
    for win in tokens.windows(3) {
        if win[0].is_kw("IS")
            && win[1].is_kw("NOT")
            && (win[2].is_kw("TRUE") || win[2].is_kw("FALSE"))
        {
            return true;
        }
    }
    false
}
