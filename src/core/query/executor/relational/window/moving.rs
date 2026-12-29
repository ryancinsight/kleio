//! Sliding integer windows. With monotone bounds, each row enters and
//! leaves at most once. Other aggregate types retain the shared SQL evaluator.

use super::super::agg::{eval_single_agg, finish_integer, AggCall};
use super::super::ast::AggKind;
use super::super::frame::Exclude;
use super::frames::fill_frames;
use super::{column_slot, DataType, OxidbError, PartitionCtx};
use std::ops::Range;

#[derive(Default)]
struct Moving {
    span: Range<usize>,
    sum: i128,
    count: i64,
}

impl Moving {
    fn advance(
        &mut self,
        ctx: &PartitionCtx<'_>,
        column: usize,
        span: Range<usize>,
        kind: AggKind,
    ) -> Result<DataType, OxidbError> {
        if span.start < self.span.start || span.end < self.span.end {
            // Calendar months can clip distinct dates to one day in a shorter month.
            *self = Self::default();
        }
        let cell = |i: usize| &ctx.rows[ctx.part[i]].cells()[column];
        for i in self.span.start..self.span.end.min(span.start) {
            if let DataType::Integer(value) = cell(i) {
                self.sum -= i128::from(*value);
                self.count -= 1;
            }
        }
        for i in self.span.end.max(span.start)..span.end {
            if let DataType::Integer(value) = cell(i) {
                self.sum += i128::from(*value);
                self.count += 1;
            }
        }
        self.span = span;
        finish_integer(kind, self.sum, self.count)
    }
}

fn integer_column(ctx: &PartitionCtx<'_>, call: &AggCall) -> Result<Option<usize>, OxidbError> {
    if call.distinct
        || call.filter.is_some()
        || ctx.frame.exclude != Exclude::None
        || !matches!(call.kind, AggKind::Count | AggKind::Sum | AggKind::Avg)
    {
        return Ok(None);
    }
    let Some(expr) = &call.arg else {
        return Ok(None);
    };
    let Some(idx) = column_slot(expr, ctx.layout)? else {
        return Ok(None);
    };
    // SQL expressions may produce mixed values. Never change the arithmetic
    // or rounding order of an existing floating point or decimal aggregate.
    let integers = ctx.part.iter().all(|&ri| {
        matches!(ctx.rows[ri].cells().get(idx), Some(DataType::Integer(_) | DataType::Null))
    });
    Ok(integers.then_some(idx))
}

pub(super) fn aggregate(
    matrix: &mut [Vec<DataType>],
    index: usize,
    ctx: &PartitionCtx<'_>,
    call: &AggCall,
) -> Result<(), OxidbError> {
    let column = integer_column(ctx, call)?;
    let mut state = Moving::default();
    fill_frames(matrix, index, ctx, |view| {
        if let Some(slot) = column {
            state.advance(ctx, slot, view.span, call.kind)
        } else {
            eval_single_agg(ctx.rows, &view.runs, call, ctx.layout, ctx.params)
        }
    })
}
