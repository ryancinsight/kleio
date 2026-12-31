//! Frame endpoints advance monotonically in sorted order. Even GROUPS needs only
//! two cursors. EXCLUDE splits a borrowed frame into at most three runs.

use super::{cmp_order_val, DataType, OxidbError, PartitionCtx, RectangularRows};
use crate::core::query::executor::relational::ast::BinOp;
use crate::core::query::executor::relational::eval_arith::eval_arith;
use crate::core::query::executor::relational::frame::{Bound, Exclude, Unit};
use std::ops::Range;

pub(super) struct View<'a> {
    pub(super) span: Range<usize>,
    pub(super) runs: [&'a [usize]; 3],
}

impl<'a> View<'a> {
    fn new(ctx: &PartitionCtx<'a>, span: Range<usize>, peers: &Range<usize>, pos: usize) -> Self {
        let part = ctx.part;
        let clip = |i: usize| i.clamp(span.start, span.end);
        let (left, right, keep) = match ctx.frame.exclude {
            Exclude::None => (span.end, span.end, false),
            Exclude::Current => (clip(pos), clip(pos + 1), false),
            Exclude::Group => (clip(peers.start), clip(peers.end), false),
            Exclude::Ties => (clip(peers.start), clip(peers.end), span.contains(&pos)),
        };
        let middle = if keep { &part[pos..pos + 1] } else { &[] };
        let runs = [&part[span.start..left], middle, &part[right..span.end]];
        Self { span, runs }
    }
}

impl PartitionCtx<'_> {
    fn peer_end(&self, start: usize) -> Result<usize, OxidbError> {
        if self.order_keys.is_none() {
            return Ok(self.part.len());
        }
        let mut end = start + 1;
        while end < self.part.len() && self.peers(start, end)? {
            end += 1;
        }
        Ok(end)
    }
}

#[derive(Default)]
struct Edge {
    row: usize,
    group: usize,
}

impl Edge {
    fn position(
        &mut self,
        ctx: &PartitionCtx<'_>,
        peers: &Range<usize>,
        pos: usize,
        group: usize,
        upper: bool,
    ) -> Result<usize, OxidbError> {
        let frame = ctx.frame;
        let n = ctx.part.len();
        let bound = if upper { &frame.end } else { &frame.start };
        let by_row = frame.unit == Unit::Rows;
        let (offset, following) = match bound {
            Bound::First => return Ok(0),
            Bound::Last => return Ok(n),
            Bound::Current if by_row => return Ok(pos + usize::from(upper)),
            Bound::Current => return Ok(if upper { peers.end } else { peers.start }),
            Bound::Before(v) => (v, false),
            Bound::After(v) => (v, true),
        };
        if frame.unit == Unit::Range {
            return self.range_edge(ctx, peers, offset, following, upper);
        }
        let DataType::Integer(count) = offset else {
            return Err(OxidbError::Execution("Expected integer frame offset".into()));
        };
        let count = usize::try_from(*count).unwrap_or(usize::MAX);
        let base = if by_row { pos } else { group };
        // Shift the exclusive upper edge before clipping at the partition start.
        let base = base + usize::from(upper);
        let target =
            if following { base.saturating_add(count) } else { base.saturating_sub(count) };
        if by_row {
            return Ok(target.min(n));
        }
        while self.group < target && self.row < n {
            self.row = ctx.peer_end(self.row)?;
            self.group += 1;
        }
        Ok(self.row)
    }

    fn range_edge(
        &mut self,
        ctx: &PartitionCtx<'_>,
        peers: &Range<usize>,
        offset: &DataType,
        following: bool,
        upper: bool,
    ) -> Result<usize, OxidbError> {
        let keys =
            ctx.order_keys.ok_or_else(|| OxidbError::Execution("Missing RANGE key".into()))?;
        let current = &keys[peers.start].1[0];
        if matches!(current, DataType::Null) {
            self.row = if upper { peers.end } else { peers.start };
            return Ok(self.row);
        }
        let desc = ctx.frame.descending;
        let add = following != desc;
        let limit = threshold(current, offset, add)?;
        // PostgreSQL 17 advances from the previous edge even when month-end
        // clipping produces an earlier wall-clock threshold. Never re-admit rows.
        while self.row < keys.len() {
            let candidate = &keys[self.row].1[0];
            let order = match &limit {
                Limit::Key(key) => cmp_order_val(candidate, key, desc, ctx.frame.nulls)?,
                Limit::Instant(_) if matches!(candidate, DataType::Null) => {
                    cmp_order_val(candidate, current, desc, ctx.frame.nulls)?
                }
                Limit::Instant(t) => {
                    let cmp = i128::from(instant(candidate)?).cmp(t);
                    if desc {
                        cmp.reverse()
                    } else {
                        cmp
                    }
                }
            };
            if order.is_gt() || (!upper && order.is_eq()) {
                break;
            }
            self.row += 1;
        }
        Ok(self.row)
    }
}

