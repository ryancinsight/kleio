//! High-performance database operations with vectorized processing
//!
//! This module demonstrates the adaptation of physics simulation requirements
//! to database engineering, focusing on vectorized operations for bulk data processing.
//! Uses safe Rust with iterator optimizations for LLVM auto-vectorization.

/// Generic trait for database values that support vectorized operations
pub trait DatabaseValue: Clone + PartialEq + Send + Sync {
    /// Serialize the value to bytes
    ///
    /// # Errors
    /// Returns error if serialization fails
    fn serialize(&self) -> Result<Vec<u8>, SerializationError>;

    /// Deserialize the value from bytes
    ///
    /// # Errors
    /// Returns error if deserialization fails
    fn deserialize(data: &[u8]) -> Result<Self, SerializationError>;
}

/// Serialization error types
#[derive(Debug, Clone)]
pub enum SerializationError {
    InvalidFormat,
    BufferTooSmall,
    UnsupportedType,
}

impl std::fmt::Display for SerializationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SerializationError::InvalidFormat => write!(f, "Invalid format"),
            SerializationError::BufferTooSmall => write!(f, "Buffer too small"),
            SerializationError::UnsupportedType => write!(f, "Unsupported type"),
        }
    }
}

impl std::error::Error for SerializationError {}

fn cmp_similarity_desc(a: f32, b: f32) -> std::cmp::Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater, // NaN sorts last
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => b.total_cmp(&a),
    }
}

/// High-performance vectorized similarity search for database operations
/// Uses safe Rust with iterator optimizations for LLVM auto-vectorization
pub fn similarity_search<T: DatabaseValue>(
    query: &[f32],
    database: &VectorIndex<T>,
    k: usize,
) -> Result<Vec<SimilarityResult<T>>, VectorError> {
    if query.len() != database.dimension() {
        return Err(VectorError::DimensionMismatch);
    }

    // Score into (index, similarity) first so we only clone data for the top-k winners.
    let mut scored: Vec<(usize, f32)> = database
        .vectors()
        .iter()
        .enumerate()
        .map(|(idx, vector)| Ok((idx, cosine_similarity_vectorized(query, vector)?)))
        .collect::<Result<Vec<_>, VectorError>>()?;

    let take_k = k.min(scored.len());
    if take_k < scored.len() && take_k > 0 {
        scored.select_nth_unstable_by(take_k, |a, b| cmp_similarity_desc(a.1, b.1));
        scored.truncate(take_k);
    } else if take_k == 0 {
        scored.clear();
    }
    scored.sort_unstable_by(|a, b| cmp_similarity_desc(a.1, b.1));

    Ok(scored
        .into_iter()
        .map(|(idx, similarity)| SimilarityResult {
            index: idx,
            similarity,
            data: database.data(idx).cloned(),
        })
        .collect())
}

/// Vectorized cosine similarity using iterator patterns for LLVM optimization
/// This approach allows LLVM to auto-vectorize the operations safely
fn cosine_similarity_vectorized(a: &[f32], b: &[f32]) -> Result<f32, VectorError> {
    if a.len() != b.len() {
        return Err(VectorError::DimensionMismatch);
    }

    // Use iterator patterns that LLVM can auto-vectorize
    let (dot_product, norm_a_sq, norm_b_sq) = a
        .iter()
        .zip(b.iter())
        .map(|(&ai, &bi)| (ai * bi, ai * ai, bi * bi))
        .fold((0.0f32, 0.0f32, 0.0f32), |(dot, norm_a, norm_b), (d, na, nb)| {
            (dot + d, norm_a + na, norm_b + nb)
        });

    if norm_a_sq.is_finite()
        && norm_b_sq.is_finite()
        && dot_product.is_finite()
        && norm_a_sq > 0.0
        && norm_b_sq > 0.0
    {
        let magnitude = norm_a_sq.sqrt() * norm_b_sq.sqrt();
        if magnitude > 0.0 && magnitude.is_finite() {
            return Ok(dot_product / magnitude);
        }
    }

    // Fall back to f64 accumulation when f32 squares overflow to inf or underflow to 0.
    let (dot_f64, norm_a_f64, norm_b_f64) =
        a.iter().zip(b.iter()).fold((0.0f64, 0.0f64, 0.0f64), |(dot, na, nb), (&ai, &bi)| {
            let af = f64::from(ai);
            let bf = f64::from(bi);
            (dot + af * bf, na + af * af, nb + bf * bf)
        });
    let magnitude = norm_a_f64.sqrt() * norm_b_f64.sqrt();
    if magnitude == 0.0 {
        Ok(0.0)
    } else {
        Ok((dot_f64 / magnitude) as f32)
    }
}

