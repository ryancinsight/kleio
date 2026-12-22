use crate::core::common::OxidbError;
use crate::core::execution::{ExecutionOperator, Tuple};

/// Project an already hydrated SQL tuple using the same schema indices as
/// the streaming operator. Empty indices preserve the all-column tuple.
pub(crate) fn project_tuple(tuple: Tuple, indices: &[usize]) -> Result<Tuple, OxidbError> {
    if indices.is_empty() {
        return Ok(tuple);
    }
    let mut projected_tuple = Vec::with_capacity(indices.len());
    for &index in indices {
        if index < tuple.len() {
            projected_tuple.push(tuple[index].clone());
        } else {
            return Err(OxidbError::Internal(format!(
                "Projection index {} out of bounds for tuple length {}",
                index,
                tuple.len()
            )));
        }
    }
    Ok(projected_tuple)
}

pub struct ProjectOperator {
    /// The input operator that provides tuples to project.
    input: Box<dyn ExecutionOperator + Send + Sync>,
    /// A list of column indices to select from the input tuples.
    /// If empty, all columns from the input are projected.
    column_indices: Vec<usize>,
}

impl ProjectOperator {
    #[must_use]
    pub fn new(
        input: Box<dyn ExecutionOperator + Send + Sync>,
        column_indices: Vec<usize>,
    ) -> Self {
        Self { input, column_indices }
    }
}

impl ExecutionOperator for ProjectOperator {
    fn execute(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = Result<Tuple, OxidbError>> + Send + Sync>, OxidbError> {
        // Changed
        let input_iter = self.input.execute()?;

        if self.column_indices.is_empty() {
            // Special case: empty column_indices means project all (pass through)
            // This is a simplification for SELECT * where indices are not predetermined.
            Ok(Box::new(input_iter))
        } else {
            let indices_clone = self.column_indices.clone();
            let iterator = input_iter.map(move |tuple_result| {
                tuple_result.and_then(|tuple| project_tuple(tuple, &indices_clone))
            });
            Ok(Box::new(iterator))
        }
    }
}
