//! Stable grouping of input positions into one contiguous ragged index batch.
use super::{RowBatch, RowBatchError};
use std::convert::Infallible;

impl RowBatch<usize> {
    /// Group input indices by assigned group index while preserving input order
    /// inside each group. The group sizes and assignments must agree exactly.
    pub(crate) fn try_grouped_indices(
        mut ids: Vec<usize>,
        mut counts: Vec<usize>,
    ) -> Result<Self, RowBatchError<Infallible>> {
        if counts.len() == 1 {
            if counts[0] != ids.len() || ids.iter().any(|&id| id != 0) {
                return Err(RowBatchError::LimitExceeded);
            }
            // No scatter buffer is needed when every input belongs to one group.
            let mut batch = Self::try_with_capacity(1, 0)?;
            for (index, id) in ids.iter_mut().enumerate() {
                *id = index;
            }
            batch.offsets.push(ids.len());
            batch.cells = ids;
            return Ok(batch);
        }
        let mut batch = Self::try_with_capacity(counts.len(), ids.len())?;
        let mut end = 0_usize;
        for count in &mut counts {
            let start = end;
            end = end.checked_add(*count).ok_or(RowBatchError::CapacityOverflow)?;
            if end > ids.len() {
                return Err(RowBatchError::TooManyCells);
            }
            batch.offsets.push(end);
            *count = start;
        }
        if end != ids.len() {
            return Err(RowBatchError::TooFewCells);
        }
        batch.cells.resize(end, 0);
        for (index, id) in ids.into_iter().enumerate() {
            let cursor = counts.get_mut(id).ok_or(RowBatchError::LimitExceeded)?;
            if *cursor >= batch.offsets[id + 1] {
                return Err(RowBatchError::TooManyCells);
            }
            batch.cells[*cursor] = index;
            *cursor += 1;
        }
        Ok(batch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_grouping_preserves_group_and_input_order() {
        let grouped = RowBatch::try_grouped_indices(vec![2, 0, 2, 1, 0], vec![2, 1, 2]).unwrap();
        assert_eq!(&grouped[0], &[1, 4]);
        assert_eq!(&grouped[1], &[3]);
        assert_eq!(&grouped[2], &[0, 2]);
        let one = RowBatch::try_grouped_indices(vec![0, 0, 0], vec![3]).unwrap();
        assert_eq!(&one[0], &[0, 1, 2]);
        let empty = RowBatch::try_grouped_indices(vec![], vec![0, 0]).unwrap();
        assert_eq!(empty.len(), 2);
        assert_eq!(empty[0].len(), 0);
        assert_eq!(empty[1].len(), 0);
    }

    #[test]
    fn group_size_and_assignment_mismatches_are_rejected() {
        for (ids, counts) in [
            (vec![0, 0], vec![1]),
            (vec![1], vec![1]),
            (vec![0, 2], vec![1, 1]),
            (vec![0, 0], vec![1, 1]),
            (vec![0], vec![0, 0]),
            (vec![], vec![usize::MAX, 1]),
        ] {
            assert!(RowBatch::try_grouped_indices(ids, counts).is_err());
        }
    }
}
