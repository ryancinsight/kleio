//! Evaluate window calls while reusing immutable adjacent simple partitions.
use super::super::ast::OrderItem;
use super::partition::partition_indices;
use super::{
    cmp_order_val, column_slot, compute_partition, eval_expr, ColInfo, DataType, EvalCtx, EvalRow,
    Frame, OrderKey, OxidbError, PartitionCtx, RectangularRows, ScalarExpr, WindowCall,
};
use crate::core::query::row_batch::RowBatch;
use std::borrow::Cow;

// Only identical simple-column (or empty) partition expressions are reusable.
// Do not resolve subsequent columns early or evaluate arbitrary expressions twice.
fn same_stable_partition(a: &[ScalarExpr], b: &[ScalarExpr]) -> bool {
    match (a, b) {
        ([], []) => true,
        (
            [ScalarExpr::Column { table: at, name: an }],
            [ScalarExpr::Column { table: bt, name: bn }],
        ) => at == bt && an == bn,
        _ => false,
    }
}

fn same_stable_order(a: &[OrderItem], b: &[OrderItem]) -> bool {
    match (a, b) {
        ([left], [right]) => {
            left.descending == right.descending
                && left.nulls == right.nulls
                && same_stable_partition(
                    std::slice::from_ref(&left.expr),
                    std::slice::from_ref(&right.expr),
                )
        }
        _ => false,
    }
}

fn copy_partition(batch: &RowBatch<usize>) -> Result<RowBatch<usize>, OxidbError> {
    let mut copy = RowBatch::try_with_capacity(batch.len(), batch.cells().len())
        .map_err(|err| OxidbError::Execution(format!("window partition allocation: {err:?}")))?;
    for part in batch {
        copy.push_row(part.iter().copied());
    }
    Ok(copy)
}

/// Evaluate all `calls` across `rows`, returning `[row_idx][call_idx]`.
pub(in crate::core::query::executor::relational) fn eval_windows(
    rows: &[EvalRow],
    layout: &[ColInfo],
    params: &[DataType],
    calls: &[WindowCall],
) -> Result<RectangularRows<DataType>, OxidbError> {
    let mut matrix = RectangularRows::try_filled(rows.len(), calls.len(), DataType::Null)
        .map_err(|err| OxidbError::Execution(format!("window result allocation: {err:?}")))?;
    let mut cache = None;
    let mut sorted_cache = None;
    for (call_idx, call) in calls.iter().enumerate() {
        let frame = match &call.over.frame {
            Some(spec) => spec.resolve(params)?,
            None => Frame::default(),
        };
        if rows.is_empty() {
            continue;
        }
        let share_next = calls.get(call_idx + 1).is_some_and(|next| {
            same_stable_partition(&call.over.partition_by, &next.over.partition_by)
        });
        let share_order = share_next
            && calls
                .get(call_idx + 1)
                .is_some_and(|next| same_stable_order(&call.over.order_by, &next.over.order_by));
        // Cache only while an adjacent call will actually reuse the membership.
        // Retain input order; sort a private copy when another call needs it.
        let partitions = if share_next {
            if cache.is_none() {
                cache = Some(partition_indices(rows, layout, params, &call.over.partition_by)?);
            }
            Cow::Borrowed(cache.as_ref().expect("partition cache initialized"))
        } else {
            Cow::Owned(match cache.take() {
                Some(batch) => batch,
                None => partition_indices(rows, layout, params, &call.over.partition_by)?,
            })
        };
        let slot = match call.over.order_by.as_slice() {
            [item] => column_slot(&item.expr, layout)?,
            _ => None,
        };
        if call.over.order_by.is_empty() {
            for part in partitions.iter() {
                let pctx =
                    PartitionCtx { rows, layout, params, part, order_keys: None, frame: &frame };
                compute_partition(&mut matrix, call_idx, &pctx, &call.func)?;
            }
            continue;
        }
        // Retain only the sorted indices, not all materialized order keys.
        // Calls still evaluate in original call order (including errors).
        let (mut ordered, already_sorted) = match sorted_cache.take() {
            Some(batch) => (batch, true),
            None => (
                match partitions {
                    Cow::Borrowed(batch) => copy_partition(batch)?,
                    Cow::Owned(batch) => batch,
                },
                false,
            ),
        };
        for part in &mut ordered {
            let mut keys: Vec<OrderKey<'_>> = Vec::with_capacity(part.len());
            for &ri in part.iter() {
                let row = rows[ri].cells();
                if let Some(cell) = slot.and_then(|idx| row.get(idx)) {
                    keys.push((ri, Cow::Borrowed(std::slice::from_ref(cell))));
                    continue;
                }
                let ctx = EvalCtx::new(layout, row, params);
                let mut kv = Vec::with_capacity(call.over.order_by.len());
                for item in &call.over.order_by {
                    let mut c = 0;
                    kv.push(eval_expr(&item.expr, &ctx, &mut c)?);
                }
                keys.push((ri, Cow::Owned(kv)));
            }
            if !already_sorted {
                sort_partition(&mut keys, &call.over.order_by)?;
                for (index, (ri, _)) in part.iter_mut().zip(&keys) {
                    *index = *ri;
                }
            }
            let pctx =
                PartitionCtx { rows, layout, params, part, order_keys: Some(&keys), frame: &frame };
            compute_partition(&mut matrix, call_idx, &pctx, &call.func)?;
        }
        if share_order {
            sorted_cache = Some(ordered);
        }
    }
    Ok(matrix)
}