fn instant(value: &DataType) -> Result<i64, OxidbError> {
    match value {
        DataType::Date(date) => Ok(i64::from(date.days_since_epoch()) * 86_400_000_000),
        DataType::Timestamp(ts) => Ok(ts.micros_since_epoch()),
        DataType::TimestampTz(ts) => Ok(ts.utc_micros()),
        _ => Err(OxidbError::Type("INTERVAL offsets require date or timestamp keys".into())),
    }
}

enum Limit {
    Key(DataType),
    Instant(i128),
}

fn threshold(key: &DataType, offset: &DataType, add: bool) -> Result<Limit, OxidbError> {
    if let DataType::Interval(interval) = offset {
        return interval
            .shift_micros(instant(key)?, add)
            .map(Limit::Instant)
            .ok_or_else(|| OxidbError::Execution("Calendar RANGE overflow".into()));
    }
    numeric_key(key, offset, add).map(Limit::Key)
}

fn numeric_key(key: &DataType, offset: &DataType, add: bool) -> Result<DataType, OxidbError> {
    use crate::core::common::types::Decimal;
    use crate::core::types::OrderedFloat;
    use DataType::{Float, Integer};
    let op = if add { BinOp::Add } else { BinOp::Sub };
    match (key, offset) {
        (Integer(a), Integer(b)) => {
            // Never wrap or saturate an out-of-domain threshold into a real key.
            let wide = i128::from(*a) + if add { i128::from(*b) } else { -i128::from(*b) };
            match i64::try_from(wide) {
                Ok(v) => Ok(Integer(v)),
                Err(_) => Decimal::from_coefficient(wide, 0)
                    .map(DataType::Decimal)
                    .map_err(|e| OxidbError::Execution(e.to_string())),
            }
        }
        (Float(_), DataType::Decimal(d)) => {
            let f = d.coefficient() as f64 / 10_f64.powi(i32::from(d.scale()));
            eval_arith(op, key.clone(), Float(OrderedFloat(f)))
        }
        (Integer(_) | Float(_) | DataType::Decimal(_), _) => {
            eval_arith(op, key.clone(), offset.clone())
        }
        _ => Err(OxidbError::Type("RANGE offsets require a numeric ordering key".into())),
    }
}

pub(super) fn fill_frames(
    matrix: &mut RectangularRows<DataType>,
    call: usize,
    ctx: &PartitionCtx<'_>,
    mut evaluate: impl FnMut(View<'_>) -> Result<DataType, OxidbError>,
) -> Result<(), OxidbError> {
    let frame = ctx.frame;
    let n = ctx.part.len();
    let fixed = matches!(frame.start, Bound::First) && matches!(frame.end, Bound::Last);
    let physical = frame.unit == Unit::Rows;
    let need_peers = !physical || matches!(frame.exclude, Exclude::Group | Exclude::Ties);
    let mut left = Edge::default();
    let mut right = Edge::default();
    let mut group = 0;
    let mut start = 0;
    while start < n {
        let end = if fixed && frame.exclude == Exclude::None {
            n
        } else if need_peers {
            ctx.peer_end(start)?
        } else {
            start + 1
        };
        let peers = start..end;
        let mut pos = start;
        while pos < end {
            let lo = left.position(ctx, &peers, pos, group, false)?;
            let hi = right.position(ctx, &peers, pos, group, true)?;
            let span = lo..hi.max(lo);
            let value = evaluate(View::new(ctx, span, &peers, pos))?;
            let single =
                (physical && !fixed) || matches!(frame.exclude, Exclude::Current | Exclude::Ties);
            let stop = if single { pos + 1 } else { end };
            for &ri in &ctx.part[pos..stop - 1] {
                matrix.set(ri, call, value.clone());
            }
            matrix.set(ctx.part[stop - 1], call, value);
            pos = stop;
        }
        start = end;
        group += 1;
    }
    Ok(())
}
