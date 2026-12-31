//! Materialize all source rows before mutation; keep SELECT's existing owned rows.
use super::super::relational::ast::EvalRow;
use super::super::relational::eval::{eval_expr, EvalCtx};
use super::super::relational::execute_query;
use super::super::QueryExecutor;
use super::parser::{InsertSource, ValueSlot};
use crate::core::common::OxidbError;
use crate::core::query::row_batch::{RowBatch, RowBatchIterMut};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;
use std::collections::HashMap;

pub(super) enum MaterializedRows {
    Values(RowBatch<DataType>),
    Select(Vec<EvalRow>),
}

impl MaterializedRows {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Values(rows) => rows.len(),
            Self::Select(rows) => rows.len(),
        }
    }

    pub(super) fn iter_mut(&mut self) -> MaterializedIter<'_> {
        match self {
            Self::Values(rows) => MaterializedIter::Values(rows.iter_mut()),
            Self::Select(rows) => MaterializedIter::Select(rows.drain(..)),
        }
    }
}

pub(super) enum MaterializedIter<'a> {
    Values(RowBatchIterMut<'a, DataType>),
    Select(std::vec::Drain<'a, EvalRow>),
}

impl<'a> Iterator for MaterializedIter<'a> {
    type Item = MaterializedRow<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Values(rows) => rows.next().map(MaterializedRow::Values),
            Self::Select(rows) => rows.next().map(MaterializedRow::Select),
        }
    }
}

pub(super) enum MaterializedRow<'a> {
    Values(&'a mut [DataType]),
    Select(EvalRow),
}

impl MaterializedRow<'_> {
    pub(super) fn cells_mut(&mut self) -> &mut [DataType] {
        match self {
            Self::Values(row) => row,
            Self::Select(row) => row.cells_mut(),
        }
    }
}

// A hint is not an input limit. Avoid a large speculative allocation before
// an expression, row constraint or trigger can fail.
pub(super) fn bounded_batch(rows: usize, cells: usize) -> RowBatch<DataType> {
    const MAX_HINT_BYTES: usize = 1024 * 1024;
    let bytes = rows
        .checked_add(1)
        .and_then(|n| n.checked_mul(std::mem::size_of::<usize>()))
        .and_then(|n| n.checked_add(cells.checked_mul(std::mem::size_of::<DataType>())?));
    if bytes.is_some_and(|n| n <= MAX_HINT_BYTES) {
        RowBatch::try_with_capacity(rows, cells).unwrap_or_default()
    } else {
        RowBatch::new()
    }
}

pub(super) fn materialize_source<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &QueryExecutor<S>,
    source: &InsertSource,
    params: &[DataType],
) -> Result<MaterializedRows, OxidbError> {
    match source {
        InsertSource::Values(batch) => {
            let empty = EvalCtx::new(&[], &[], params);
            let mut out = bounded_batch(batch.len(), batch.cells().len());
            for slots in batch {
                out.try_push_row(slots.iter().map(|slot| match slot {
                    ValueSlot::Default => Ok(DataType::Null),
                    ValueSlot::Expr(expr) => {
                        let mut c = 0;
                        eval_expr(expr, &empty, &mut c)
                    }
                }))?;
            }
            Ok(MaterializedRows::Values(out))
        }
        InsertSource::Select(query) => {
            let table = execute_query(executor, query, params, &HashMap::new())?;
            Ok(MaterializedRows::Select(table.rows))
        }
    }
}
