//! Fixed-width row storage: a single cell buffer, without ragged-row offsets.
use super::RowBatchError;
use std::convert::Infallible;
use std::ops::{Index, Range};

pub(crate) struct RectangularRows<T> {
    cells: Vec<T>,
    rows: usize,
    width: usize,
}

impl<T: Clone> RectangularRows<T> {
    pub(crate) fn try_filled(
        rows: usize,
        width: usize,
        value: T,
    ) -> Result<Self, RowBatchError<Infallible>> {
        let count = rows.checked_mul(width).ok_or(RowBatchError::CapacityOverflow)?;
        let mut cells = Vec::new();
        cells.try_reserve_exact(count).map_err(RowBatchError::Reserve)?;
        cells.resize(count, value);
        Ok(Self { cells, rows, width })
    }
}

impl<T> RectangularRows<T> {
    #[inline]
    fn range(&self, row: usize) -> Range<usize> {
        assert!(row < self.rows, "row index out of bounds");
        let start = row * self.width;
        start..start + self.width
    }

    #[cfg(test)]
    pub(crate) fn cells(&self) -> &[T] {
        &self.cells
    }
}

impl<T> Index<usize> for RectangularRows<T> {
    type Output = [T];

    #[inline]
    fn index(&self, row: usize) -> &[T] {
        &self.cells[self.range(row)]
    }
}

impl<T> RectangularRows<T> {
    #[inline]
    pub(crate) fn set(&mut self, row: usize, col: usize, value: T) {
        assert!(row < self.rows && col < self.width, "matrix index out of bounds");
        self.cells[row * self.width + col] = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filled_shape_has_exact_boundaries_and_rejects_overflow() {
        let empty = RectangularRows::try_filled(0, 3, 7_u8).unwrap();
        assert_eq!((empty.rows, empty.cells().len()), (0, 0));
        let empty_rows = RectangularRows::try_filled(3, 0, 7_u8).unwrap();
        assert_eq!((empty_rows.rows, empty_rows.cells().len()), (3, 0));
        assert_eq!(empty_rows[2].len(), 0);
        let mut batch = RectangularRows::try_filled(3, 2, 7_u8).unwrap();
        batch.set(1, 0, 8);
        assert_eq!(batch.cells(), &[7, 7, 8, 7, 7, 7]);
        assert!(matches!(
            RectangularRows::try_filled(usize::MAX, 2, 0_u8),
            Err(RowBatchError::CapacityOverflow)
        ));
    }
}
