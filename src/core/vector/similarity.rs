// src/core/vector/similarity.rs

use crate::core::common::OxidbError;
use hermes_simd::{vectorize, LaneKernel, Simd, SimdArch, SimdKernel, SimdStorage, Vector};

struct CosineMomentsKernel<'a> {
    v1: &'a [f32],
    v2: &'a [f32],
}

impl LaneKernel<f32> for CosineMomentsKernel<'_> {
    type Output = (f32, f32, f32);

    #[inline(always)]
    fn call<A: SimdArch + SimdKernel<f32>>(self, simd: Simd<f32, A>) -> Self::Output {
        let lanes = <A as SimdStorage<f32>>::LANE_COUNT;
        let chunks = self.v1.len() / lanes;
        let a = simd.view(self.v1);
        let b = simd.view(self.v2);

        let mut dot_acc = simd.splat(0.0);
        let mut norm1_acc = simd.splat(0.0);
        let mut norm2_acc = simd.splat(0.0);
        for chunk in 0..chunks {
            let va = Vector::from_view_chunk(&a, chunk);
            let vb = Vector::from_view_chunk(&b, chunk);
            dot_acc = va.mul_add(vb, dot_acc);
            norm1_acc = va.mul_add(va, norm1_acc);
            norm2_acc = vb.mul_add(vb, norm2_acc);
        }

        let mut dot = dot_acc.sum_reduce();
        let mut norm1 = norm1_acc.sum_reduce();
        let mut norm2 = norm2_acc.sum_reduce();
        let tail = chunks * lanes;
        for (&x, &y) in self.v1[tail..].iter().zip(&self.v2[tail..]) {
            dot = x.mul_add(y, dot);
            norm1 = x.mul_add(x, norm1);
            norm2 = y.mul_add(y, norm2);
        }
        (dot, norm1, norm2)
    }
}

struct DotAndNormKernel<'a> {
    v1: &'a [f32],
    v2: &'a [f32],
}

impl LaneKernel<f32> for DotAndNormKernel<'_> {
    type Output = (f32, f32);

    #[inline(always)]
    fn call<A: SimdArch + SimdKernel<f32>>(self, simd: Simd<f32, A>) -> Self::Output {
        let lanes = <A as SimdStorage<f32>>::LANE_COUNT;
        let chunks = self.v1.len() / lanes;
        let a = simd.view(self.v1);
        let b = simd.view(self.v2);

        let mut dot_acc = simd.splat(0.0);
        let mut norm2_acc = simd.splat(0.0);
        for chunk in 0..chunks {
            let va = Vector::from_view_chunk(&a, chunk);
            let vb = Vector::from_view_chunk(&b, chunk);
            dot_acc = va.mul_add(vb, dot_acc);
            norm2_acc = vb.mul_add(vb, norm2_acc);
        }

        let mut dot = dot_acc.sum_reduce();
        let mut norm2 = norm2_acc.sum_reduce();
        let tail = chunks * lanes;
        for (&x, &y) in self.v1[tail..].iter().zip(&self.v2[tail..]) {
            dot = x.mul_add(y, dot);
            norm2 = y.mul_add(y, norm2);
        }
        (dot, norm2)
    }
}

struct SquaredNormKernel<'a> {
    v: &'a [f32],
}

impl LaneKernel<f32> for SquaredNormKernel<'_> {
    type Output = f32;

    #[inline(always)]
    fn call<A: SimdArch + SimdKernel<f32>>(self, simd: Simd<f32, A>) -> Self::Output {
        let lanes = <A as SimdStorage<f32>>::LANE_COUNT;
        let chunks = self.v.len() / lanes;
        let a = simd.view(self.v);

        let mut acc = simd.splat(0.0);
        for chunk in 0..chunks {
            let va = Vector::from_view_chunk(&a, chunk);
            acc = va.mul_add(va, acc);
        }

        let mut norm_sq = acc.sum_reduce();
        let tail = chunks * lanes;
        for &x in &self.v[tail..] {
            norm_sq = x.mul_add(x, norm_sq);
        }
        norm_sq
    }
}

