//! Contiguous flat-buffer vector index and top-k similarity search.
//!
//! Built directly on [`crate::core::vector::similarity`] (`hermes-simd`) and
//! `moirai-parallel` for adaptive bulk query fan-out.

/// Generic trait for database values that support indexed vector search payloads.
pub trait DatabaseValue: Clone + PartialEq + Send + Sync {
    /// Serialize the value to bytes.
    ///
    /// # Errors
    /// Returns error if serialization fails.
    fn serialize(&self) -> Result<Vec<u8>, SerializationError>;

    /// Deserialize the value from bytes.
    ///
    /// # Errors
    /// Returns error if deserialization fails.
    fn deserialize(data: &[u8]) -> Result<Self, SerializationError>;
}

/// Serialization error types.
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

fn map_cosine_result(
    res: Result<f32, crate::core::common::OxidbError>,
) -> Result<f32, VectorError> {
    match res {
        Ok(score) => Ok(score),
        Err(crate::core::common::OxidbError::VectorMagnitudeZero) => Ok(0.0),
        Err(crate::core::common::OxidbError::VectorDimensionMismatch { .. }) => {
            Err(VectorError::DimensionMismatch)
        }
        Err(_) => Err(VectorError::InvalidOperation),
    }
}

#[cfg(test)]
fn cosine_similarity(a: &[f32], b: &[f32]) -> Result<f32, VectorError> {
    map_cosine_result(crate::core::vector::similarity::cosine_similarity(a, b))
}

fn select_top_k<T, D>(
    mut scored: Vec<(usize, f32)>,
    k: usize,
    mut data_at: D,
) -> Vec<SimilarityResult<T>>
where
    D: FnMut(usize) -> Option<T>,
{
    let take_k = k.min(scored.len());
    if take_k < scored.len() && take_k > 0 {
        scored.select_nth_unstable_by(take_k, |a, b| cmp_similarity_desc(a.1, b.1));
        scored.truncate(take_k);
    } else if take_k == 0 {
        scored.clear();
    }
    scored.sort_unstable_by(|a, b| cmp_similarity_desc(a.1, b.1));

    scored
        .into_iter()
        .map(|(idx, similarity)| SimilarityResult { index: idx, similarity, data: data_at(idx) })
        .collect()
}

fn top_k_similarity<'a, T, I, D>(
    query: &[f32],
    vectors: I,
    k: usize,
    data_at: D,
) -> Result<Vec<SimilarityResult<T>>, VectorError>
where
    I: Iterator<Item = &'a [f32]>,
    D: FnMut(usize) -> Option<T>,
{
    let prepared = crate::core::vector::similarity::PreparedCosineQuery::new(query);
    // Score into (index, similarity) first so we only clone data for the top-k winners.
    let scored: Vec<(usize, f32)> = vectors
        .enumerate()
        .map(|(idx, vector)| Ok((idx, map_cosine_result(prepared.similarity(vector))?)))
        .collect::<Result<Vec<_>, VectorError>>()?;

    Ok(select_top_k(scored, k, data_at))
}

/// High-performance similarity search over a flat contiguous [`VectorIndex`].
/// Precomputes the query L2 norm once via [`crate::core::vector::similarity::PreparedCosineQuery`]
/// and reuses cached candidate norms stored on [`VectorIndex`].
pub fn similarity_search<T: DatabaseValue>(
    query: &[f32],
    database: &VectorIndex<T>,
    k: usize,
) -> Result<Vec<SimilarityResult<T>>, VectorError> {
    if query.len() != database.dimension() {
        return Err(VectorError::DimensionMismatch);
    }
    if k == 0 || database.data.is_empty() {
        return Ok(Vec::new());
    }

    let prepared = crate::core::vector::similarity::PreparedCosineQuery::new(query);
    let mut scored = Vec::with_capacity(database.data.len());
    for (idx, (vector, &cached_norm)) in
        database.vectors().iter().zip(database.norms.iter()).enumerate()
    {
        let norm_opt = (cached_norm > 0.0).then_some(cached_norm);
        let sim = map_cosine_result(prepared.similarity_with_norm(vector, norm_opt))?;
        scored.push((idx, sim));
    }

    Ok(select_top_k(scored, k, |idx| database.data(idx).cloned()))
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

/// Parallel bulk similarity search using Moirai's adaptive data-parallel runtime
/// over the shared `hermes-simd` cosine kernel.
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

/// Zero-copy slice-based similarity search.
pub fn slice_based_search<T: DatabaseValue>(
    query: &[f32],
    vectors: &[&[f32]],
    data: &[T],
    k: usize,
) -> Result<Vec<SimilarityResult<T>>, VectorError> {
    if vectors.len() != data.len() {
        return Err(VectorError::InvalidOperation);
    }

    top_k_similarity(query, vectors.iter().copied(), k, |idx| Some(data[idx].clone()))
}

/// Batch vector index operations.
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

/// Vector operations for batch processing.
#[derive(Debug, Clone)]
pub enum VectorOperation<T: DatabaseValue> {
    Add { vector: Vec<f32>, data: T },
    Search { query: Vec<f32>, k: usize },
}

/// Operation results.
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
    /// Cached finite positive L2 norms for each vector (`0.0` sentinel triggers f64/zero fallback).
    norms: Vec<f32>,
    data: Vec<T>,
    dimension: usize,
}

impl<T: DatabaseValue> VectorIndex<T> {
    /// Create a new vector index.
    pub fn new(dimension: usize) -> Self {
        Self { vectors: Vec::new(), norms: Vec::new(), data: Vec::new(), dimension }
    }

    /// Add a vector with associated data.
    pub fn add(&mut self, vector: Vec<f32>, data: T) -> Result<(), VectorError> {
        if vector.len() != self.dimension {
            return Err(VectorError::DimensionMismatch);
        }
        let cached_norm = crate::core::vector::similarity::finite_l2_norm(&vector).unwrap_or(0.0);
        self.vectors.extend_from_slice(&vector);
        self.norms.push(cached_norm);
        self.data.push(data);
        Ok(())
    }

    /// Get the dimension of vectors in this index.
    pub fn dimension(&self) -> usize {
        self.dimension
    }

    /// Get a borrowed view over all stored vectors.
    pub fn vectors(&self) -> VectorSlices<'_> {
        VectorSlices { data: &self.vectors, dimension: self.dimension, count: self.data.len() }
    }

    /// Get data at index.
    pub fn data(&self, index: usize) -> Option<&T> {
        self.data.get(index)
    }

    /// Reserve capacity for efficient bulk loading.
    pub fn reserve(&mut self, additional: usize) {
        self.vectors.reserve(additional.saturating_mul(self.dimension));
        self.norms.reserve(additional);
        self.data.reserve(additional);
    }

    /// Bulk load vectors with iterator pipeline.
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

/// Similarity search result.
#[derive(Debug, Clone)]
pub struct SimilarityResult<T> {
    pub index: usize,
    pub similarity: f32,
    pub data: Option<T>,
}

/// Vector operation errors.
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

/// Default configuration constants for contiguous vector search.
pub mod database_constants {
    /// Maximum vector dimension for optimal performance.
    pub const MAX_VECTOR_DIMENSION: usize = 512;

    /// Optimal batch size for cache-friendly operations.
    pub const OPTIMAL_BATCH_SIZE: usize = 1024;

    /// Default similarity search result count.
    pub const DEFAULT_SIMILARITY_SEARCH_K: usize = 10;

    /// Recommended capacity growth factor for vector indices.
    pub const CAPACITY_GROWTH_FACTOR: f32 = 1.5;
}

#[cfg(test)]
mod tests;
