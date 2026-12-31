//! First-appearance partition order and stable input-order row indices.
use super::{column_slot, eval_expr, ColInfo, DataType, EvalCtx, EvalRow, OxidbError, ScalarExpr};
use crate::core::query::row_batch::RowBatch;
use std::borrow::Cow;
use std::collections::HashMap;

pub(super) fn partition_indices(
    rows: &[EvalRow],
    layout: &[ColInfo],
    params: &[DataType],
    partition_by: &[ScalarExpr],
) -> Result<RowBatch<usize>, OxidbError> {
    let allocation_error =
        |err: crate::core::query::row_batch::RowBatchError<std::convert::Infallible>| {
            OxidbError::Execution(format!("window partition allocation: {err:?}"))
        };
    if partition_by.is_empty() {
        let mut batch = RowBatch::try_with_capacity(1, rows.len()).map_err(allocation_error)?;
        batch.push_row(0..rows.len());
        return Ok(batch);
    }
    if rows.is_empty() {
        return Ok(RowBatch::new());
    }
    let slot = match partition_by {
        [expr] => column_slot(expr, layout)?,
        _ => None,
    };
    let mut map: HashMap<Cow<'_, [DataType]>, usize> = HashMap::new();
    let mut ids = Vec::new();
    ids.try_reserve_exact(rows.len())
        .map_err(|err| OxidbError::Execution(format!("window partition assignments: {err}")))?;
    let mut counts = Vec::new();
    for row in rows {
        let key = if let Some(slot) = slot {
            Cow::Borrowed(std::slice::from_ref(row.cells().get(slot).unwrap_or(&DataType::Null)))
        } else {
            let ctx = EvalCtx::new(layout, row.cells(), params);
            let mut cells = Vec::with_capacity(partition_by.len());
            for expr in partition_by {
                let mut c = 0;
                cells.push(eval_expr(expr, &ctx, &mut c)?);
            }
            Cow::Owned(cells)
        };
        let pid = match map.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let pid = *entry.get();
                counts[pid] += 1;
                pid
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let pid = counts.len();
                counts.try_reserve(1).map_err(|err| {
                    OxidbError::Execution(format!("window partition counts: {err}"))
                })?;
                counts.push(1);
                entry.insert(pid);
                pid
            }
        };
        ids.push(pid);
    }
    // Drop owned keys before allocating and scattering the contiguous groups.
    drop(map);
    RowBatch::try_grouped_indices(ids, counts).map_err(allocation_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_order_and_key_equality_match_the_existing_contract() {
        use DataType::{Integer, Null, String as Text};
        let rows = [
            (Text("a".into()), Integer(1)),
            (Null, Integer(2)),
            (Text("b".into()), Integer(1)),
            (Text("a".into()), Integer(1)),
            (Null, Integer(3)),
            (Text("b".into()), Integer(1)),
        ]
        .map(|(g, k)| EvalRow::new(vec![g, k]));
        let layout = [ColInfo::new(None, "g".into()), ColInfo::new(None, "k".into())];
        let column = |name: &str| ScalarExpr::Column { table: None, name: name.into() };
        let single = partition_indices(&rows, &layout, &[], &[column("g")]).unwrap();
        assert_eq!(single.len(), 3);
        assert_eq!(&single[0], &[0, 3]);
        assert_eq!(&single[1], &[1, 4]);
        assert_eq!(&single[2], &[2, 5]);
        let compound = partition_indices(&rows, &layout, &[], &[column("g"), column("k")]).unwrap();
        assert_eq!(compound.len(), 4);
        assert_eq!(&compound[0], &[0, 3]);
        assert_eq!(&compound[1], &[1]);
        assert_eq!(&compound[2], &[2, 5]);
        assert_eq!(&compound[3], &[4]);
        let all = partition_indices(&rows, &layout, &[], &[]).unwrap();
        assert_eq!(&all[0], &[0, 1, 2, 3, 4, 5]);
        assert!(partition_indices(&rows, &layout, &[], &[column("missing")]).is_err());
    }
}