/// Flat CSR-backed result sets for [`bulk_similarity_search`].
#[derive(Debug, Clone)]
pub struct BulkSimilarityResults<T> {
    entries: Vec<SimilarityResult<T>>,
    offsets: Vec<usize>,
}

impl<T> BulkSimilarityResults<T> {
    /// Number of query result sets.
    #[must_use]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// Whether there are no query result sets.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Borrow the results for query `index`.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&[SimilarityResult<T>]> {
        let start = *self.offsets.get(index)?;
        let end = *self.offsets.get(index + 1)?;
        Some(&self.entries[start..end])
    }
}

impl<T> std::ops::Index<usize> for BulkSimilarityResults<T> {
    type Output = [SimilarityResult<T>];

    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("query result index out of bounds")
    }
}

/// Parallel bulk processing using iterator patterns
/// Processes multiple similarity comparisons in parallel
pub fn bulk_similarity_search<T: DatabaseValue>(
    queries: &[Vec<f32>],
    database: &VectorIndex<T>,
    k: usize,
) -> Result<BulkSimilarityResults<T>, VectorError> {
    let per_query = k.min(database.vectors().len());
    let mut entries = Vec::with_capacity(queries.len().checked_mul(per_query).unwrap_or(0));
    let mut offsets = Vec::with_capacity(queries.len() + 1);
    offsets.push(0);
    for query in queries {
        entries.extend(similarity_search(query, database, k)?);
        offsets.push(entries.len());
    }
    Ok(BulkSimilarityResults { entries, offsets })
}

/// Zero-copy slice-based operations for efficient data access
pub fn slice_based_search<T: DatabaseValue>(
    query: &[f32],
    vectors: &[&[f32]], // Slice of slices for zero-copy
    data: &[T],
    k: usize,
) -> Result<Vec<SimilarityResult<T>>, VectorError> {
    if vectors.len() != data.len() {
        return Err(VectorError::InvalidOperation);
    }

    let mut scored: Vec<(usize, f32)> = vectors
        .iter()
        .enumerate()
        .map(|(idx, vector)| Ok((idx, cosine_similarity_vectorized(query, vector)?)))
        .collect::<Result<Vec<_>, VectorError>>()?;

    let take_k = k.min(scored.len());
    if take_k < scored.len() && take_k > 0 {
        scored.select_nth_unstable_by(take_k, |a, b| cmp_similarity_desc(a.1, b.1));
        scored.truncate(take_k);
    } else if take_k == 0 {
        scored.clear();
    }
    scored.sort_unstable_by(|a, b| cmp_similarity_desc(a.1, b.1));

    Ok(scored
        .into_iter()
        .map(|(idx, similarity)| SimilarityResult {
            index: idx,
            similarity,
            data: Some(data[idx].clone()),
        })
        .collect())
}

/// Batch operations with iterator pipelines for LLVM optimization
pub fn batch_vector_operations<T: DatabaseValue>(
    operations: &[VectorOperation<T>],
    database: &mut VectorIndex<T>,
) -> Result<Vec<OperationResult>, VectorError> {
    operations
        .iter()
        .map(|op| match op {
            VectorOperation::Add { vector, data } => {
                database.add(vector.clone(), data.clone()).map(|_| OperationResult::Success)
            }
            VectorOperation::Search { query, k } => similarity_search(query, database, *k)
                .map(|results| OperationResult::SearchResults(results.len())),
        })
        .collect()
}

/// Vector operations for batch processing
#[derive(Debug, Clone)]
pub enum VectorOperation<T: DatabaseValue> {
    Add { vector: Vec<f32>, data: T },
    Search { query: Vec<f32>, k: usize },
}

/// Operation results
#[derive(Debug, Clone)]
pub enum OperationResult {
    Success,
    SearchResults(usize),
}

/// Borrowed view over fixed-dimension vectors stored contiguously in [`VectorIndex`].
#[derive(Debug, Clone, Copy)]
pub struct VectorSlices<'a> {
    data: &'a [f32],
    dimension: usize,
    count: usize,
}

