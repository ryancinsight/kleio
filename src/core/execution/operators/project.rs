use crate::core::common::OxidbError;
use crate::core::execution::{ExecutionOperator, Tuple};
use crate::core::types::DataType;
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Clone, Copy)]
struct ProjectedColumn {
    index: usize,
    last_use: bool,
}

#[derive(Clone)]
enum ProjectionKind {
    All,
    Prefix(usize),
    Single(usize),
    Explicit { columns: Arc<[ProjectedColumn]>, max_index: usize },
}

/// Resolve ownership once per projection, independent of the number of rows.
/// Repeated columns clone only until their final occurrence, which owns the
/// original value. The empty-index convention still means all columns.
#[derive(Clone)]
pub(crate) struct ProjectionPlan {
    kind: ProjectionKind,
}

fn invalid_index(index: usize, width: usize) -> OxidbError {
    OxidbError::Internal(format!("Projection index {index} out of bounds for tuple length {width}"))
}

impl ProjectionPlan {
    pub(crate) fn new(indices: Vec<usize>) -> Self {
        let kind = if indices.is_empty() {
            ProjectionKind::All
        } else if indices.iter().copied().eq(0..indices.len()) {
            ProjectionKind::Prefix(indices.len())
        } else if let [index] = indices.as_slice() {
            ProjectionKind::Single(*index)
        } else {
            let max_index = *indices.iter().max().expect("nonempty projection");
            let ascending_unique = indices.windows(2).all(|pair| pair[0] < pair[1]);
            let mut seen = HashSet::new();
            let mut columns: Vec<_> = indices
                .into_iter()
                .rev()
                .map(|index| ProjectedColumn {
                    index,
                    last_use: ascending_unique || seen.insert(index),
                })
                .collect();
            columns.reverse();
            ProjectionKind::Explicit { columns: columns.into(), max_index }
        };
        Self { kind }
    }

    fn is_all(&self) -> bool {
        matches!(self.kind, ProjectionKind::All)
    }

    /// Consume a hydrated tuple, preserving projected order and exact values.
    /// Bounds are checked against every actual tuple before taking ownership.
    pub(crate) fn project(&self, mut tuple: Tuple) -> Result<Tuple, OxidbError> {
        match &self.kind {
            ProjectionKind::All => Ok(tuple),
            ProjectionKind::Prefix(width) => {
                if *width > tuple.len() {
                    return Err(invalid_index(tuple.len(), tuple.len()));
                }
                if *width == tuple.len() {
                    return Ok(tuple);
                }
                // A narrow result need not retain the full input row allocation.
                let mut result = Vec::with_capacity(*width);
                result.extend(tuple.into_iter().take(*width));
                Ok(result)
            }
            ProjectionKind::Single(index) => {
                if *index >= tuple.len() {
                    return Err(invalid_index(*index, tuple.len()));
                }
                Ok(vec![tuple.swap_remove(*index)])
            }
            ProjectionKind::Explicit { columns, max_index } => {
                if *max_index >= tuple.len() {
                    let index = columns
                        .iter()
                        .find(|column| column.index >= tuple.len())
                        .expect("maximum index is out of bounds")
                        .index;
                    return Err(invalid_index(index, tuple.len()));
                }
                let mut result = Vec::with_capacity(columns.len());
                for column in columns.iter() {
                    let value = &mut tuple[column.index];
                    result.push(if column.last_use {
                        std::mem::replace(value, DataType::Null)
                    } else {
                        value.clone()
                    });
                }
                Ok(result)
            }
        }
    }
}

pub struct ProjectOperator {
    input: Box<dyn ExecutionOperator + Send + Sync>,
    projection: ProjectionPlan,
}

impl ProjectOperator {
    #[must_use]
    pub fn new(
        input: Box<dyn ExecutionOperator + Send + Sync>,
        column_indices: Vec<usize>,
    ) -> Self {
        Self { input, projection: ProjectionPlan::new(column_indices) }
    }
}

