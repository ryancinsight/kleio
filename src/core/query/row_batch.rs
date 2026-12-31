//! Contiguous CSR-backed row batch for SQL `INSERT` value lists.

use std::collections::TryReserveError;
use std::convert::Infallible;
use std::ops::Index;

/// Contiguous row storage (`cells` + `offsets`) replacing nested `Vec<Vec<T>>` row buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowBatch<T> {
    cells: Vec<T>,
    offsets: Vec<usize>,
}

/// Errors from the checked row builder; allocation failures need not allocate an error string.
#[derive(Debug)]
pub enum RowBatchError<E> {
    CapacityOverflow,
    Reserve(TryReserveError),
    LimitExceeded,
    TooFewCells,
    TooManyCells,
    Input(E),
}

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

// Keep the last published boundary authoritative even if an iterator unwinds.
struct RowRollback<'a, T> {
    cells: &'a mut Vec<T>,
    start: usize,
    committed: bool,
}

impl<'a, T> RowRollback<'a, T> {
    fn new(cells: &'a mut Vec<T>) -> Self {
        let start = cells.len();
        Self { cells, start, committed: false }
    }

    fn publish(mut self, offsets: &mut Vec<usize>) {
        offsets.push(self.cells.len());
        self.committed = true;
    }
}

impl<T> Drop for RowRollback<'_, T> {
    fn drop(&mut self) {
        if !self.committed {
            self.cells.truncate(self.start);
        }
    }
}

impl<T> Default for RowBatch<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> RowBatch<T> {
    /// Create an empty row batch.
    #[must_use]
    pub fn new() -> Self {
        Self { cells: Vec::new(), offsets: vec![0] }
    }

    /// Create an empty batch with preallocated row and cell capacity.
    #[must_use]
    pub fn with_capacity(rows: usize, cells: usize) -> Self {
        let mut offsets = Vec::with_capacity(rows.saturating_add(1));
        offsets.push(0);
        Self { cells: Vec::with_capacity(cells), offsets }
    }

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

    /// Create a batch holding a single row.
    #[must_use]
    pub fn from_single(row: impl IntoIterator<Item = T>) -> Self {
        let mut batch = Self::new();
        batch.push_row(row);
        batch
    }

    /// Build a batch from an iterator of rows.
    #[must_use]
    pub fn from_rows<I, R>(rows: I) -> Self
    where
        I: IntoIterator<Item = R>,
        R: IntoIterator<Item = T>,
    {
        let mut batch = Self::new();
        for row in rows {
            batch.push_row(row);
        }
        batch
    }

    /// Append one row into the contiguous backing buffer.
    pub fn push_row(&mut self, row: impl IntoIterator<Item = T>) {
        let pending = RowRollback::new(&mut self.cells);
        pending.cells.extend(row);
        pending.publish(&mut self.offsets);
    }

    /// Append one fallibly constructed row directly into the backing buffer.
    /// On error or iterator unwind, any partially pushed cells from this row are rolled back.
    pub fn try_push_row<E>(
        &mut self,
        row: impl IntoIterator<Item = Result<T, E>>,
    ) -> Result<(), E> {
        let pending = RowRollback::new(&mut self.cells);
        for cell in row {
            pending.cells.push(cell?);
        }
        pending.publish(&mut self.offsets);
        Ok(())
    }

    /// Number of stored rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// Whether the batch holds no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Borrow row `index` as a slice of cells.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&[T]> {
        let start = *self.offsets.get(index)?;
        let end = *self.offsets.get(index + 1)?;
        Some(&self.cells[start..end])
    }

    /// Iterate over all rows as borrowed slices.
    pub fn iter(&self) -> RowBatchIter<'_, T> {
        RowBatchIter { cells: &self.cells, windows: self.offsets.windows(2) }
    }

    /// Iterate over all rows as mutable slices.
    pub fn iter_mut(&mut self) -> RowBatchIterMut<'_, T> {
        RowBatchIterMut { cells: &mut self.cells, windows: self.offsets.windows(2), cursor: 0 }
    }

    /// Borrow the flat backing cell slice across all rows.
    #[must_use]
    pub fn cells(&self) -> &[T] {
        &self.cells
    }
}

/// Zero-allocation iterator over rows in a [`RowBatch`].
pub struct RowBatchIter<'a, T> {
    cells: &'a [T],
    windows: std::slice::Windows<'a, usize>,
}

impl<'a, T> Iterator for RowBatchIter<'a, T> {
    type Item = &'a [T];

    fn next(&mut self) -> Option<Self::Item> {
        let w = self.windows.next()?;
        Some(&self.cells[w[0]..w[1]])
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.windows.size_hint()
    }
}

impl<T> ExactSizeIterator for RowBatchIter<'_, T> {}

