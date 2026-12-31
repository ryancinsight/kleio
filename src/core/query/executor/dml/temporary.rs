//! Build and validate the complete batch before publishing any temporary rows.
use super::super::{relational::ast::EvalRow, ExecutionResult, QueryExecutor};
use super::insert::build_candidate_row;
use super::parser::{InsertSource, InsertStmt};
use super::rows::materialize_source;
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;

pub(super) fn insert<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    exec: &mut QueryExecutor<S>,
    stmt: &InsertStmt,
    params: &[DataType],
) -> Result<ExecutionResult, OxidbError> {
    if stmt.conflict.is_some() || !stmt.returning.is_empty() || stmt.overriding_system {
        return Err(OxidbError::NotImplemented { feature: "Temporary INSERT modifiers".into() });
    }
    let schema = exec
        .temporary
        .schema(&stmt.table)
        .ok_or_else(|| OxidbError::TableNotFound(stmt.table.clone()))?;
    let mut values = materialize_source(exec, &stmt.source, params)?;
    let mut rows = Vec::with_capacity(values.len());
    for (i, mut row) in values.iter_mut().enumerate() {
        let slots = match &stmt.source {
            InsertSource::Values(batch) => &batch[i],
            InsertSource::Select(_) => &[],
        };
        let mut map = build_candidate_row(
            exec,
            &stmt.table,
            &schema,
            stmt.columns.as_deref(),
            row.cells_mut(),
            slots,
            false,
        )?;
        let mut cells = Vec::with_capacity(schema.columns.len());
        for col in &schema.columns {
            let v = map.remove(col.name.as_bytes()).unwrap_or(DataType::Null);
            if !col.is_nullable && matches!(v, DataType::Null) {
                return Err(OxidbError::ConstraintViolation(format!("NULL in {}", col.name)));
            }
            cells.push(v);
        }
        rows.push(EvalRow::new(cells));
    }
    let count = rows.len();
    let depth = super::super::temporary::depth(exec);
    exec.temporary.append(&stmt.table, rows, depth)?;
    Ok(ExecutionResult::Updated { count })
}