impl ExecutionOperator for ProjectOperator {
    fn execute(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = Result<Tuple, OxidbError>> + Send + Sync>, OxidbError> {
        let input_iter = self.input.execute()?;
        if self.projection.is_all() {
            Ok(input_iter)
        } else {
            let projection = self.projection.clone();
            Ok(Box::new(
                input_iter.map(move |result| result.and_then(|tuple| projection.project(tuple))),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::common::types::Decimal;
    use crate::core::types::{JsonSafeMap, JsonValue};
    use std::collections::HashMap;

    fn text_ptr(value: &DataType) -> *const u8 {
        let DataType::String(text) = value else { panic!("expected text") };
        text.as_ptr()
    }

    fn map_ptr(value: &DataType) -> *const u8 {
        let DataType::Map(map) = value else { panic!("expected map") };
        text_ptr(&map.0[b"payload".as_slice()])
    }

    fn json_ptr(value: &DataType) -> *const u8 {
        let DataType::JsonBlob(json) = value else { panic!("expected JSON") };
        json.0["text"].as_str().unwrap().as_ptr()
    }

    #[test]
    fn moves_heap_payloads_at_last_use_and_clones_only_duplicates() {
        let decimal = Decimal::from_coefficient(12500, 4).unwrap();
        let tuple = vec![
            DataType::String("a".repeat(512)),
            DataType::Map(JsonSafeMap(HashMap::from([(
                b"payload".to_vec(),
                DataType::String("b".repeat(512)),
            )]))),
            DataType::JsonBlob(JsonValue(serde_json::json!({"text": "c".repeat(512)}))),
            DataType::Null,
            DataType::Decimal(decimal),
        ];
        let pointers = [text_ptr(&tuple[0]), map_ptr(&tuple[1]), json_ptr(&tuple[2])];
        let indices = [2, 0, 1, 4, 2, 0, 1, 3];
        // Independent non-consuming reference, preserving duplicate order.
        let expected: Vec<_> = indices.iter().map(|&index| tuple[index].clone()).collect();
        let projected = ProjectionPlan::new(indices.to_vec()).project(tuple).unwrap();
        assert_eq!(projected, expected);
        let DataType::Decimal(exact) = &projected[3] else { panic!("expected Decimal") };
        assert_eq!((exact.coefficient(), exact.scale()), (12_500, 4));
        assert_eq!(
            [text_ptr(&projected[5]), map_ptr(&projected[6]), json_ptr(&projected[4])],
            pointers
        );
        assert_ne!(text_ptr(&projected[1]), pointers[0]);
        assert_ne!(map_ptr(&projected[2]), pointers[1]);
        assert_ne!(json_ptr(&projected[0]), pointers[2]);
        assert_eq!(projected[7], DataType::Null);
    }

    #[test]
    fn all_identity_prefix_and_single_projection_preserve_owned_values() {
        assert!(ProjectionPlan::new(vec![]).project(vec![]).unwrap().is_empty());
        for indices in [vec![], vec![0, 1]] {
            let tuple = vec![DataType::String("a".repeat(256)), DataType::Integer(7)];
            let ptr = tuple.as_ptr();
            let result = ProjectionPlan::new(indices).project(tuple).unwrap();
            assert_eq!(result.as_ptr(), ptr);
            assert_eq!(result.len(), 2);
        }
        for indices in [vec![0], vec![1]] {
            let tuple = vec![DataType::String("a".repeat(256)), DataType::String("b".repeat(256))];
            let ptr = text_ptr(&tuple[indices[0]]);
            let expected = tuple[indices[0]].clone();
            let result = ProjectionPlan::new(indices).project(tuple).unwrap();
            assert_eq!(result, [expected]);
            assert_eq!(text_ptr(&result[0]), ptr);
            assert_eq!(result.capacity(), 1);
        }
    }

    #[test]
    fn unique_nonprefix_columns_move_in_ascending_or_reversed_order() {
        for indices in [vec![1, 2], vec![2, 1]] {
            let tuple =
                (0..3).map(|i| DataType::String(i.to_string().repeat(256))).collect::<Vec<_>>();
            let pointers: Vec<_> = indices.iter().map(|&i| text_ptr(&tuple[i])).collect();
            let expected: Vec<_> = indices.iter().map(|&i| tuple[i].clone()).collect();
            let result = ProjectionPlan::new(indices).project(tuple).unwrap();
            assert_eq!(result, expected);
            assert_eq!(result.iter().map(text_ptr).collect::<Vec<_>>(), pointers);
            assert_eq!(result.capacity(), 2);
        }
    }

    #[test]
    fn invalid_indexes_return_first_original_error_even_on_reused_plan() {
        for index in [0, 1, usize::MAX] {
            assert!(matches!(ProjectionPlan::new(vec![index]).project(vec![]),
                Err(OxidbError::Internal(message)) if
                message == format!("Projection index {index} out of bounds for tuple length 0")));
        }
        let plan = ProjectionPlan::new(vec![1, 4, usize::MAX, 0]);
        for tuple in [vec![DataType::Null; 2], vec![DataType::Null; 5]] {
            let expected = if tuple.len() == 2 { 4 } else { usize::MAX };
            let width = tuple.len();
            let error = plan.project(tuple).unwrap_err();
            assert!(matches!(error, OxidbError::Internal(message) if
                message == format!("Projection index {expected} out of bounds for tuple length {width}")));
        }
        for indices in [vec![0, 1], vec![usize::MAX]] {
            let bad = *indices.last().unwrap();
            let error = ProjectionPlan::new(indices).project(vec![DataType::Null]).unwrap_err();
            assert!(matches!(error, OxidbError::Internal(message) if
                message == format!("Projection index {bad} out of bounds for tuple length 1")));
        }
    }
}
