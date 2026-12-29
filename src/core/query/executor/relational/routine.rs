//! Typed, nonrecursive SQL functions. Bind a stored expression once per call
//! site. A body only sees its own arguments, never the caller's row or store.
use super::ast::{CastType, ScalarExpr};
use super::eval::{eval_expr, ColInfo, EvalCtx};
use super::eval_funcs::cast_value;
use super::expr_parser::Cursor;
use super::lexer::{tokenize, Lexeme, Tok};
use crate::core::common::OxidbError;
use crate::core::types::DataType;

#[derive(Debug, Clone)]
pub(crate) struct Definition {
    layout: Vec<ColInfo>,
    inputs: Vec<CastType>,
    output: CastType,
    body: ScalarExpr,
}

impl Definition {
    pub(super) fn arity(&self) -> usize {
        self.inputs.len()
    }
    pub(super) fn apply(
        &self,
        args: &[ScalarExpr],
        ctx: &EvalCtx<'_>,
        slot: &mut usize,
    ) -> Result<DataType, OxidbError> {
        let mut row = Vec::with_capacity(args.len());
        for (expr, kind) in args.iter().zip(&self.inputs) {
            row.push(cast_value(eval_expr(expr, ctx, slot)?, kind)?);
        }
        let local = EvalCtx::new(&self.layout, &row, &row);
        cast_value(eval_expr(&self.body, &local, &mut 0)?, &self.output)
    }
}
pub(super) fn key(name: &str) -> Vec<u8> {
    format!("sys:function:{}", name.to_ascii_uppercase()).into_bytes()
}

pub(super) fn compile(bytes: &[u8]) -> Result<Definition, OxidbError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| OxidbError::Storage("Invalid function definition".into()))?;
    let tokens = tokenize(text)?;
    let mut cur = Cursor::new(&tokens);
    cur.expect_tok(&Tok::LParen, "'('")?;
    let mut layout = Vec::new();
    let mut inputs = Vec::new();
    let mut names = std::collections::HashSet::new();
    if !cur.eat_tok(&Tok::RParen) {
        loop {
            let name = cur.expect_ident()?;
            if !names.insert(name.to_ascii_lowercase()) {
                return Err(OxidbError::SqlParsing("Duplicate function argument".into()));
            }
            layout.push(ColInfo::new(None, name));
            inputs.push(cur.parse_cast_type()?);
            if !cur.eat_tok(&Tok::Comma) {
                break;
            }
        }
        cur.expect_tok(&Tok::RParen, "')'")?;
    }
    cur.expect_kw("RETURNS")?;
    let output = cur.parse_cast_type()?;
    if cur.eat_kw("LANGUAGE") {
        cur.expect_kw("SQL")?;
    }
    let _ = cur.eat_kw("DETERMINISTIC") || cur.eat_kw("IMMUTABLE");
    let body = if cur.eat_kw("AS") {
        let Some(Tok::Str(sql)) = cur.bump().map(|l| &l.tok) else {
            return Err(OxidbError::SqlParsing("Expected SQL string".into()));
        };
        let statement = tokenize(sql)?;
        let mut sql = Cursor::new(&statement);
        sql.expect_kw("SELECT")?;
        let body = sql.parse_expr()?;
        sql.finish()?;
        body
    } else {
        cur.expect_kw("RETURN")?;
        cur.parse_expr()?
    };
    cur.finish()?;
    let mut windows = Vec::new();
    super::window::collect_window_calls(&body, &mut windows);
    if !windows.is_empty()
        || super::agg::expr_has_agg(&body)
        || super::subquery::expr_has_subquery(&body)
    {
        return Err(OxidbError::SqlParsing("Expected scalar function body".into()));
    }
    Ok(Definition { layout, inputs, output, body })
}

use super::super::constraints::{delete_raw_key, put_raw_key, tok_to_sql};
use super::super::{ExecutionResult, QueryExecutor};
use crate::core::storage::engine::traits::KeyValueStore;

pub(crate) fn define<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    exec: &mut QueryExecutor<S>,
    tokens: &[Lexeme],
) -> Result<ExecutionResult, OxidbError> {
    let mut cur = Cursor::new(tokens);
    let create = cur.eat_kw("CREATE");
    if !create {
        cur.expect_kw("DROP")?;
    }
    cur.expect_kw("FUNCTION")?;
    let name = cur.expect_ident()?;
    let k = key(&name);
    let exists = exec.get(&k)?.is_some();
    if create {
        if exists {
            return Err(OxidbError::AlreadyExists { name });
        }
        let sql = tokens[cur.pos..]
            .iter()
            .map(|l| tok_to_sql(&l.tok))
            .collect::<Vec<_>>()
            .join(" ")
            .into_bytes();
        compile(&sql)?;
        super::super::views::run_catalog_write(exec, |exec| put_raw_key(exec, k, sql))?;
    } else {
        cur.finish()?;
        if !exists {
            return Err(OxidbError::Execution(format!("Unknown function {name}")));
        }
        super::super::views::run_catalog_write(exec, |exec| delete_raw_key(exec, &k))?;
    }
    Ok(ExecutionResult::Success)
}
