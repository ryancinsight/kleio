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

fn cosine_similarity(a: &[f32], b: &[f32]) -> Result<f32, VectorError> {
    match crate::core::vector::similarity::cosine_similarity(a, b) {
        Ok(score) => Ok(score),
        Err(crate::core::common::OxidbError::VectorMagnitudeZero) => Ok(0.0),
        Err(crate::core::common::OxidbError::VectorDimensionMismatch { .. }) => {
            Err(VectorError::DimensionMismatch)
        }
        Err(_) => Err(VectorError::InvalidOperation),
    }
}

fn top_k_similarity<'a, T, I, D>(
    query: &[f32],
    vectors: I,
    k: usize,
    mut data_at: D,
) -> Result<Vec<SimilarityResult<T>>, VectorError>
where
    I: Iterator<Item = &'a [f32]>,
    D: FnMut(usize) -> Option<T>,
{
    // Score into (index, similarity) first so we only clone data for the top-k winners.
    let mut scored: Vec<(usize, f32)> = vectors
        .enumerate()
        .map(|(idx, vector)| Ok((idx, cosine_similarity(query, vector)?)))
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
        .map(|(idx, similarity)| SimilarityResult { index: idx, similarity, data: data_at(idx) })
        .collect())
}

/// High-performance similarity search for database operations
/// Delegates cosine similarity to [`crate::core::vector::similarity::cosine_similarity`].
pub fn similarity_search<T: DatabaseValue>(
    query: &[f32],
    database: &VectorIndex<T>,
    k: usize,
) -> Result<Vec<SimilarityResult<T>>, VectorError> {
    if query.len() != database.dimension() {
        return Err(VectorError::DimensionMismatch);
    }

    top_k_similarity(query, database.vectors().iter(), k, |idx| database.data(idx).cloned())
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

/// Parallel bulk processing using Moirai's adaptive data-parallel runtime over
/// the shared `hermes-simd` cosine kernel.
pub fn bulk_similarity_search<T: DatabaseValue>(
    queries: &[Vec<f32>],
    database: &VectorIndex<T>,
    k: usize,
) -> Result<BulkSimilarityResults<T>, VectorError> {
    use moirai_parallel::ParallelSlice;

    let batches: Vec<Result<Vec<SimilarityResult<T>>, VectorError>> =
        queries.par().map_collect(|query| similarity_search(query, database, k));
    let per_query = k.min(database.vectors().len());
    let mut entries = Vec::with_capacity(queries.len().checked_mul(per_query).unwrap_or(0));
    let mut offsets = Vec::with_capacity(queries.len() + 1);
    offsets.push(0);
    for batch in batches {
        entries.extend(batch?);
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

    top_k_similarity(query, vectors.iter().copied(), k, |idx| Some(data[idx].clone()))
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
mod tests;