struct SquaredL2Kernel<'a> {
    v1: &'a [f32],
    v2: &'a [f32],
}

impl LaneKernel<f32> for SquaredL2Kernel<'_> {
    type Output = f32;

    #[inline(always)]
    fn call<A: SimdArch + SimdKernel<f32>>(self, simd: Simd<f32, A>) -> Self::Output {
        let lanes = <A as SimdStorage<f32>>::LANE_COUNT;
        let chunks = self.v1.len() / lanes;
        let a = simd.view(self.v1);
        let b = simd.view(self.v2);

        let mut acc = simd.splat(0.0);
        for chunk in 0..chunks {
            let diff = Vector::from_view_chunk(&a, chunk) - Vector::from_view_chunk(&b, chunk);
            acc = diff.mul_add(diff, acc);
        }

        let mut sum_sq = acc.sum_reduce();
        let tail = chunks * lanes;
        for (&x, &y) in self.v1[tail..].iter().zip(&self.v2[tail..]) {
            let d = x - y;
            sum_sq = d.mul_add(d, sum_sq);
        }
        sum_sq
    }
}

/// Enumeration of supported similarity metrics
/// Following the Open/Closed Principle - open for extension, closed for modification
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimilarityMetric {
    /// Cosine similarity (angle between vectors)
    Cosine,
    /// Dot product similarity
    DotProduct,
    /// Euclidean distance-based similarity
    Euclidean,
}

impl SimilarityMetric {
    /// Calculate similarity between two vectors using this metric
    pub fn calculate(&self, v1: &[f32], v2: &[f32]) -> Result<f32, OxidbError> {
        match self {
            Self::Cosine => cosine_similarity(v1, v2),
            Self::DotProduct => dot_product(v1, v2),
            Self::Euclidean => {
                // Convert Euclidean distance to similarity
                let distance = euclidean_distance(v1, v2)?;
                Ok(1.0 / (1.0 + distance)) // Normalize to [0,1] range
            }
        }
    }

    /// Get the name of the similarity metric
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Cosine => "cosine",
            Self::DotProduct => "dot_product",
            Self::Euclidean => "euclidean",
        }
    }
}

/// Calculates the dot product of two vectors.
///
/// # Arguments
///
/// * `v1` - A slice of f32 representing the first vector.
/// * `v2` - A slice of f32 representing the second vector.
///
/// # Returns
///
/// * `Result<f32, OxidbError>` - The dot product of the two vectors, or an error if
///   the vectors have different dimensions.
pub fn dot_product(v1: &[f32], v2: &[f32]) -> Result<f32, OxidbError> {
    if v1.len() != v2.len() {
        return Err(OxidbError::VectorDimensionMismatch { dim1: v1.len(), dim2: v2.len() });
    }

    hermes_simd::dot(v1, v2)
        .map_err(|_| OxidbError::VectorDimensionMismatch { dim1: v1.len(), dim2: v2.len() })
}

