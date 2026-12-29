//! Parser for extended DML statements (`INSERT ... SELECT`, `ON CONFLICT`,
//! `ON DUPLICATE KEY UPDATE`, `RETURNING`, `TRUNCATE`, general `UPDATE`/`DELETE`).

use super::super::relational::ast::{ExtQuery, ScalarExpr};
use super::super::relational::expr_parser::Cursor;
use super::super::relational::lexer::{Lexeme, Tok};
use crate::core::common::OxidbError;

#[derive(Debug)]
pub(super) enum DmlStmt {
    Insert(InsertStmt),
    Update(UpdateStmt),
    Delete(DeleteStmt),
    Truncate { table: String, restart_identity: bool },
}

#[derive(Debug)]
pub(super) struct InsertStmt {
    pub(super) table: String,
    pub(super) columns: Option<Vec<String>>,
    pub(super) overriding_system: bool,
    pub(super) source: InsertSource,
    pub(super) conflict: Option<ConflictAction>,
    pub(super) returning: Vec<ReturningItem>,
}

#[derive(Debug)]
pub(super) enum InsertSource {
    Values(Vec<Vec<ValueSlot>>),
    Select(Box<ExtQuery>),
}

#[derive(Debug)]
pub(super) enum ValueSlot {
    Default,
    Expr(ScalarExpr),
}

#[derive(Debug)]
pub(super) enum ConflictAction {
    DoNothing {
        target_cols: Vec<String>,
    },
    DoUpdate {
        target_cols: Vec<String>,
        assignments: Vec<(String, ScalarExpr)>,
        where_clause: Option<ScalarExpr>,
        is_mysql_dup_key: bool,
    },
}

#[derive(Debug)]
pub(super) struct UpdateStmt {
    pub(super) table: String,
    pub(super) alias: Option<String>,
    pub(super) assignments: Vec<(String, ScalarExpr)>,
    pub(super) where_clause: Option<ScalarExpr>,
    pub(super) returning: Vec<ReturningItem>,
}

#[derive(Debug)]
pub(super) struct DeleteStmt {
    pub(super) table: String,
    pub(super) alias: Option<String>,
    pub(super) where_clause: Option<ScalarExpr>,
    pub(super) returning: Vec<ReturningItem>,
}

#[derive(Debug)]
pub(super) enum ReturningItem {
    Wildcard,
    Expr { expr: ScalarExpr, alias: Option<String> },
}

pub(super) fn has_extended_dml_features(tokens: &[Lexeme]) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    if first.is_kw("TRUNCATE") {
        return true;
    }
    if !(first.is_kw("INSERT") || first.is_kw("UPDATE") || first.is_kw("DELETE")) {
        return false;
    }
    tokens.iter().any(|l| {
        l.is_kw("RETURNING")
            || l.is_kw("CONFLICT")
            || l.is_kw("DUPLICATE")
            || (first.is_kw("INSERT") && (l.is_kw("SELECT") || l.is_kw("WITH")))
            || matches!(l.tok, Tok::DollarParam(_))
    })
}

pub(super) fn parse_dml(tokens: &[Lexeme]) -> Result<Option<DmlStmt>, OxidbError> {
    if tokens.is_empty() {
        return Ok(None);
    }
    let mut cursor = Cursor::new(tokens);
    let stmt = if cursor.eat_kw("TRUNCATE") {
        let _ = cursor.eat_kw("TABLE");
        let table = cursor.relation_name()?;
        let restart_identity = if cursor.eat_kw("RESTART") {
            cursor.expect_kw("IDENTITY")?;
            true
        } else {
            if cursor.eat_kw("CONTINUE") {
                cursor.expect_kw("IDENTITY")?;
            }
            false
        };
        DmlStmt::Truncate { table, restart_identity }
    } else if cursor.eat_kw("INSERT") {
        DmlStmt::Insert(parse_insert(&mut cursor)?)
    } else if cursor.eat_kw("UPDATE") {
        DmlStmt::Update(parse_update(&mut cursor)?)
    } else if cursor.eat_kw("DELETE") {
        DmlStmt::Delete(parse_delete(&mut cursor)?)
    } else {
        return Ok(None);
    };
    cursor.finish()?;
    Ok(Some(stmt))
}

fn parse_insert(cursor: &mut Cursor<'_>) -> Result<InsertStmt, OxidbError> {
    cursor.expect_kw("INTO")?;
    let table = cursor.relation_name()?;
    let mut columns = if !cursor.is_kw("VALUES")
        && !cursor.is_kw("SELECT")
        && !cursor.is_kw("WITH")
        && cursor.eat_tok(&Tok::LParen)
    {
        let mut cols = Vec::new();
        loop {
            cols.push(cursor.expect_ident()?);
            if !cursor.eat_tok(&Tok::Comma) {
                break;
            }
        }
        cursor.expect_tok(&Tok::RParen, "')'")?;
        Some(cols)
    } else {
        None
    };
    let overriding_system = if cursor.eat_kw("OVERRIDING") {
        cursor.expect_kw("SYSTEM")?;
        cursor.expect_kw("VALUE")?;
        true
    } else {
        false
    };
    let source = if cursor.eat_kw("DEFAULT") {
        cursor.expect_kw("VALUES")?;
        if columns.replace(Vec::new()).is_some() {
            return Err(OxidbError::SqlParsing("Unexpected DEFAULT VALUES column list".into()));
        }
        InsertSource::Values(vec![Vec::new()])
    } else if cursor.eat_kw("VALUES") {
        let mut rows = Vec::new();
        loop {
            cursor.expect_tok(&Tok::LParen, "'('")?;
            let mut row = Vec::new();
            loop {
                if cursor.eat_kw("DEFAULT") {
                    row.push(ValueSlot::Default);
                } else {
                    row.push(ValueSlot::Expr(cursor.parse_expr()?));
                }
                if !cursor.eat_tok(&Tok::Comma) {
                    break;
                }
            }
            cursor.expect_tok(&Tok::RParen, "')'")?;
            rows.push(row);
            if !cursor.eat_tok(&Tok::Comma) {
                break;
            }
        }
        InsertSource::Values(rows)
    } else if cursor.is_kw("SELECT") || cursor.is_kw("WITH") {
        let query = cursor.parse_query()?;
        InsertSource::Select(Box::new(query))
    } else {
        return Err(OxidbError::SqlParsing("Expected VALUES or SELECT in INSERT".into()));
    };
    let conflict = parse_optional_conflict(cursor)?;
    let returning = parse_optional_returning(cursor)?;
    Ok(InsertStmt { table, columns, overriding_system, source, conflict, returning })
}

