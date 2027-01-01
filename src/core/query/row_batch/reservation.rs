//! Checked row and cell reservation contracts.

use super::{RowBatch, RowBatchError, RowRollback};
use std::collections::TryReserveError;
use std::convert::Infallible;

// Vec::try_reserve may grow beyond the requested count. Choose the amortized
// target explicitly so a successful reservation never requests more than cap.
fn reserve_bounded<T>(
    values: &mut Vec<T>,
    required: usize,
    cap: usize,
) -> Result<(), TryReserveError> {
    if required > values.capacity() {
        let target = values.capacity().saturating_mul(2).min(cap).max(required);
        values.try_reserve_exact(target - values.len())?;
    }
    Ok(())
}

impl<T> RowBatch<T> {
    /// Fallibly preallocate a fixed-width shape. `rows` and `width` must be
    /// the caller's admitted bounds; this method does not publish any rows.
    pub fn try_with_shape(rows: usize, width: usize) -> Result<Self, RowBatchError<Infallible>> {
        let cell_count = rows.checked_mul(width).ok_or(RowBatchError::CapacityOverflow)?;
        Self::try_with_capacity(rows, cell_count)
    }

    /// Fallibly preallocate separately admitted row and cell capacities.
    /// No rows are published, and failed reservations release temporary storage.
    pub fn try_with_capacity(
        rows: usize,
        cell_count: usize,
    ) -> Result<Self, RowBatchError<Infallible>> {
        let offset_count = rows.checked_add(1).ok_or(RowBatchError::CapacityOverflow)?;
        let mut offsets = Vec::new();
        let mut cells = Vec::new();
        offsets.try_reserve_exact(offset_count).map_err(RowBatchError::Reserve)?;
        cells.try_reserve_exact(cell_count).map_err(RowBatchError::Reserve)?;
        offsets.push(0);
        Ok(Self { cells, offsets })
    }

    /// Append exactly `width` cells, within total row and cell limits. Reserve
    /// both buffers before reading any input; do not trust iterator size hints.
    /// On failure or iterator unwind, contents and row boundaries are unchanged.
    /// Successful reservations can remain after a later error; the requested
    /// growth is bounded, but existing capacity is not shrunk.
    pub fn try_push_bounded_row<E>(
        &mut self,
        width: usize,
        row_limit: usize,
        cell_limit: usize,
        row: impl IntoIterator<Item = Result<T, E>>,
    ) -> Result<(), RowBatchError<E>> {
        let offset_limit = row_limit.checked_add(1).ok_or(RowBatchError::CapacityOverflow)?;
        let offsets = self.offsets.len().checked_add(1).ok_or(RowBatchError::CapacityOverflow)?;
        let cells = self.cells.len().checked_add(width).ok_or(RowBatchError::CapacityOverflow)?;
        if offsets > offset_limit || cells > cell_limit {
            return Err(RowBatchError::LimitExceeded);
        }
        reserve_bounded(&mut self.offsets, offsets, offset_limit)
            .map_err(RowBatchError::Reserve)?;
        reserve_bounded(&mut self.cells, cells, cell_limit).map_err(RowBatchError::Reserve)?;
        let pending = RowRollback::new(&mut self.cells);
        for value in row {
            if pending.cells.len() == cells {
                return Err(RowBatchError::TooManyCells);
            }
            pending.cells.push(value.map_err(RowBatchError::Input)?);
        }
        if pending.cells.len() != cells {
            return Err(RowBatchError::TooFewCells);
        }
        pending.publish(&mut self.offsets);
        Ok(())
    }
}
