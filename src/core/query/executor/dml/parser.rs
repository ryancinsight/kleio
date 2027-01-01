//! Parser for extended DML statements (`INSERT ... SELECT`, `ON CONFLICT`,
//! `ON DUPLICATE KEY UPDATE`, `RETURNING`, `TRUNCATE`, general `UPDATE`/`DELETE`).

use super::super::relational::ast::{ExtQuery, ScalarExpr};
use super::super::relational::expr_parser::Cursor;
use super::super::relational::lexer::{Lexeme, Tok};
use crate::core::common::OxidbError;
use crate::core::query::row_batch::RowBatch;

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
    Values(RowBatch<ValueSlot>),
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

// This is a reservation hint, not a statement size limit.
const MAX_SPECULATIVE_BYTES: usize = 1024 * 1024;

// Count row delimiters once so the flat AST does not repeatedly resize. The
// real parser still validates expressions, row shape and trailing clauses.
fn values_capacity(tokens: &[Lexeme]) -> Option<(usize, usize)> {
    let mut tokens = tokens.iter().peekable();
    let (mut rows, mut cells) = (0usize, 0usize);
    loop {
        if !matches!(tokens.next()?.tok, Tok::LParen) {
            return None;
        }
        if tokens.peek().is_some_and(|t| matches!(t.tok, Tok::RParen)) {
            return None; // An empty VALUES row fails in the real parser.
        }
        let mut depth = 1usize;
        let mut width = 1usize;
        for token in tokens.by_ref() {
            match token.tok {
                Tok::LParen => depth += 1,
                Tok::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Tok::Comma if depth == 1 => width += 1,
                _ => {}
            }
        }
        if depth != 0 {
            return None;
        }
        rows = rows.checked_add(1)?;
        cells = cells.checked_add(width)?;
        let bytes = rows
            .checked_add(1)?
            .checked_mul(std::mem::size_of::<usize>())?
            .checked_add(cells.checked_mul(std::mem::size_of::<ValueSlot>())?)?;
        if bytes > MAX_SPECULATIVE_BYTES {
            return None;
        }
        if !tokens.peek().is_some_and(|t| matches!(t.tok, Tok::Comma)) {
            return Some((rows, cells));
        }
        tokens.next();
    }
}

fn values_batch(
    tokens: &[Lexeme],
    reserve: impl FnOnce(usize, usize) -> Option<RowBatch<ValueSlot>>,
) -> RowBatch<ValueSlot> {
    values_capacity(tokens).and_then(|(rows, cells)| reserve(rows, cells)).unwrap_or_default()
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
        InsertSource::Values(RowBatch::from_single(std::iter::empty()))
    } else if cursor.eat_kw("VALUES") {
        let mut rows = values_batch(&cursor.tokens[cursor.pos..], |rows, cells| {
            RowBatch::try_with_capacity(rows, cells).ok()
        });
        loop {
            cursor.expect_tok(&Tok::LParen, "'('")?;
            let mut more = true;
            // Publish each row only after all of its cells parse successfully.
            rows.try_push_row(std::iter::from_fn(|| {
                if !more {
                    return None;
                }
                let slot = if cursor.eat_kw("DEFAULT") {
                    Ok(ValueSlot::Default)
                } else {
                    cursor.parse_expr().map(ValueSlot::Expr)
                };
                more = slot.is_ok() && cursor.eat_tok(&Tok::Comma);
                Some(slot)
            }))?;
            cursor.expect_tok(&Tok::RParen, "')'")?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::query::executor::relational::lexer::tokenize;

    fn insert(sql: &str) -> InsertStmt {
        let Some(DmlStmt::Insert(stmt)) = parse_dml(&tokenize(sql).unwrap()).unwrap() else {
            panic!("expected INSERT statement");
        };
        stmt
    }

    #[test]
    fn extended_values_preserve_row_boundaries_and_defaults() {
        let stmt = insert("INSERT INTO t VALUES (1, DEFAULT, 'x'), (2, 'y') RETURNING *");
        let InsertSource::Values(rows) = stmt.source else { panic!("expected VALUES") };
        assert_eq!(rows.len(), 2);
        assert!(
            matches!(&rows[0], [ValueSlot::Expr(ScalarExpr::Int(1)), ValueSlot::Default, ValueSlot::Expr(ScalarExpr::Str(value))] if value == "x")
        );
        assert!(
            matches!(&rows[1], [ValueSlot::Expr(ScalarExpr::Int(2)), ValueSlot::Expr(ScalarExpr::Str(value))] if value == "y")
        );
        assert!(matches!(&stmt.returning[..], [ReturningItem::Wildcard]));

        let stmt = insert("INSERT INTO t DEFAULT VALUES RETURNING *");
        assert_eq!(stmt.columns, Some(Vec::new()));
        let InsertSource::Values(rows) = stmt.source else { panic!("expected DEFAULT VALUES") };
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_empty());
    }

    #[test]
    fn capacity_counts_only_top_level_values_and_ignores_conflict_and_returning() {
        for (sql, expected) in [
            ("(1, COALESCE(2, 3), 'a,b'), (DEFAULT, 4) RETURNING a,b", Some((2, 5))),
            ("((SELECT MAX(a) FROM t), 1) ON CONFLICT (a,b) DO NOTHING", Some((1, 2))),
            ("(1), (2", None),
            ("(1),", None),
        ] {
            assert_eq!(values_capacity(&tokenize(sql).unwrap()), expected, "{sql}");
        }
    }

    #[test]
    fn speculative_reservation_is_bounded_and_failure_preserves_empty_batch() {
        let tail = ", (0)".repeat(MAX_SPECULATIVE_BYTES / std::mem::size_of::<ValueSlot>() + 1);
        let invalid = format!("(), (0){tail}");
        let invalid_tokens = tokenize(&invalid).unwrap();
        assert_eq!(values_capacity(&invalid_tokens), None);
        let sql = format!("INSERT INTO t VALUES {invalid} RETURNING *");
        let expected = parse_dml(&tokenize("INSERT INTO t VALUES () RETURNING *").unwrap())
            .unwrap_err()
            .to_string();
        assert_eq!(parse_dml(&tokenize(&sql).unwrap()).unwrap_err().to_string(), expected);
        let oversized = tokenize(&format!("(0){tail}")).unwrap();
        assert_eq!(values_capacity(&oversized), None);
        let tokens = tokenize("(1, 2), (3, 4)").unwrap();
        let batch = values_batch(&tokens, |rows, cells| {
            assert_eq!((rows, cells), (2, 4));
            RowBatch::try_with_capacity(rows, usize::MAX).ok()
        });
        assert!(batch.is_empty());
        assert!(batch.cells().is_empty());
    }

    #[test]
    fn malformed_extended_values_reject_missing_cells_and_delimiters() {
        for sql in [
            "INSERT INTO t VALUES (1, DEFAULT), () RETURNING *",
            "INSERT INTO t VALUES (1, DEFAULT), (2,) RETURNING *",
            "INSERT INTO t VALUES (1, DEFAULT), (2 RETURNING *",
            "INSERT INTO t VALUES (1, DEFAULT), RETURNING *",
        ] {
            assert!(
                matches!(parse_dml(&tokenize(sql).unwrap()), Err(OxidbError::SqlParsing(_))),
                "{sql}"
            );
        }
    }
}