impl<'a> VectorSlices<'a> {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[must_use]
    pub fn get(&self, index: usize) -> Option<&'a [f32]> {
        if index >= self.count {
            return None;
        }
        let start = index * self.dimension;
        Some(&self.data[start..start + self.dimension])
    }

    pub fn iter(&self) -> impl Iterator<Item = &'a [f32]> {
        let data = self.data;
        let dimension = self.dimension;
        (0..self.count).map(move |i| {
            let start = i * dimension;
            &data[start..start + dimension]
        })
    }
}

/// Vector index for efficient similarity search backed by a flat contiguous buffer.
pub struct VectorIndex<T: DatabaseValue> {
    vectors: Vec<f32>,
    data: Vec<T>,
    dimension: usize,
}

impl<T: DatabaseValue> VectorIndex<T> {
    /// Create a new vector index
    pub fn new(dimension: usize) -> Self {
        Self { vectors: Vec::new(), data: Vec::new(), dimension }
    }

    /// Add a vector with associated data
    pub fn add(&mut self, vector: Vec<f32>, data: T) -> Result<(), VectorError> {
        if vector.len() != self.dimension {
            return Err(VectorError::DimensionMismatch);
        }
        self.vectors.extend_from_slice(&vector);
        self.data.push(data);
        Ok(())
    }

    /// Get the dimension of vectors in this index
    pub fn dimension(&self) -> usize {
        self.dimension
    }

    /// Get a borrowed view over all stored vectors
    pub fn vectors(&self) -> VectorSlices<'_> {
        VectorSlices { data: &self.vectors, dimension: self.dimension, count: self.data.len() }
    }

    /// Get data at index
    pub fn data(&self, index: usize) -> Option<&T> {
        self.data.get(index)
    }

    /// Reserve capacity for efficient bulk loading
    pub fn reserve(&mut self, additional: usize) {
        self.vectors.reserve(additional.saturating_mul(self.dimension));
        self.data.reserve(additional);
    }

    /// Bulk load vectors with iterator pipeline
    pub fn bulk_load<I>(&mut self, items: I) -> Result<usize, VectorError>
    where
        I: Iterator<Item = (Vec<f32>, T)>,
    {
        let mut count = 0;
        for (vector, data) in items {
            self.add(vector, data)?;
            count += 1;
        }
        Ok(count)
    }
}

/// Similarity search result
#[derive(Debug, Clone)]
pub struct SimilarityResult<T> {
    pub index: usize,
    pub similarity: f32,
    pub data: Option<T>,
}

/// Vector operation errors
#[derive(Debug, Clone)]
pub enum VectorError {
    DimensionMismatch,
    EmptyVector,
    InvalidOperation,
}

impl std::fmt::Display for VectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VectorError::DimensionMismatch => write!(f, "Vector dimension mismatch"),
            VectorError::EmptyVector => write!(f, "Empty vector"),
            VectorError::InvalidOperation => write!(f, "Invalid vector operation"),
        }
    }
}

impl std::error::Error for VectorError {}

/// Database constants adapted for vectorized operations
pub mod database_constants {
    /// Maximum vector dimension for optimal performance
    pub const MAX_VECTOR_DIMENSION: usize = 512;

    /// Optimal batch size for vectorized operations (cache-friendly)
    pub const OPTIMAL_BATCH_SIZE: usize = 1024;

    /// Default similarity search result count
    pub const DEFAULT_SIMILARITY_SEARCH_K: usize = 10;

    /// Recommended capacity growth factor for vector indices
    pub const CAPACITY_GROWTH_FACTOR: f32 = 1.5;
}

#[cfg(test)]
mod tests {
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
    fn test_vectorized_cosine_similarity() {
        let a = vec![1.0, 2.0, 3.0];
        let b = vec![4.0, 5.0, 6.0];

        let similarity = cosine_similarity_vectorized(&a, &b).unwrap();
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

        let result = cosine_similarity_vectorized(&a, &b);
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
        let data = vec![
            TestValue("nan".to_string()),
            TestValue("x".to_string()),
            TestValue("y".to_string()),
        ];
        let sliced = slice_based_search(&query, &vecs, &data, 3).unwrap();
        assert_eq!(sliced[0].data, Some(TestValue("x".to_string())));
        assert_eq!(sliced[1].data, Some(TestValue("y".to_string())));
        assert!(sliced[2].similarity.is_nan());
    }
}
