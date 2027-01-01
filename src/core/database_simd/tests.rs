use super::*;

// Mock DatabaseValue implementation for testing
#[derive(Debug, Clone, PartialEq)]
struct TestValue(String);

impl DatabaseValue for TestValue {
    fn serialize(&self) -> Result<Vec<u8>, SerializationError> {
        Ok(self.0.as_bytes().to_vec())
    }

    fn deserialize(data: &[u8]) -> Result<Self, SerializationError> {
        String::from_utf8(data.to_vec())
            .map(TestValue)
            .map_err(|_| SerializationError::InvalidFormat)
    }
}

#[test]
fn test_cosine_similarity() {
    let a = vec![1.0, 2.0, 3.0];
    let b = vec![4.0, 5.0, 6.0];

    let similarity = cosine_similarity(&a, &b).unwrap();
    assert!(similarity > 0.9); // Should be high similarity
}

#[test]
fn test_vector_index() {
    let mut index = VectorIndex::new(3);

    let vector1 = vec![1.0, 0.0, 0.0];
    let data1 = TestValue("first".to_string());
    index.add(vector1, data1).unwrap();

    let vector2 = vec![0.0, 1.0, 0.0];
    let data2 = TestValue("second".to_string());
    index.add(vector2, data2).unwrap();

    assert_eq!(index.vectors().len(), 2);
    assert_eq!(index.dimension(), 3);
}

#[test]
fn test_similarity_search() {
    let mut index = VectorIndex::new(3);

    // Add some test vectors
    index.add(vec![1.0, 0.0, 0.0], TestValue("x-axis".to_string())).unwrap();
    index.add(vec![0.0, 1.0, 0.0], TestValue("y-axis".to_string())).unwrap();
    index.add(vec![0.0, 0.0, 1.0], TestValue("z-axis".to_string())).unwrap();

    // Search for vector similar to x-axis
    let query = vec![0.9, 0.1, 0.0];
    let results = similarity_search(&query, &index, 2).unwrap();

    assert_eq!(results.len(), 2);
    // First result should be most similar (x-axis)
    assert!(results[0].similarity > results[1].similarity);
}

#[test]
fn test_bulk_similarity_search() {
    let mut index = VectorIndex::new(2);

    // Add test vectors
    index.add(vec![1.0, 0.0], TestValue("x".to_string())).unwrap();
    index.add(vec![0.0, 1.0], TestValue("y".to_string())).unwrap();

    // Multiple queries
    let queries = vec![
        vec![1.0, 0.1], // Similar to x
        vec![0.1, 1.0], // Similar to y
    ];

    let results = bulk_similarity_search(&queries, &index, 1).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].len(), 1); // Each query returns 1 result
    assert_eq!(results[1].len(), 1);

    let all = bulk_similarity_search(&queries, &index, usize::MAX).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].len(), 2);
    assert_eq!(all[1].len(), 2);
}

#[test]
fn test_slice_based_search() {
    let vectors = [vec![1.0, 0.0], vec![0.0, 1.0]];
    let vector_slices: Vec<&[f32]> = vectors.iter().map(|v| v.as_slice()).collect();
    let data = vec![TestValue("x".to_string()), TestValue("y".to_string())];

    let query = vec![1.0, 0.1];
    let results = slice_based_search(&query, &vector_slices, &data, 1).unwrap();

    assert_eq!(results.len(), 1);
    assert!(results[0].similarity > 0.9); // Should find x-axis vector
}

#[test]
fn test_bulk_load() {
    let mut index = VectorIndex::new(2);

    let items = vec![
        (vec![1.0, 0.0], TestValue("first".to_string())),
        (vec![0.0, 1.0], TestValue("second".to_string())),
    ];

    let count = index.bulk_load(items.into_iter()).unwrap();
    assert_eq!(count, 2);
    assert_eq!(index.vectors().len(), 2);
}

#[test]
fn test_dimension_mismatch() {
    let a = vec![1.0, 2.0];
    let b = vec![1.0, 2.0, 3.0];

    let result = cosine_similarity(&a, &b);
    assert!(matches!(result, Err(VectorError::DimensionMismatch)));
}

#[test]
fn test_database_value_serialization() {
    let value = TestValue("test data".to_string());
    let serialized = value.serialize().unwrap();
    let deserialized = TestValue::deserialize(&serialized).unwrap();
    assert_eq!(value, deserialized);
}

#[test]
fn test_iterator_optimization_patterns() {
    // Test that our iterator patterns work correctly
    let data: Vec<f32> = (0..1000).map(|i| i as f32).collect();
    let chunks: Vec<&[f32]> = data.chunks(100).collect();

    // This pattern should be auto-vectorized by LLVM
    let sum: f32 = chunks.iter().map(|chunk| chunk.iter().sum::<f32>()).sum();

    let expected: f32 = (0..1000).map(|i| i as f32).sum();
    assert!((sum - expected).abs() < 0.001);
}

#[test]
fn test_similarity_search_nan_sorts_last_without_panic() {
    let mut index = VectorIndex::new(2);
    index.add(vec![f32::NAN, 0.0], TestValue("nan1".to_string())).unwrap();
    index.add(vec![1.0, 0.0], TestValue("x".to_string())).unwrap();
    index.add(vec![0.0, f32::NAN], TestValue("nan2".to_string())).unwrap();
    index.add(vec![0.0, 1.0], TestValue("y".to_string())).unwrap();

    let query = vec![1.0, 0.0];
    let results = similarity_search(&query, &index, 4).unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(results[0].data, Some(TestValue("x".to_string())));
    assert_eq!(results[1].data, Some(TestValue("y".to_string())));
    assert!(results[2].similarity.is_nan());
    assert!(results[3].similarity.is_nan());

    let vecs = [[f32::NAN, 0.0].as_slice(), [1.0, 0.0].as_slice(), [0.0, 1.0].as_slice()];
    let data =
        vec![TestValue("nan".to_string()), TestValue("x".to_string()), TestValue("y".to_string())];
    let sliced = slice_based_search(&query, &vecs, &data, 3).unwrap();
    assert_eq!(sliced[0].data, Some(TestValue("x".to_string())));
    assert_eq!(sliced[1].data, Some(TestValue("y".to_string())));
    assert!(sliced[2].similarity.is_nan());
}
