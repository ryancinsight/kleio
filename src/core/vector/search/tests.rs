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
    assert!(similarity > 0.9);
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

    index.add(vec![1.0, 0.0, 0.0], TestValue("x-axis".to_string())).unwrap();
    index.add(vec![0.0, 1.0, 0.0], TestValue("y-axis".to_string())).unwrap();
    index.add(vec![0.0, 0.0, 1.0], TestValue("z-axis".to_string())).unwrap();

    let query = vec![0.9, 0.1, 0.0];
    let results = similarity_search(&query, &index, 2).unwrap();

    assert_eq!(results.len(), 2);
    assert!(results[0].similarity > results[1].similarity);
}

#[test]
fn test_bulk_similarity_search() {
    let mut index = VectorIndex::new(2);

    index.add(vec![1.0, 0.0], TestValue("x".to_string())).unwrap();
    index.add(vec![0.0, 1.0], TestValue("y".to_string())).unwrap();

    let queries = vec![vec![1.0, 0.1], vec![0.1, 1.0]];

    let results = bulk_similarity_search(&queries, &index, 1).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].len(), 1);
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
    assert!(results[0].similarity > 0.9);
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
    let data: Vec<f32> = (0..1000).map(|i| i as f32).collect();
    let chunks: Vec<&[f32]> = data.chunks(100).collect();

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

#[test]
fn test_similarity_search_cached_norms_extreme_zero_and_k_zero() {
    // 1. k == 0 and empty index still validate dimensions.
    let mut empty = VectorIndex::<TestValue>::new(3);
    assert!(matches!(
        similarity_search(&[1.0, 2.0], &empty, 0),
        Err(VectorError::DimensionMismatch)
    ));
    assert!(similarity_search(&[1.0, 2.0, 3.0], &empty, 5).unwrap().is_empty());

    empty.add(vec![1.0, 0.0, 0.0], TestValue("x".to_string())).unwrap();
    assert!(similarity_search(&[1.0, 0.0, 0.0], &empty, 0).unwrap().is_empty());

    // 2. Mix of normal, zero, overflow-magnitude (~1e20), and subnormal-square (~1e-25) vectors.
    let mut index = VectorIndex::new(4);
    let raw = [
        (vec![0.0, 0.0, 0.0, 0.0], "zero"),
        (vec![1.0e20, 1.0e20, 0.0, 0.0], "big"),
        (vec![1.0e-25, 1.0e-25, 0.0, 0.0], "tiny"),
        (vec![0.0, 0.0, 3.0, 4.0], "orth"),
        (vec![2.0, 2.0, 0.0, 0.0], "normal"),
    ];
    for (v, label) in &raw {
        index.add(v.clone(), TestValue((*label).to_string())).unwrap();
    }

    let slices: Vec<&[f32]> = raw.iter().map(|(v, _)| v.as_slice()).collect();
    let labels: Vec<TestValue> = raw.iter().map(|(_, l)| TestValue((*l).to_string())).collect();

    for query in [
        vec![1.0_f32, 1.0, 0.0, 0.0],
        vec![1.0e20_f32, 1.0e20, 0.0, 0.0],
        vec![1.0e-25_f32, 1.0e-25, 0.0, 0.0],
        vec![0.0_f32, 0.0, 0.0, 0.0],
    ] {
        let indexed = similarity_search(&query, &index, 5).unwrap();
        let uncached = slice_based_search(&query, &slices, &labels, 5).unwrap();
        assert_eq!(indexed.len(), uncached.len());
        for (a, b) in indexed.iter().zip(&uncached) {
            assert!(
                (a.similarity - b.similarity).abs() < 1e-6,
                "query={query:?}: indexed={} vs uncached={}",
                a.similarity,
                b.similarity
            );
        }
    }
}
