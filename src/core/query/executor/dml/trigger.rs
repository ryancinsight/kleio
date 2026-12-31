//! AFTER INSERT row projections. One outgoing or incoming edge per relation
//! precludes cycles. Resolve the mapping once, then insert a typed batch with
//! the same constraints, indexes, WAL and transaction as the originating DML.
use super::super::constraints::{delete_raw_key, put_raw_key};
use super::super::relational::{ast::ScalarExpr, expr_parser::Cursor, lexer::Lexeme};
use super::super::{ExecutionResult, QueryExecutor};
use super::parser::{parse_dml, DmlStmt, InsertSource, InsertStmt, ValueSlot};
use crate::core::common::OxidbError;
use crate::core::query::row_batch::RowBatch;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Serialize, Deserialize)]
pub(super) struct Projection {
    target: String,
    columns: Option<Vec<String>>,
    fields: Vec<String>,
}
impl Projection {
    pub(super) fn width(&self) -> usize {
        self.fields.len()
    }

    pub(super) fn project<'a>(
        &'a self,
        row: &'a HashMap<Vec<u8>, DataType>,
    ) -> impl Iterator<Item = Result<DataType, OxidbError>> + 'a {
        self.fields.iter().map(|k| {
            row.get(k.as_bytes())
                .cloned()
                .ok_or_else(|| OxidbError::Storage("Missing trigger column".into()))
        })
    }
    pub(super) fn statement(self) -> InsertStmt {
        InsertStmt {
            table: self.target,
            columns: self.columns,
            overriding_system: false,
            source: InsertSource::Values(RowBatch::new()),
            conflict: None,
            returning: Vec::new(),
        }
    }
}
fn key(table: &str) -> Vec<u8> {
    format!("sys:afterinsert:{table}").into_bytes()
}
fn dependency(table: &str) -> Vec<u8> {
    format!("sys:triggerdest:{table}").into_bytes()
}

pub(super) fn load<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    exec: &QueryExecutor<S>,
    table: &str,
) -> Result<Option<Projection>, OxidbError> {
    exec.get(&key(table))?
        .map(|data| serde_json::from_slice(&data).map_err(OxidbError::Json))
        .transpose()
}
pub(crate) fn ensure_unbound<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    exec: &QueryExecutor<S>,
    table: &str,
) -> Result<(), OxidbError> {
    if exec.get(&key(table))?.is_some() || exec.get(&dependency(table))?.is_some() {
        return Err(OxidbError::ConstraintViolation(format!("Drop the trigger on {table} first")));
    }
    Ok(())
}

pub(crate) fn define<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    exec: &mut QueryExecutor<S>,
    tokens: &[Lexeme],
) -> Result<ExecutionResult, OxidbError> {
    let mut cur = Cursor::new(tokens);
    let create = cur.eat_kw("CREATE");
    if !create {
        cur.expect_kw("DROP")?;
    }
    cur.expect_kw("TRIGGER")?;
    let name = cur.expect_ident()?;
    let id = format!("sys:trigger:{}", name.to_ascii_lowercase()).into_bytes();
    let prev = exec.get(&id)?;
    if !create {
        cur.finish()?;
        let bytes = prev.ok_or_else(|| OxidbError::Execution(format!("Unknown trigger {name}")))?;
        let source = std::str::from_utf8(&bytes)
            .map_err(|_| OxidbError::Storage("Invalid trigger metadata".into()))?;
        let projection = load(exec, source)?
            .ok_or_else(|| OxidbError::Storage("Missing trigger mapping".into()))?;
        super::super::views::run_catalog_write(exec, |exec| {
            delete_raw_key(exec, &key(source))?;
            delete_raw_key(exec, &dependency(&projection.target))?;
            delete_raw_key(exec, &id)
        })?;
        return Ok(ExecutionResult::Success);
    }
    if prev.is_some() {
        return Err(OxidbError::AlreadyExists { name });
    }
    cur.expect_kw("AFTER")?;
    cur.expect_kw("INSERT")?;
    cur.expect_kw("ON")?;
    let source = cur.relation_name()?;
    cur.expect_kw("FOR")?;
    cur.expect_kw("EACH")?;
    cur.expect_kw("ROW")?;
    let Some(DmlStmt::Insert(stmt)) = parse_dml(&tokens[cur.pos..])? else {
        return Err(OxidbError::SqlParsing("Expected trigger INSERT".into()));
    };
    let unsupported = || OxidbError::NotImplemented {
        feature: "Triggers require one INSERT VALUES row of NEW columns into a separate table"
            .into(),
    };
    let InsertSource::Values(batch) = stmt.source else {
        return Err(unsupported());
    };
    if batch.len() != 1
        || stmt.conflict.is_some()
        || stmt.overriding_system
        || !stmt.returning.is_empty()
        || source.eq_ignore_ascii_case(&stmt.table)
    {
        return Err(unsupported());
    }
    ensure_unbound(exec, &source)?;
    ensure_unbound(exec, &stmt.table)?;
    let from =
        exec.get_table_schema(&source)?.ok_or_else(|| OxidbError::TableNotFound(source.clone()))?;
    let to = exec
        .get_table_schema(&stmt.table)?
        .ok_or_else(|| OxidbError::TableNotFound(stmt.table.clone()))?;
    if stmt.columns.as_ref().map_or(to.columns.len(), Vec::len) != batch[0].len() {
        return Err(unsupported());
    }
    if let Some(cols) = &stmt.columns {
        for (i, col) in cols.iter().enumerate() {
            if !to.columns.iter().any(|c| c.name.eq_ignore_ascii_case(col))
                || cols[..i].iter().any(|s| s.eq_ignore_ascii_case(col))
            {
                return Err(unsupported());
            }
        }
    }
    let mut fields = Vec::new();
    for slot in &batch[0] {
        let ValueSlot::Expr(ScalarExpr::Column { table: Some(table), name }) = slot else {
            return Err(unsupported());
        };
        if !table.eq_ignore_ascii_case("NEW") {
            return Err(unsupported());
        }
        let col = from
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
            .ok_or_else(unsupported)?;
        fields.push(col.name.clone());
    }
    let projection = Projection { target: stmt.table, columns: stmt.columns, fields };
    let data = serde_json::to_vec(&projection).map_err(OxidbError::Json)?;
    super::super::views::run_catalog_write(exec, |exec| {
        put_raw_key(exec, key(&source), data)?;
        put_raw_key(exec, dependency(&projection.target), id.clone())?;
        put_raw_key(exec, id, source.into_bytes())
    })?;
    Ok(ExecutionResult::Success)
}