/// Calculates the cosine similarity of two vectors.
///
/// # Arguments
///
/// * `v1` - A slice of f32 representing the first vector.
/// * `v2` - A slice of f32 representing the second vector.
///
/// # Returns
///
/// * `Result<f32, OxidbError>` - The cosine similarity of the two vectors, or an error if
///   the vectors have different dimensions or if either vector has a magnitude of zero.
pub fn cosine_similarity(v1: &[f32], v2: &[f32]) -> Result<f32, OxidbError> {
    if v1.len() != v2.len() {
        return Err(OxidbError::VectorDimensionMismatch { dim1: v1.len(), dim2: v2.len() });
    }

    let (dot_prod, norm_sq_v1, norm_sq_v2) = vectorize(CosineMomentsKernel { v1, v2 });

    // Fast path for normal finite magnitudes; fall back to f64 scaling if
    // intermediate f32 squares overflow to infinity or underflow into subnormals/zero.
    if norm_sq_v1.is_finite()
        && norm_sq_v2.is_finite()
        && norm_sq_v1 >= f32::MIN_POSITIVE
        && norm_sq_v2 >= f32::MIN_POSITIVE
        && dot_prod.is_finite()
    {
        return Ok(dot_prod / (norm_sq_v1.sqrt() * norm_sq_v2.sqrt()));
    }

    let mut sum_dot = 0.0_f64;
    let mut sum_sq_v1 = 0.0_f64;
    let mut sum_sq_v2 = 0.0_f64;
    for (&a, &b) in v1.iter().zip(v2.iter()) {
        let af = f64::from(a);
        let bf = f64::from(b);
        sum_dot += af * bf;
        sum_sq_v1 += af * af;
        sum_sq_v2 += bf * bf;
    }
    if sum_sq_v1 == 0.0 || sum_sq_v2 == 0.0 {
        return Err(OxidbError::VectorMagnitudeZero);
    }

    Ok((sum_dot / (sum_sq_v1.sqrt() * sum_sq_v2.sqrt())) as f32)
}

/// Calculates the Euclidean distance between two vectors.
///
/// # Arguments
///
/// * `v1` - A slice of f32 representing the first vector.
/// * `v2` - A slice of f32 representing the second vector.
///
/// # Returns
///
/// * `Result<f32, OxidbError>` - The Euclidean distance between the two vectors, or an error if
///   the vectors have different dimensions.
pub fn euclidean_distance(v1: &[f32], v2: &[f32]) -> Result<f32, OxidbError> {
    if v1.len() != v2.len() {
        return Err(OxidbError::VectorDimensionMismatch { dim1: v1.len(), dim2: v2.len() });
    }

    if v1.is_empty() {
        return Ok(0.0);
    }

    let sum_sq_diff = vectorize(SquaredL2Kernel { v1, v2 });
    if sum_sq_diff >= f32::MIN_POSITIVE && sum_sq_diff.is_finite() {
        return Ok(sum_sq_diff.sqrt());
    }
    if sum_sq_diff == 0.0 && v1 == v2 {
        return Ok(0.0);
    }

    // Fall back to f64 accumulation when intermediate f32 squares overflow or
    // underflow into subnormals/zero (e.g., coordinates around 1e20 or 1e-25).
    let sum_sq_f64: f64 = v1
        .iter()
        .zip(v2.iter())
        .map(|(&a, &b)| {
            let d = f64::from(a) - f64::from(b);
            d * d
        })
        .sum();
    Ok(sum_sq_f64.sqrt() as f32)
}

/// Normalizes `v` in place to unit L2 norm using `hermes-simd` for the fast path
/// and falling back to `f64` scaling when intermediate squares overflow or underflow.
///
/// # Errors
/// Returns `OxidbError::VectorMagnitudeZero` if `v` is empty or has zero magnitude.
pub fn normalize_in_place(v: &mut [f32]) -> Result<(), OxidbError> {
    if v.is_empty() {
        return Err(OxidbError::VectorMagnitudeZero);
    }

    let norm_sq = hermes_simd::dot(v, v).unwrap_or(0.0);
    if norm_sq.is_finite() && norm_sq >= f32::MIN_POSITIVE {
        let inv_mag = 1.0_f32 / norm_sq.sqrt();
        if inv_mag.is_finite() && inv_mag > 0.0 {
            for x in v {
                *x *= inv_mag;
            }
            return Ok(());
        }
    }

    // Fallback to f64 for extreme magnitudes (e.g. ~1e20 or ~1e-25) or non-finite values.
    let norm_sq_f64: f64 = v.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    if norm_sq_f64 == 0.0 {
        return Err(OxidbError::VectorMagnitudeZero);
    }
    let mag_f64 = norm_sq_f64.sqrt();
    for x in v {
        *x = (f64::from(*x) / mag_f64) as f32;
    }
    Ok(())
}