fn sort_partition(keys: &mut [OrderKey<'_>], order_by: &[OrderItem]) -> Result<(), OxidbError> {
    let mut sort_err: Option<OxidbError> = None;
    // The input index breaks all remaining ties. An unstable sort needs no scratch array.
    keys.sort_unstable_by(|a, b| {
        if sort_err.is_some() {
            return std::cmp::Ordering::Equal;
        }
        for (i, item) in order_by.iter().enumerate() {
            let ord = match cmp_order_val(&a.1[i], &b.1[i], item.descending, item.nulls) {
                Ok(o) => o,
                Err(e) => {
                    sort_err = Some(e);
                    return std::cmp::Ordering::Equal;
                }
            };
            if !ord.is_eq() {
                return ord;
            }
        }
        a.0.cmp(&b.0)
    });
    match sort_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{WindowFunc, WindowSpec};
    use super::*;

    #[test]
    fn repeated_stable_partitions_never_reuse_sorted_row_order_or_other_keys() {
        let column = |name: &str| ScalarExpr::Column { table: None, name: name.into() };
        let call = |name: &str, descending: Option<bool>| WindowCall {
            func: WindowFunc::RowNumber,
            over: WindowSpec {
                partition_by: vec![column(name)].into_boxed_slice(),
                order_by: descending
                    .map(|descending| OrderItem { expr: column("id"), descending, nulls: None })
                    .into_iter()
                    .collect(),
                frame: None,
            },
        };
        let layout = [
            ColInfo::new(None, "id".into()),
            ColInfo::new(None, "g".into()),
            ColInfo::new(None, "h".into()),
        ];
        let rows = [
            (3, DataType::Null, 1),
            (4, DataType::Integer(7), 2),
            (1, DataType::Null, 2),
            (2, DataType::Integer(7), 1),
        ]
        .map(|(id, g, h)| EvalRow::new(vec![DataType::Integer(id), g, DataType::Integer(h)]));
        let calls = [
            call("g", Some(false)),
            call("g", Some(false)),
            call("g", None),
            call("g", Some(true)),
            call("h", None),
            call("g", None),
        ];
        let all = eval_windows(&rows, &layout, &[], &calls).unwrap();
        // Independent stable input and sorted order, including null partitions.
        let expected =
            [[2, 2, 1, 1, 1, 1], [2, 2, 1, 1, 1, 1], [1, 1, 2, 2, 2, 2], [1, 1, 2, 2, 2, 2]];
        for (i, values) in expected.iter().enumerate() {
            assert_eq!(&all[i], &values.map(DataType::Integer));
        }
        // No cache for a non-column expression or a case-different/other column.
        assert!(!same_stable_partition(&[ScalarExpr::Int(1)], &[ScalarExpr::Int(1)]));
        assert!(!same_stable_partition(&[column("g")], &[column("G")]));
        assert!(!same_stable_partition(&[column("g")], &[column("h")]));
        let order = |descending, nulls| OrderItem { expr: column("id"), descending, nulls };
        use super::super::super::ast::NullsOrder;
        assert!(same_stable_order(&[order(false, None)], &[order(false, None)]));
        assert!(!same_stable_order(&[order(false, None)], &[order(true, None)]));
        assert!(!same_stable_order(
            &[order(false, Some(NullsOrder::First))],
            &[order(false, Some(NullsOrder::Last))]
        ));
    }
}
