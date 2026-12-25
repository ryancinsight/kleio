//! Contiguous CSR-backed row batch for SQL `INSERT` value lists.

use std::ops::Index;

/// Contiguous row storage (`cells` + `offsets`) replacing nested `Vec<Vec<T>>` row buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowBatch<T> {
    cells: Vec<T>,
    offsets: Vec<usize>,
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
        self.cells.extend(row);
        self.offsets.push(self.cells.len());
    }

    /// Append one fallibly constructed row directly into the backing buffer.
    /// On error, any partially pushed cells from this row are rolled back.
    pub fn try_push_row<E>(
        &mut self,
        row: impl IntoIterator<Item = Result<T, E>>,
    ) -> Result<(), E> {
        let start = self.cells.len();
        for cell in row {
            match cell {
                Ok(value) => self.cells.push(value),
                Err(err) => {
                    self.cells.truncate(start);
                    return Err(err);
                }
            }
        }
        self.offsets.push(self.cells.len());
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
}