/// Returns `Some(‖v‖₂)` when `‖v‖₂²` is finite and `>= f32::MIN_POSITIVE`, or `None` when
/// `v` is empty, zero, non-finite, or requires the `f64` overflow/subnormal fallback.
#[inline]
#[must_use]
pub fn finite_l2_norm(v: &[f32]) -> Option<f32> {
    let norm_sq = vectorize(SquaredNormKernel { v });
    if norm_sq.is_finite() && norm_sq >= f32::MIN_POSITIVE {
        Some(norm_sq.sqrt())
    } else {
        None
    }
}

/// Precomputed query state for repeated cosine similarity comparisons against one query vector.
///
/// Computing `‖query‖₂` once avoids re-accumulating `query · query` and `sqrt(‖query‖₂²)` on
/// every candidate while preserving exact `f64` overflow/subnormal fallback and error ordering
/// (`VectorDimensionMismatch` before `VectorMagnitudeZero`).
#[derive(Debug, Clone, Copy)]
pub struct PreparedCosineQuery<'a> {
    query: &'a [f32],
    norm_f32: Option<f32>,
    fallback_norm_f64: Option<f64>,
}

impl<'a> PreparedCosineQuery<'a> {
    /// Precomputes the L2 norm of `query` once for repeated cosine scoring.
    #[inline]
    #[must_use]
    pub fn new(query: &'a [f32]) -> Self {
        let norm_sq = vectorize(SquaredNormKernel { v: query });
        if norm_sq.is_finite() && norm_sq >= f32::MIN_POSITIVE {
            Self { query, norm_f32: Some(norm_sq.sqrt()), fallback_norm_f64: None }
        } else {
            let sum_sq: f64 = query.iter().map(|&a| f64::from(a) * f64::from(a)).sum();
            Self { query, norm_f32: None, fallback_norm_f64: Some(sum_sq.sqrt()) }
        }
    }

    /// Borrow the underlying query slice.
    #[inline]
    #[must_use]
    pub const fn query(&self) -> &'a [f32] {
        self.query
    }

    /// Computes cosine similarity against `candidate`, only accumulating `dot(query, candidate)`
    /// and `‖candidate‖₂²` in a fused SIMD pass.
    pub fn similarity(&self, candidate: &[f32]) -> Result<f32, OxidbError> {
        if self.query.len() != candidate.len() {
            return Err(OxidbError::VectorDimensionMismatch {
                dim1: self.query.len(),
                dim2: candidate.len(),
            });
        }

        if let Some(query_norm) = self.norm_f32 {
            let (dot_prod, norm_sq_cand) =
                vectorize(DotAndNormKernel { v1: self.query, v2: candidate });
            if norm_sq_cand.is_finite() && norm_sq_cand >= f32::MIN_POSITIVE && dot_prod.is_finite()
            {
                let denom = query_norm * norm_sq_cand.sqrt();
                if denom.is_finite() && denom >= f32::MIN_POSITIVE {
                    return Ok(dot_prod / denom);
                }
            }
        } else if self.fallback_norm_f64 == Some(0.0) {
            return Err(OxidbError::VectorMagnitudeZero);
        }

        self.similarity_f64_fallback(candidate)
    }

    /// Computes cosine similarity against `candidate` using a pre-cached candidate L2 norm
    /// (from [`finite_l2_norm`]) when available, reducing the inner loop to a single SIMD dot
    /// product with zero `sqrt` calls.
    pub fn similarity_with_norm(
        &self,
        candidate: &[f32],
        candidate_norm_f32: Option<f32>,
    ) -> Result<f32, OxidbError> {
        if self.query.len() != candidate.len() {
            return Err(OxidbError::VectorDimensionMismatch {
                dim1: self.query.len(),
                dim2: candidate.len(),
            });
        }

        if let (Some(query_norm), Some(cand_norm)) = (self.norm_f32, candidate_norm_f32) {
            let dot_prod = hermes_simd::dot(self.query, candidate).map_err(|_| {
                OxidbError::VectorDimensionMismatch {
                    dim1: self.query.len(),
                    dim2: candidate.len(),
                }
            })?;
            if dot_prod.is_finite() {
                let denom = query_norm * cand_norm;
                if denom.is_finite() && denom >= f32::MIN_POSITIVE {
                    return Ok(dot_prod / denom);
                }
            }
            return self.similarity_f64_fallback(candidate);
        }

        self.similarity(candidate)
    }

    fn similarity_f64_fallback(&self, candidate: &[f32]) -> Result<f32, OxidbError> {
        let mut sum_dot = 0.0_f64;
        let mut sum_sq_cand = 0.0_f64;
        let norm_query = match self.fallback_norm_f64 {
            Some(n) => {
                if n == 0.0 {
                    return Err(OxidbError::VectorMagnitudeZero);
                }
                for (&a, &b) in self.query.iter().zip(candidate.iter()) {
                    let af = f64::from(a);
                    let bf = f64::from(b);
                    sum_dot += af * bf;
                    sum_sq_cand += bf * bf;
                }
                n
            }
            None => {
                let mut sum_sq_query = 0.0_f64;
                for (&a, &b) in self.query.iter().zip(candidate.iter()) {
                    let af = f64::from(a);
                    let bf = f64::from(b);
                    sum_dot += af * bf;
                    sum_sq_query += af * af;
                    sum_sq_cand += bf * bf;
                }
                if sum_sq_query == 0.0 {
                    return Err(OxidbError::VectorMagnitudeZero);
                }
                sum_sq_query.sqrt()
            }
        };
        if sum_sq_cand == 0.0 {
            return Err(OxidbError::VectorMagnitudeZero);
        }
        Ok((sum_dot / (norm_query * sum_sq_cand.sqrt())) as f32)
    }
}

