//! Connection-local parsed queries. Rebind values and read a fresh snapshot on
//! every EXECUTE. No data, schema, or index handles are held across statements.
use super::ast::{CastType, EvalRow, ExtQuery, QueryBody, SourceKind};
use super::engine::execute_query;
use super::eval::{eval_expr, EvalCtx};
use super::eval_funcs::cast_value;
use super::expr_parser::Cursor;
use super::lexer::{tokenize, Lexeme, Tok};
use crate::core::common::types::Value;
use crate::core::common::OxidbError;
use crate::core::query::executor::{ExecutionResult, QueryExecutor, ValueConverter};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;
use std::collections::HashMap;

#[derive(Debug)]
pub(crate) struct Prepared {
    query: ExtQuery,
    arity: usize,
    types: Vec<CastType>,
}

fn prepare(tokens: &[Lexeme], types: Vec<CastType>) -> Result<Prepared, OxidbError> {
    let mut cursor = Cursor::new(tokens);
    let query = cursor.parse_query()?;
    cursor.finish()?;
    let arity = tokens
        .iter()
        .filter_map(|token| match token.tok {
            Tok::DollarParam(n) => Some(n),
            _ => None,
        })
        .max()
        .unwrap_or(cursor.next_question_param);
    if !types.is_empty() && types.len() != arity {
        return Err(OxidbError::SqlParsing("PREPARE parameter count mismatch".into()));
    }
    Ok(Prepared { query, arity, types })
}

pub(crate) fn execute_control<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut QueryExecutor<S>,
    tokens: &[Lexeme],
    params: &[Value],
) -> Result<ExecutionResult, OxidbError> {
    let mut cur = Cursor::new(tokens);
    if cur.eat_kw("DEALLOCATE") {
        let _ = cur.eat_kw("PREPARE");
        if cur.eat_kw("ALL") {
            cur.finish()?;
            executor.prepared.clear();
        } else {
            let name = cur.expect_ident()?.to_ascii_lowercase();
            cur.finish()?;
            if executor.prepared.remove(&name).is_none() {
                return Err(OxidbError::Execution(format!("Unknown prepared statement '{name}'")));
            }
        }
        return Ok(ExecutionResult::Success);
    }
    if cur.eat_kw("PREPARE") {
        let name = cur.expect_ident()?.to_ascii_lowercase();
        let mut types = Vec::new();
        if cur.eat_tok(&Tok::LParen) {
            loop {
                types.push(cur.parse_cast_type()?);
                if !cur.eat_tok(&Tok::Comma) {
                    break;
                }
            }
            cur.expect_tok(&Tok::RParen, "')'")?;
        }
        let stmt = if cur.eat_kw("FROM") {
            let Some(Tok::Str(sql)) = cur.bump().map(|l| &l.tok) else {
                return Err(OxidbError::SqlParsing("Expected SQL string".into()));
            };
            cur.finish()?;
            prepare(&tokenize(sql)?, types)?
        } else {
            cur.expect_kw("AS")?;
            if executor.prepared.contains_key(&name) {
                return Err(OxidbError::AlreadyExists { name });
            }
            prepare(&tokens[cur.pos..], types)?
        };
        executor.prepared.insert(name, stmt);
        return Ok(ExecutionResult::Success);
    }
    let bound: Vec<_> = params.iter().map(ValueConverter::convert_value_to_datatype).collect();
    if cur.eat_kw("EXPLAIN") {
        let analyze = cur.eat_kw("ANALYZE");
        let query = cur.parse_query()?;
        cur.finish()?;
        let mut steps = Vec::new();
        describe(&query.body, &mut steps);
        if analyze {
            let result = execute_query(executor, &query, &bound, &HashMap::new())?;
            steps.push(format!("Actual rows={}", result.rows.len()));
        }
        return Ok(ExecutionResult::Query {
            columns: vec!["QUERY PLAN".into()],
            rows: steps
                .into_iter()
                .map(|line| vec![DataType::String(line)].into_boxed_slice())
                .collect(),
        });
    }
    cur.expect_kw("EXECUTE")?;
    let name = cur.expect_ident()?.to_ascii_lowercase();
    let stmt = executor
        .prepared
        .get(&name)
        .ok_or_else(|| OxidbError::Execution(format!("Unknown prepared statement '{name}'")))?;
    let mut args = Vec::new();
    let paren = cur.eat_tok(&Tok::LParen);
    if paren || cur.eat_kw("USING") {
        let ctx = EvalCtx::new(&[], &[], &bound);
        loop {
            let value = eval_expr(&cur.parse_expr()?, &ctx, &mut 0)?;
            args.push(if let Some(kind) = stmt.types.get(args.len()) {
                cast_value(value, kind)?
            } else {
                value
            });
            if !cur.eat_tok(&Tok::Comma) {
                break;
            }
        }
        if paren {
            cur.expect_tok(&Tok::RParen, "')'")?;
        }
    }
    cur.finish()?;
    if args.len() != stmt.arity {
        return Err(OxidbError::SqlParsing("EXECUTE argument count mismatch".into()));
    }
    let data = execute_query(executor, &stmt.query, &args, &HashMap::new())?;
    Ok(ExecutionResult::Query {
        columns: data.column_names(),
        rows: data.rows.into_iter().map(EvalRow::into_boxed).collect(),
    })
}

fn describe(body: &QueryBody, out: &mut Vec<String>) {
    match body {
        QueryBody::SetOp { kind, left, right } => {
            out.push(format!("{kind:?}"));
            describe(left, out);
            describe(right, out);
        }
        QueryBody::Select(select) => {
            if let Some(source) = &select.from {
                match &source.kind {
                    SourceKind::Table(name) => out.push(format!("Scan {name}")),
                    SourceKind::Subquery(sub) => describe(&sub.body, out),
                }
            }
            for join in &select.joins {
                out.push(format!("{:?} join", join.kind));
            }
            if select.where_clause.is_some() {
                out.push("Filter".into());
            }
            if !select.group_by.is_empty() || select.having.is_some() {
                out.push("Group".into());
            }
            out.push("Project".into());
        }
    }
}