/// Zero-allocation mutable iterator over rows in a [`RowBatch`].
pub struct RowBatchIterMut<'a, T> {
    cells: &'a mut [T],
    windows: std::slice::Windows<'a, usize>,
    cursor: usize,
}

impl<'a, T> Iterator for RowBatchIterMut<'a, T> {
    type Item = &'a mut [T];

    fn next(&mut self) -> Option<Self::Item> {
        let w = self.windows.next()?;
        let row_len = w[1] - w[0];
        debug_assert_eq!(w[0], self.cursor);
        let remaining = std::mem::take(&mut self.cells);
        let (row, rest) = remaining.split_at_mut(row_len);
        self.cells = rest;
        self.cursor = w[1];
        Some(row)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.windows.size_hint()
    }
}

impl<T> ExactSizeIterator for RowBatchIterMut<'_, T> {}

impl<T> Index<usize> for RowBatch<T> {
    type Output = [T];

    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("row index out of bounds")
    }
}

impl<'a, T> IntoIterator for &'a RowBatch<T> {
    type Item = &'a [T];
    type IntoIter = RowBatchIter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut RowBatch<T> {
    type Item = &'a mut [T];
    type IntoIter = RowBatchIterMut<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_ragged_rows_roundtrip_and_mutate_in_place() {
        let mut batch: RowBatch<i32> = RowBatch::new();
        assert!(batch.is_empty());
        assert_eq!(batch.get(0), None);
        batch.push_row([]);
        batch.push_row([10, 20]);
        batch.push_row([30]);
        assert_eq!(batch.len(), 3);
        assert!(batch[0].is_empty());
        assert_eq!(&batch[1], &[10, 20]);
        assert_eq!(&batch[2], &[30]);
        assert_eq!(batch.cells(), &[10, 20, 30]);

        for row in &mut batch {
            for cell in row {
                *cell += 1;
            }
        }
        assert!(batch[0].is_empty());
        assert_eq!(&batch[1], &[11, 21]);
        assert_eq!(&batch[2], &[31]);

        let err = batch.try_push_row([Ok(40), Err("boom"), Ok(50)]);
        assert_eq!(err, Err("boom"));
        assert_eq!(batch.len(), 3);
        assert_eq!(batch.cells(), &[11, 21, 31]);
    }

    #[test]
    fn iterator_unwind_cannot_leave_unowned_cells() {
        let mut batch = RowBatch::from_single([1_u8]);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let row = (0..3).map(|i| {
                if i == 1 {
                    panic!("injected row");
                }
                Ok::<_, ()>(9_u8)
            });
            let _ = batch.try_push_row(row);
        }));
        assert_eq!(panicked.unwrap_err().downcast_ref::<&str>(), Some(&"injected row"));
        assert_eq!(batch.cells(), &[1]);
        assert_eq!(batch.len(), 1);
        batch.push_row([2]);
        assert_eq!(&batch[1], &[2]);
    }

    #[test]
    fn checked_shape_and_cap_fail_before_consuming_input() {
        assert!(matches!(
            RowBatch::<u8>::try_with_shape(usize::MAX, 0),
            Err(RowBatchError::CapacityOverflow)
        ));
        assert!(matches!(
            RowBatch::<u8>::try_with_shape(usize::MAX / 2, 3),
            Err(RowBatchError::CapacityOverflow)
        ));
        assert!(matches!(
            RowBatch::<u64>::try_with_shape(1, usize::MAX),
            Err(RowBatchError::Reserve(_))
        ));
        let mut batch = RowBatch::<u8>::try_with_shape(2, 2).unwrap();
        assert!(batch.is_empty());
        assert!(batch.cells.capacity() >= 4);
        assert!(batch.offsets.capacity() >= 3);
        batch.try_push_bounded_row(2, 2, 4, [Ok::<_, ()>(1), Ok(2)]).unwrap();
        let never =
            || std::iter::from_fn(|| -> Option<Result<u8, ()>> { panic!("must not consume") });
        assert!(matches!(
            batch.try_push_bounded_row(usize::MAX, 2, 4, never()),
            Err(RowBatchError::CapacityOverflow)
        ));
        assert!(matches!(
            batch.try_push_bounded_row(3, 2, 4, never()),
            Err(RowBatchError::LimitExceeded)
        ));
        assert!(matches!(
            batch.try_push_bounded_row(2, 1, 4, never()),
            Err(RowBatchError::LimitExceeded)
        ));
        batch.try_push_bounded_row(2, 2, 4, [Ok::<_, ()>(3), Ok(4)]).unwrap();
        assert_eq!(batch.cells(), &[1, 2, 3, 4]);
        assert!(matches!(
            batch.try_push_bounded_row(0, 2, 4, never()),
            Err(RowBatchError::LimitExceeded)
        ));
        assert_eq!(batch.len(), 2);
    }

    #[test]
    fn checked_append_rolls_back_width_input_and_unwind_failures() {
        struct Misleading {
            remaining: usize,
        }
        impl Iterator for Misleading {
            type Item = Result<i32, &'static str>;
            fn next(&mut self) -> Option<Self::Item> {
                self.remaining = self.remaining.checked_sub(1)?;
                Some(Ok(8))
            }
            fn size_hint(&self) -> (usize, Option<usize>) {
                (usize::MAX, Some(usize::MAX))
            }
        }
        let mut batch = RowBatch::from_single([1, 2]);
        assert!(matches!(
            batch.try_push_bounded_row(2, 3, 6, Misleading { remaining: 1 }),
            Err(RowBatchError::TooFewCells)
        ));
        assert!(matches!(
            batch.try_push_bounded_row(2, 3, 6, Misleading { remaining: 3 }),
            Err(RowBatchError::TooManyCells)
        ));
        assert!(matches!(
            batch.try_push_bounded_row(2, 3, 6, [Ok(9), Err("decode")]),
            Err(RowBatchError::Input("decode"))
        ));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let row = (0..2).map(|i| {
                if i == 1 {
                    panic!("injected input");
                }
                Ok::<_, ()>(8)
            });
            let _ = batch.try_push_bounded_row(2, 3, 6, row);
        }));
        assert_eq!(panicked.unwrap_err().downcast_ref::<&str>(), Some(&"injected input"));
        assert_eq!(batch.cells(), &[1, 2]);
        assert_eq!(batch.len(), 1);
        batch.try_push_bounded_row(2, 3, 6, Misleading { remaining: 2 }).unwrap();
        assert_eq!(&batch[1], &[8, 8]);
        batch.try_push_bounded_row(0, 3, 6, std::iter::empty::<Result<_, ()>>()).unwrap();
        assert!(batch[2].is_empty());
    }

    #[test]
    fn growth_respects_explicit_caps_and_is_amortized() {
        let mut batch = RowBatch::<u64>::try_with_shape(0, 0).unwrap();
        let mut growths = 0;
        for value in 0..100_000u64 {
            let before = (batch.cells.capacity(), batch.offsets.capacity());
            batch
                .try_push_bounded_row(2, 100_000, 200_000, [Ok::<_, ()>(value), Ok(value + 1)])
                .unwrap();
            let after = (batch.cells.capacity(), batch.offsets.capacity());
            growths += usize::from(before.0 != after.0) + usize::from(before.1 != after.1);
            assert!(batch.cells().len() <= 200_000 && batch.len() <= 100_000);
        }
        assert_eq!(batch.len(), 100_000);
        assert_eq!(batch.cells().len(), 200_000);
        assert_eq!(&batch[99_999], &[99_999, 100_000]);
        assert!(growths <= 40, "unamortized row growth: {growths}");
    }

    #[test]
    fn rollback_drops_each_rejected_cell_exactly_once() {
        use std::cell::Cell;
        struct Tracked<'a>(&'a Cell<usize>);
        impl Drop for Tracked<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let dropped = Cell::new(0);
        let mut batch = RowBatch::from_single([Tracked(&dropped)]);
        let err = batch.try_push_bounded_row(
            1,
            2,
            2,
            [Ok::<_, ()>(Tracked(&dropped)), Ok(Tracked(&dropped))],
        );
        assert!(matches!(err, Err(RowBatchError::TooManyCells)));
        assert_eq!(dropped.get(), 2);
        assert_eq!(batch.cells().len(), 1);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            batch.push_row((0..2).map(|i| {
                assert_eq!(i, 0, "injected unwind");
                Tracked(&dropped)
            }));
        }));
        let message = panicked.unwrap_err().downcast::<String>().unwrap();
        assert!(message.contains("injected unwind"));
        assert_eq!(dropped.get(), 3);
        assert_eq!(batch.cells().len(), 1);
        drop(batch);
        assert_eq!(dropped.get(), 4);
    }

    #[test]
    fn checked_second_reserve_failure_preserves_contents_and_does_not_read_input() {
        let mut batch = RowBatch::<u64>::try_with_shape(0, 0).unwrap();
        let never =
            std::iter::from_fn(|| -> Option<Result<u64, ()>> { panic!("must not read input") });
        assert!(matches!(
            batch.try_push_bounded_row(usize::MAX, 1, usize::MAX, never),
            Err(RowBatchError::Reserve(_))
        ));
        assert!(batch.is_empty());
        assert!(batch.cells().is_empty());
        // First reservation may have succeeded; only logical rollback is promised.
        batch.try_push_bounded_row(1, 1, 1, [Ok::<_, ()>(7)]).unwrap();
        assert_eq!(&batch[0], &[7]);
    }
}