/// Computes similarity scores between `query` and each candidate vector in order.
///
/// Uses Moirai's adaptive data-parallel runtime (`moirai-parallel`) over `hermes-simd`
/// kernels: small batches run inline without scheduling overhead while large batches
/// fan out across the shared Moirai scheduler. For [`SimilarityMetric::Cosine`], the
/// query L2 norm is computed once via [`PreparedCosineQuery`] and reused across all
/// candidates. Propagates the first error in input order.
pub fn batch_similarity<V: AsRef<[f32]> + Sync>(
    metric: SimilarityMetric,
    query: &[f32],
    candidates: &[V],
) -> Result<Vec<f32>, OxidbError> {
    use moirai_parallel::ParallelSlice;

    let results: Vec<Result<f32, OxidbError>> = match metric {
        SimilarityMetric::Cosine => {
            let prepared = PreparedCosineQuery::new(query);
            candidates.par().map_collect(|cand| prepared.similarity(cand.as_ref()))
        }
        SimilarityMetric::DotProduct | SimilarityMetric::Euclidean => {
            candidates.par().map_collect(|cand| metric.calculate(query, cand.as_ref()))
        }
    };
    results.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use eunomia::assert_relative_eq; // For floating point comparisons

    #[test]
    fn test_dot_product_success() {
        let v1 = [1.0, 2.0, 3.0];
        let v2 = [4.0, 5.0, 6.0];
        assert_relative_eq!(dot_product(&v1, &v2).unwrap(), 32.0, epsilon = 1e-6);
    }

    #[test]
    fn test_dot_product_empty_vectors() {
        let v1: [f32; 0] = [];
        let v2: [f32; 0] = [];
        assert_relative_eq!(dot_product(&v1, &v2).unwrap(), 0.0, epsilon = 1e-6);
    }

    #[test]
    fn test_dot_product_dimension_mismatch() {
        let v1 = [1.0, 2.0];
        let v2 = [4.0, 5.0, 6.0];
        match dot_product(&v1, &v2) {
            Err(OxidbError::VectorDimensionMismatch { dim1, dim2 }) => {
                assert_eq!(dim1, 2);
                assert_eq!(dim2, 3);
            }
            _ => panic!("Expected VectorDimensionMismatch"),
        }
    }

    #[test]
    fn test_cosine_similarity_success_orthogonal() {
        let v1 = [1.0, 0.0];
        let v2 = [0.0, 1.0];
        assert_relative_eq!(cosine_similarity(&v1, &v2).unwrap(), 0.0, epsilon = 1e-6);
    }

    #[test]
    fn test_cosine_similarity_success_collinear_same_direction() {
        let v1 = [1.0, 2.0, 3.0];
        let v2 = [2.0, 4.0, 6.0];
        assert_relative_eq!(cosine_similarity(&v1, &v2).unwrap(), 1.0, epsilon = 1e-6);
    }

    #[test]
    fn test_cosine_similarity_success_collinear_opposite_direction() {
        let v1 = [1.0, 2.0, 3.0];
        let v2 = [-1.0, -2.0, -3.0];
        assert_relative_eq!(cosine_similarity(&v1, &v2).unwrap(), -1.0, epsilon = 1e-6);
    }

    #[test]
    fn test_cosine_similarity_general_case() {
        let v1 = [1.0, 2.0];
        let v2 = [3.0, 4.0];
        // Dot product = 1*3 + 2*4 = 3 + 8 = 11
        // Magnitude v1 = sqrt(1^2 + 2^2) = sqrt(1 + 4) = sqrt(5)
        // Magnitude v2 = sqrt(3^2 + 4^2) = sqrt(9 + 16) = sqrt(25) = 5
        // Cosine similarity = 11 / (sqrt(5) * 5) = 11 / (2.236067977 * 5) = 11 / 11.180339887 = 0.98386991
        assert_relative_eq!(cosine_similarity(&v1, &v2).unwrap(), 0.983_869_9, epsilon = 1e-6);
    }

    #[test]
    fn test_cosine_similarity_dimension_mismatch() {
        let v1 = [1.0, 2.0];
        let v2 = [4.0, 5.0, 6.0];
        match cosine_similarity(&v1, &v2) {
            Err(OxidbError::VectorDimensionMismatch { dim1, dim2 }) => {
                assert_eq!(dim1, 2);
                assert_eq!(dim2, 3);
            }
            _ => panic!("Expected VectorDimensionMismatch"),
        }
    }

    #[test]
    fn test_cosine_similarity_zero_magnitude_v1() {
        let v1 = [0.0, 0.0];
        let v2 = [1.0, 2.0];
        match cosine_similarity(&v1, &v2) {
            Err(OxidbError::VectorMagnitudeZero) => {}
            _ => panic!("Expected VectorMagnitudeZero"),
        }
    }

    #[test]
    fn test_cosine_similarity_zero_magnitude_v2() {
        let v1 = [1.0, 2.0];
        let v2 = [0.0, 0.0];
        match cosine_similarity(&v1, &v2) {
            Err(OxidbError::VectorMagnitudeZero) => {}
            _ => panic!("Expected VectorMagnitudeZero"),
        }
    }

    #[test]
    fn test_cosine_similarity_empty_vectors() {
        let v1: [f32; 0] = [];
        let v2: [f32; 0] = [];
        match cosine_similarity(&v1, &v2) {
            Err(OxidbError::VectorMagnitudeZero) => {} // Or handle as 1.0 or error, depending on definition for empty vectors
            _ => panic!("Expected VectorMagnitudeZero for empty vectors or specific handling"),
        }
    }

    #[test]
    fn test_cosine_and_euclidean_simd_wide_with_tail() {
        // 37 elements exercises multi-chunk SIMD paths (4/8/16 lanes) plus scalar tail.
        let v1: Vec<f32> = (0..37).map(|i| (i as f32) * 0.25 - 4.0).collect();
        let v2: Vec<f32> = (0..37).map(|i| ((i * 3 % 11) as f32) * 0.5 - 2.0).collect();

        let ref_dot: f64 = v1.iter().zip(&v2).map(|(&a, &b)| f64::from(a) * f64::from(b)).sum();
        let ref_n1: f64 = v1.iter().map(|&a| f64::from(a) * f64::from(a)).sum();
        let ref_n2: f64 = v2.iter().map(|&b| f64::from(b) * f64::from(b)).sum();
        let ref_cos = (ref_dot / (ref_n1.sqrt() * ref_n2.sqrt())) as f32;
        let ref_l2: f32 = v1
            .iter()
            .zip(&v2)
            .map(|(&a, &b)| {
                let d = f64::from(a) - f64::from(b);
                d * d
            })
            .sum::<f64>()
            .sqrt() as f32;

        assert_relative_eq!(cosine_similarity(&v1, &v2).unwrap(), ref_cos, epsilon = 1e-5);
        assert_relative_eq!(euclidean_distance(&v1, &v2).unwrap(), ref_l2, epsilon = 1e-5);
    }

    #[test]
    fn test_euclidean_distance_edge_cases() {
        assert_eq!(euclidean_distance(&[], &[]).unwrap(), 0.0);
        assert!(matches!(
            euclidean_distance(&[1.0], &[1.0, 2.0]),
            Err(OxidbError::VectorDimensionMismatch { dim1: 1, dim2: 2 })
        ));
        assert_relative_eq!(
            euclidean_distance(&[0.0, 0.0], &[3.0, 4.0]).unwrap(),
            5.0,
            epsilon = 1e-6
        );
        // Intermediate f32 squares overflow (~1e40 > f32::MAX), f64 fallback stays finite.
        let big_a = [1.0e20_f32; 16];
        let big_b = [0.0_f32; 16];
        assert_relative_eq!(
            euclidean_distance(&big_a, &big_b).unwrap(),
            4.0e20_f32,
            epsilon = 1e15
        );
    }

    #[test]
    fn test_cosine_similarity_overflow_and_underflow_fallback() {
        let big = [1.0e20_f32; 17];
        assert_relative_eq!(cosine_similarity(&big, &big).unwrap(), 1.0, epsilon = 1e-6);
        let tiny = [1.0e-25_f32; 17];
        assert_relative_eq!(cosine_similarity(&tiny, &tiny).unwrap(), 1.0, epsilon = 1e-6);
        // Subnormal f32 squares (~1e-44) must trigger f64 fallback to preserve accuracy.
        let sub_a = [1.0e-22_f32, 1.5e-22_f32];
        let sub_b = [1.5e-22_f32, 1.0e-22_f32];
        let expected_cos = (3.0_f64 / 3.25_f64) as f32;
        assert_relative_eq!(
            cosine_similarity(&sub_a, &sub_b).unwrap(),
            expected_cos,
            epsilon = 1e-6
        );
    }

    #[test]
    fn test_euclidean_distance_underflow_and_subnormal_fallback() {
        // Identical non-empty vectors still return exact 0.0.
        assert_eq!(euclidean_distance(&[1.5, -2.25, 3.0], &[1.5, -2.25, 3.0]).unwrap(), 0.0);
        // Intermediate f32 squares underflow to 0.0 (~1e-50); f64 fallback recovers exact L2.
        let tiny_a = [1.0e-25_f32; 16];
        let zero = [0.0_f32; 16];
        assert_relative_eq!(
            euclidean_distance(&tiny_a, &zero).unwrap(),
            4.0e-25_f32,
            epsilon = 1e-30
        );
        // Subnormal f32 squares (~1e-44) must not lose precision.
        let sub_a = [1.0e-22_f32; 16];
        assert_relative_eq!(
            euclidean_distance(&sub_a, &zero).unwrap(),
            4.0e-22_f32,
            epsilon = 1e-27
        );
    }

    #[test]
    fn test_normalize_in_place_normal_extreme_and_zero() {
        assert!(matches!(normalize_in_place(&mut []), Err(OxidbError::VectorMagnitudeZero)));
        assert!(matches!(
            normalize_in_place(&mut [0.0, 0.0, 0.0]),
            Err(OxidbError::VectorMagnitudeZero)
        ));

        let mut normal = vec![3.0_f32, 4.0];
        normalize_in_place(&mut normal).unwrap();
        assert_relative_eq!(normal[0], 0.6, epsilon = 1e-6);
        assert_relative_eq!(normal[1], 0.8, epsilon = 1e-6);

        // Large coordinates (~1e20) would overflow f32 squares; f64 fallback normalizes accurately.
        let mut big = vec![1.0e20_f32; 16];
        normalize_in_place(&mut big).unwrap();
        for &x in &big {
            assert_relative_eq!(x, 0.25, epsilon = 1e-6);
        }

        // Tiny coordinates (~1e-25) would underflow f32 squares; f64 fallback normalizes accurately.
        let mut tiny = vec![1.0e-25_f32; 16];
        normalize_in_place(&mut tiny).unwrap();
        for &x in &tiny {
            assert_relative_eq!(x, 0.25, epsilon = 1e-6);
        }
    }

    #[test]
    fn test_prepared_cosine_query_matches_cosine_similarity_across_edge_cases() {
        let queries: Vec<Vec<f32>> = vec![
            vec![],
            vec![0.0, 0.0, 0.0],
            vec![1.0, 2.0, 3.0],
            (0..37).map(|i| (i as f32) * 0.25 - 4.0).collect(),
            vec![1.0e20_f32; 17],
            vec![1.0e-25_f32; 17],
            vec![1.0e-22_f32, 1.5e-22_f32],
            vec![f32::NAN, 1.0],
            vec![f32::INFINITY, 1.0],
        ];
        let candidates: Vec<Vec<f32>> = vec![
            vec![],
            vec![0.0, 0.0, 0.0],
            vec![4.0, 5.0, 6.0],
            vec![1.0, 2.0],
            (0..37).map(|i| ((i * 3 % 11) as f32) * 0.5 - 2.0).collect(),
            vec![1.0e20_f32; 17],
            vec![1.0e-25_f32; 17],
            vec![1.5e-22_f32, 1.0e-22_f32],
            vec![1.0, 0.0],
            vec![0.0, 0.0],
            vec![f32::NAN, 2.0],
        ];

        for q in &queries {
            let prepared = PreparedCosineQuery::new(q);
            for c in &candidates {
                let expected = cosine_similarity(q, c);
                let actual = prepared.similarity(c);
                let actual_cached = prepared.similarity_with_norm(c, finite_l2_norm(c));
                for got in [actual, actual_cached] {
                    match (&expected, &got) {
                        (Ok(e), Ok(a)) if e.is_nan() => assert!(a.is_nan()),
                        (Ok(e), Ok(a)) => assert_relative_eq!(*a, *e, epsilon = 1e-6),
                        (
                            Err(OxidbError::VectorDimensionMismatch { dim1: e1, dim2: e2 }),
                            Err(OxidbError::VectorDimensionMismatch { dim1: a1, dim2: a2 }),
                        ) => assert_eq!((e1, e2), (a1, a2)),
                        (
                            Err(OxidbError::VectorMagnitudeZero),
                            Err(OxidbError::VectorMagnitudeZero),
                        ) => {}
                        _ => panic!(
                            "mismatch for q={q:?}, c={c:?}: expected={expected:?}, got={got:?}"
                        ),
                    }
                }
            }
        }

        // batch_similarity with Cosine must also match element-wise cosine_similarity.
        let q: Vec<f32> = (0..37).map(|i| (i as f32) * 0.25 - 4.0).collect();
        let batch_cands: Vec<Vec<f32>> =
            (0..64).map(|row| (0..37).map(|i| ((i + row) as f32) * 0.1 - 1.5).collect()).collect();
        let batch = batch_similarity(SimilarityMetric::Cosine, &q, &batch_cands).unwrap();
        assert_eq!(batch.len(), batch_cands.len());
        for (score, cand) in batch.iter().zip(&batch_cands) {
            let expected = cosine_similarity(&q, cand).unwrap();
            assert_relative_eq!(*score, expected, epsilon = 1e-6);
        }
    }
}