fn parse_optional_conflict(cursor: &mut Cursor<'_>) -> Result<Option<ConflictAction>, OxidbError> {
    if !cursor.eat_kw("ON") {
        return Ok(None);
    }
    if cursor.eat_kw("DUPLICATE") {
        cursor.expect_kw("KEY")?;
        cursor.expect_kw("UPDATE")?;
        let assignments = parse_assignments(cursor)?;
        return Ok(Some(ConflictAction::DoUpdate {
            target_cols: Vec::new(),
            assignments,
            where_clause: None,
            is_mysql_dup_key: true,
        }));
    }
    cursor.expect_kw("CONFLICT")?;
    let mut target_cols = Vec::new();
    if cursor.eat_tok(&Tok::LParen) {
        loop {
            target_cols.push(cursor.expect_ident()?);
            if !cursor.eat_tok(&Tok::Comma) {
                break;
            }
        }
        cursor.expect_tok(&Tok::RParen, "')'")?;
    }
    cursor.expect_kw("DO")?;
    if cursor.eat_kw("NOTHING") {
        Ok(Some(ConflictAction::DoNothing { target_cols }))
    } else if cursor.eat_kw("UPDATE") {
        cursor.expect_kw("SET")?;
        let assignments = parse_assignments(cursor)?;
        let where_clause = if cursor.eat_kw("WHERE") { Some(cursor.parse_expr()?) } else { None };
        Ok(Some(ConflictAction::DoUpdate {
            target_cols,
            assignments,
            where_clause,
            is_mysql_dup_key: false,
        }))
    } else {
        Err(OxidbError::SqlParsing("Expected NOTHING or UPDATE after ON CONFLICT DO".into()))
    }
}

fn parse_update(cursor: &mut Cursor<'_>) -> Result<UpdateStmt, OxidbError> {
    let table = cursor.relation_name()?;
    let alias = if cursor.eat_kw("AS") {
        Some(cursor.expect_ident()?)
    } else if !cursor.is_kw("SET") {
        cursor.peek().and_then(|l| match &l.tok {
            Tok::Word(s) | Tok::QuotedIdent(s) => {
                let s = s.clone();
                cursor.pos += 1;
                Some(s)
            }
            _ => None,
        })
    } else {
        None
    };
    cursor.expect_kw("SET")?;
    let assignments = parse_assignments(cursor)?;
    let where_clause = if cursor.eat_kw("WHERE") { Some(cursor.parse_expr()?) } else { None };
    let returning = parse_optional_returning(cursor)?;
    Ok(UpdateStmt { table, alias, assignments, where_clause, returning })
}

fn parse_delete(cursor: &mut Cursor<'_>) -> Result<DeleteStmt, OxidbError> {
    cursor.expect_kw("FROM")?;
    let table = cursor.relation_name()?;
    let alias = if cursor.eat_kw("AS") {
        Some(cursor.expect_ident()?)
    } else if let Some(l) = cursor.peek() {
        if !l.is_kw("WHERE")
            && !l.is_kw("RETURNING")
            && matches!(l.tok, Tok::Word(_) | Tok::QuotedIdent(_))
        {
            let s = match &l.tok {
                Tok::Word(s) | Tok::QuotedIdent(s) => s.clone(),
                _ => unreachable!(),
            };
            cursor.pos += 1;
            Some(s)
        } else {
            None
        }
    } else {
        None
    };
    let where_clause = if cursor.eat_kw("WHERE") { Some(cursor.parse_expr()?) } else { None };
    let returning = parse_optional_returning(cursor)?;
    Ok(DeleteStmt { table, alias, where_clause, returning })
}

fn parse_assignments(cursor: &mut Cursor<'_>) -> Result<Vec<(String, ScalarExpr)>, OxidbError> {
    let mut out = Vec::new();
    loop {
        let col = cursor.expect_ident()?;
        cursor.expect_tok(&Tok::Eq, "'='")?;
        let val = cursor.parse_expr()?;
        out.push((col, val));
        if !cursor.eat_tok(&Tok::Comma) {
            break;
        }
    }
    Ok(out)
}

fn parse_optional_returning(cursor: &mut Cursor<'_>) -> Result<Vec<ReturningItem>, OxidbError> {
    if !cursor.eat_kw("RETURNING") {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    loop {
        if cursor.eat_tok(&Tok::Star) {
            items.push(ReturningItem::Wildcard);
        } else {
            let expr = cursor.parse_expr()?;
            let alias = if cursor.eat_kw("AS") { Some(cursor.expect_ident()?) } else { None };
            items.push(ReturningItem::Expr { expr, alias });
        }
        if !cursor.eat_tok(&Tok::Comma) {
            break;
        }
    }
    Ok(items)
}
