// src/core/rag/embedder.rs

use super::document::{Document, Embedding};
use crate::core::common::OxidbError;
use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};

/// Trait for models that can generate embeddings for documents.
#[async_trait]
pub trait EmbeddingModel: Send + Sync {
    /// Get the dimension of embeddings produced by this model
    fn embedding_dimension(&self) -> usize;

    /// Generates an embedding for a single document.
    async fn embed_document(&self, document: &Document) -> Result<Embedding, OxidbError>;

    /// Generates an embedding for a text string.
    async fn embed(&self, text: &str) -> Result<Embedding, OxidbError>;

    /// Generates embeddings for a batch of documents.
    /// Default implementation calls `embed_document` for each document.
    /// Implementers can override this for batch-optimized embedding generation.
    async fn embed_documents(&self, documents: &[Document]) -> Result<Vec<Embedding>, OxidbError> {
        let mut embeddings = Vec::with_capacity(documents.len());
        for doc in documents {
            embeddings.push(self.embed_document(doc).await?);
        }
        Ok(embeddings)
    }
}

/// A TF-IDF based embedding model for meaningful document representations
pub struct TfIdfEmbedder {
    vocabulary: HashMap<String, usize>,
    idf_scores: HashMap<String, f32>,
    pub dimension: usize,
}

impl TfIdfEmbedder {
    /// Create a new TF-IDF embedder with the given vocabulary
    pub fn new(documents: &[Document]) -> Self {
        let mut vocabulary = HashMap::new();
        let mut document_frequencies = HashMap::new();
        let total_documents = documents.len() as f32;

        // Build vocabulary and document frequencies
        for doc in documents {
            let words: std::collections::HashSet<String> = doc
                .content
                .to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|s| s.len() > 2)
                .map(String::from)
                .collect();

            for word in words {
                *document_frequencies.entry(word.clone()).or_insert(0) += 1;
                if !vocabulary.contains_key(&word) {
                    vocabulary.insert(word, vocabulary.len());
                }
            }
        }

        // Calculate IDF scores
        let mut idf_scores = HashMap::new();
        for (word, df) in document_frequencies {
            let idf = (total_documents / df as f32).ln();
            idf_scores.insert(word, idf);
        }

        let dimension = vocabulary.len().min(512); // Limit dimension for performance

        Self { vocabulary, idf_scores, dimension }
    }

    /// Calculate term frequency for a text string in a single pass without
    /// materializing an intermediate `Vec<String>`.
    fn calculate_tf_text(&self, text: &str) -> HashMap<String, f32> {
        let mut tf_map = HashMap::new();
        let lowered = text.to_lowercase();
        let mut total_words = 0usize;

        for word in lowered.split(|c: char| !c.is_alphanumeric()).filter(|s| s.len() > 2) {
            total_words += 1;
            if let Some(count) = tf_map.get_mut(word) {
                *count += 1.0;
            } else {
                tf_map.insert(word.to_owned(), 1.0);
            }
        }

        if total_words > 0 {
            let inv_total = 1.0 / (total_words as f32);
            for tf in tf_map.values_mut() {
                *tf *= inv_total;
            }
        }

        tf_map
    }

    fn embed_text(&self, text: &str) -> Embedding {
        let tf_map = self.calculate_tf_text(text);
        let mut embedding = vec![0.0; self.dimension];

        for (word, tf) in tf_map {
            if let (Some(&vocab_idx), Some(&idf)) =
                (self.vocabulary.get(&word), self.idf_scores.get(&word))
            {
                if vocab_idx < self.dimension {
                    embedding[vocab_idx] = tf * idf;
                }
            }
        }

        // Normalize in place using the shared hermes-simd kernel; leave zero vectors as zero.
        let _ = crate::core::vector::similarity::normalize_in_place(&mut embedding);

        Embedding::from(embedding)
    }
}

#[async_trait]
impl EmbeddingModel for TfIdfEmbedder {
    async fn embed_document(&self, document: &Document) -> Result<Embedding, OxidbError> {
        Ok(self.embed_text(&document.content))
    }

    async fn embed(&self, text: &str) -> Result<Embedding, OxidbError> {
        Ok(self.embed_text(text))
    }

    fn embedding_dimension(&self) -> usize {
        self.dimension
    }
}

/// Default feature extractor pipeline for [`SemanticEmbedder`].
///
/// Uses static enum dispatch for the built-in default extractors (zero heap
/// boxing or vtable indirection) while retaining support for custom dynamic
/// extractor lists via [`SemanticEmbedder::with_extractors`].
pub enum FeatureExtractorPipeline {
    Default(NamedEntityExtractor, ContentFeatureExtractor),
    Custom(Vec<Box<dyn FeatureExtractor>>),
}

impl FeatureExtractor for FeatureExtractorPipeline {
    fn extract_features(&self, text: &str) -> Vec<f32> {
        let mut out = Vec::with_capacity(self.feature_count());
        self.extract_features_into(text, &mut out);
        out
    }

    fn extract_features_into(&self, text: &str, out: &mut Vec<f32>) {
        match self {
            Self::Default(ner, content) => {
                ner.extract_features_into(text, out);
                content.extract_features_into(text, out);
            }
            Self::Custom(extractors) => {
                for extractor in extractors {
                    extractor.extract_features_into(text, out);
                }
            }
        }
    }

    fn feature_count(&self) -> usize {
        match self {
            Self::Default(ner, content) => ner.feature_count() + content.feature_count(),
            Self::Custom(extractors) => extractors.iter().map(|e| e.feature_count()).sum(),
        }
    }
}

/// A generic semantic embedding model that monomorphizes over its feature extractor.
///
/// Defaults `E` to [`FeatureExtractorPipeline`] so [`SemanticEmbedder::new`] runs
/// without heap-boxing extractors while [`SemanticEmbedder::with_extractor`] allows
/// callers to monomorphize over any concrete [`FeatureExtractor`].
pub struct SemanticEmbedder<E: FeatureExtractor = FeatureExtractorPipeline> {
    dimension: usize,
    extractor: E,
}

/// Trait for extracting features from documents
pub trait FeatureExtractor: Send + Sync {
    fn extract_features(&self, text: &str) -> Vec<f32>;

    /// Appends extracted features directly into `out` to avoid intermediate allocations.
    fn extract_features_into(&self, text: &str, out: &mut Vec<f32>) {
        out.extend(self.extract_features(text));
    }

    fn feature_count(&self) -> usize;
}

/// Named entity extractor that identifies common entity types
pub struct NamedEntityExtractor {
    entity_patterns: BTreeMap<String, Vec<String>>,
}

impl NamedEntityExtractor {
    pub fn new() -> Self {
        let mut entity_patterns = BTreeMap::new();

        // Common person indicators
        entity_patterns.insert(
            "PERSON".to_string(),
            vec![
                "mr".to_string(),
                "mrs".to_string(),
                "ms".to_string(),
                "dr".to_string(),
                "professor".to_string(),
                "captain".to_string(),
                "sir".to_string(),
            ],
        );

        // Common location indicators
        entity_patterns.insert(
            "LOCATION".to_string(),
            vec![
                "city".to_string(),
                "town".to_string(),
                "country".to_string(),
                "street".to_string(),
                "avenue".to_string(),
                "road".to_string(),
                "building".to_string(),
                "house".to_string(),
            ],
        );

        // Common organization indicators
        entity_patterns.insert(
            "ORGANIZATION".to_string(),
            vec![
                "company".to_string(),
                "corporation".to_string(),
                "university".to_string(),
                "school".to_string(),
                "hospital".to_string(),
                "government".to_string(),
            ],
        );

        Self { entity_patterns }
    }
}

impl Default for NamedEntityExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl FeatureExtractor for NamedEntityExtractor {
    fn extract_features(&self, text: &str) -> Vec<f32> {
        let mut features = Vec::with_capacity(self.feature_count());
        self.extract_features_into(text, &mut features);
        features
    }

    fn extract_features_into(&self, text: &str, out: &mut Vec<f32>) {
        let text_lower = text.to_lowercase();
        out.reserve(self.feature_count());
        for patterns in self.entity_patterns.values() {
            for pattern in patterns {
                out.push(if text_lower.contains(pattern) { 1.0 } else { 0.0 });
            }
        }
    }

    fn feature_count(&self) -> usize {
        self.entity_patterns.values().map(|v| v.len()).sum()
    }
}

/// Content-based feature extractor that analyzes document structure and content
pub struct ContentFeatureExtractor;

impl FeatureExtractor for ContentFeatureExtractor {
    fn extract_features(&self, text: &str) -> Vec<f32> {
        let mut features = Vec::with_capacity(self.feature_count());
        self.extract_features_into(text, &mut features);
        features
    }

    fn extract_features_into(&self, text: &str, out: &mut Vec<f32>) {
        let mut word_count_usize = 0usize;
        let mut total_word_len = 0usize;
        let mut unique_words: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for word in text.split_whitespace() {
            word_count_usize += 1;
            total_word_len += word.len();
            unique_words.insert(word);
        }

        let word_count = word_count_usize as f32;
        let char_count = text.len() as f32;
        let mut sentence_count = 0usize;
        let mut punctuation_count = 0usize;
        for b in text.bytes() {
            if b == b'.' {
                sentence_count += 1;
            }
            if b.is_ascii_punctuation() {
                punctuation_count += 1;
            }
        }

        out.reserve(6);
        out.push((word_count / 1000.0).min(1.0));
        out.push((char_count / 5000.0).min(1.0));
        out.push(((sentence_count as f32) / 50.0).min(1.0));

        let lexical_diversity =
            if word_count > 0.0 { unique_words.len() as f32 / word_count } else { 0.0 };
        out.push(lexical_diversity);

        let punctuation_density =
            if char_count > 0.0 { punctuation_count as f32 / char_count } else { 0.0 };
        out.push(punctuation_density);

        let avg_word_length =
            if word_count > 0.0 { total_word_len as f32 / word_count } else { 0.0 };
        out.push((avg_word_length / 10.0).min(1.0));
    }

    fn feature_count(&self) -> usize {
        6 // Number of features extracted
    }
}

impl SemanticEmbedder {
    /// Create a new semantic embedder with default static-dispatch feature extractors.
    pub fn new(dimension: usize) -> Self {
        Self {
            dimension,
            extractor: FeatureExtractorPipeline::Default(
                NamedEntityExtractor::new(),
                ContentFeatureExtractor,
            ),
        }
    }

    /// Create a semantic embedder with custom dynamic feature extractors.
    pub fn with_extractors(dimension: usize, extractors: Vec<Box<dyn FeatureExtractor>>) -> Self {
        Self { dimension, extractor: FeatureExtractorPipeline::Custom(extractors) }
    }
}

impl<E: FeatureExtractor> SemanticEmbedder<E> {
    /// Create a semantic embedder monomorphized over a concrete feature extractor.
    pub fn with_extractor(dimension: usize, extractor: E) -> Self {
        Self { dimension, extractor }
    }

    /// Extract all features from text into a single pre-sized buffer.
    fn extract_all_features(&self, text: &str) -> Vec<f32> {
        let mut all_features =
            Vec::with_capacity(self.dimension.max(self.extractor.feature_count()));
        self.extractor.extract_features_into(text, &mut all_features);
        all_features.resize(self.dimension, 0.0);
        all_features
    }

    fn embed_text(&self, text: &str) -> Embedding {
        let mut features = self.extract_all_features(text);
        let _ = crate::core::vector::similarity::normalize_in_place(&mut features);
        Embedding::from(features)
    }
}

#[async_trait]
impl<E: FeatureExtractor> EmbeddingModel for SemanticEmbedder<E> {
    async fn embed_document(&self, document: &Document) -> Result<Embedding, OxidbError> {
        Ok(self.embed_text(&document.content))
    }

    async fn embed(&self, text: &str) -> Result<Embedding, OxidbError> {
        Ok(self.embed_text(text))
    }

    fn embedding_dimension(&self) -> usize {
        self.dimension
    }
}

/// A simple mock embedding model for testing purposes.
#[cfg(test)]
pub(crate) struct MockEmbeddingModel {
    pub(crate) dimension: usize,
    pub(crate) fixed_embedding_value: Option<f32>, // If set, all dimensions will have this value
}

#[cfg(test)]
#[async_trait]
#[cfg(test)]
impl EmbeddingModel for MockEmbeddingModel {
    async fn embed_document(&self, document: &Document) -> Result<Embedding, OxidbError> {
        let value_to_fill = self.fixed_embedding_value.unwrap_or_else(|| {
            // Create a pseudo-random value based on document content length for some variation
            (document.content.len() % 100) as f32 / 100.0
        });
        let vec = vec![value_to_fill; self.dimension];
        Ok(Embedding::from(vec))
    }

    async fn embed(&self, text: &str) -> Result<Embedding, OxidbError> {
        let value_to_fill = self.fixed_embedding_value.unwrap_or_else(|| {
            // Create a pseudo-random value based on text length for some variation
            (text.len() % 100) as f32 / 100.0
        });
        let vec = vec![value_to_fill; self.dimension];
        Ok(Embedding::from(vec))
    }

    async fn embed_documents(&self, documents: &[Document]) -> Result<Vec<Embedding>, OxidbError> {
        let mut embeddings = Vec::new();
        for doc in documents {
            let embedding = self.embed_document(doc).await?;
            embeddings.push(embedding);
        }
        Ok(embeddings)
    }

    fn embedding_dimension(&self) -> usize {
        self.dimension
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::rag::document::Document;

    #[test]
    fn test_semantic_embedder() {
        moirai_executor::block_on(async {
            let embedder = SemanticEmbedder::new(30);
            let doc = Document::new(
            "test".to_string(),
            "This is a sample document about technology and innovation. Dr. Smith works at the university.".to_string()
        );

            let embedding = embedder.embed_document(&doc).await.unwrap();
            assert_eq!(embedding.vector.len(), 30);

            // Should have some non-zero values
            let has_features = embedding.vector.iter().any(|&x| x > 0.0);
            assert!(has_features, "Should extract some features");

            // Dynamic custom extractor list matches static default pipeline exactly.
            let dyn_embedder = SemanticEmbedder::with_extractors(
                30,
                vec![Box::new(NamedEntityExtractor::new()), Box::new(ContentFeatureExtractor)],
            );
            let dyn_embedding = dyn_embedder.embed(&doc.content).await.unwrap();
            assert_eq!(embedding.vector, dyn_embedding.vector);

            // Concrete monomorphized extractor without boxing.
            let content_only = SemanticEmbedder::with_extractor(6, ContentFeatureExtractor);
            let content_emb = content_only.embed(&doc.content).await.unwrap();
            assert_eq!(content_emb.vector.len(), 6);
            let norm: f32 = content_emb.vector.iter().map(|x| x * x).sum::<f32>().sqrt();
            assert!((norm - 1.0).abs() < 1e-5);

            // Empty text produces zero vector without NaN.
            let empty_emb = content_only.embed("").await.unwrap();
            assert_eq!(empty_emb.vector, vec![0.0; 6]);
        });
    }

    #[test]
    fn test_named_entity_extractor() {
        moirai_executor::block_on(async {
            let extractor = NamedEntityExtractor::new();
            let features =
                extractor.extract_features("Dr. Smith works at the university in the city.");

            assert!(!features.is_empty());
            assert!(features.iter().any(|&x| x > 0.0), "Should detect entities");
        });
    }

    #[test]
    fn test_content_feature_extractor() {
        moirai_executor::block_on(async {
            let extractor = ContentFeatureExtractor;
            let features = extractor.extract_features(
                "This is a test. It has multiple sentences. Each sentence ends with a period.",
            );

            assert_eq!(features.len(), 6);
            assert!(
                features.iter().all(|&x| (0.0..=1.0).contains(&x)),
                "Features should be normalized"
            );
        });
    }

    #[test]
    fn test_tfidf_embedder() {
        moirai_executor::block_on(async {
            let docs = vec![
                Document::new("1".to_string(), "apple banana cherry".to_string()),
                Document::new("2".to_string(), "banana cherry date".to_string()),
                Document::new("3".to_string(), "cherry date elderberry".to_string()),
            ];

            let embedder = TfIdfEmbedder::new(&docs);
            let embedding = embedder.embed_document(&docs[0]).await.unwrap();

            assert!(!embedding.vector.is_empty());

            // Check that the embedding is normalized
            let magnitude: f32 = embedding.vector.iter().map(|x| x * x).sum::<f32>().sqrt();
            assert!((magnitude - 1.0).abs() < 0.01, "Embedding should be normalized");
        });
    }

    #[test]
    fn test_mock_embedding_model_single_document() {
        moirai_executor::block_on(async {
            let model = MockEmbeddingModel { dimension: 3, fixed_embedding_value: Some(0.5) };
            let doc = Document::new("id1".to_string(), "Test content".to_string());
            let embedding = model.embed_document(&doc).await.unwrap();
            assert_eq!(embedding.vector, vec![0.5, 0.5, 0.5]);
            assert_eq!(embedding.vector.len(), 3);
        });
    }

    #[test]
    fn test_mock_embedding_model_batch_documents() {
        moirai_executor::block_on(async {
            let model = MockEmbeddingModel { dimension: 2, fixed_embedding_value: None };
            let docs = vec![
                Document::new("id1".to_string(), "Short".to_string()), // len 5 -> 0.05
                Document::new("id2".to_string(), "Longer content".to_string()), // len 14 -> 0.14
            ];
            let embeddings = model.embed_documents(&docs).await.unwrap();
            assert_eq!(embeddings.len(), 2);
            assert_eq!(embeddings[0].vector, vec![0.05, 0.05]);
            assert_eq!(embeddings[1].vector, vec![0.14, 0.14]);
        });
    }

    #[test]
    fn test_mock_embedding_model_default_batch_via_single() {
        moirai_executor::block_on(async {
            struct TestModel {
                dimension: usize,
            }
            #[async_trait]
            impl EmbeddingModel for TestModel {
                fn embedding_dimension(&self) -> usize {
                    self.dimension
                }

                async fn embed(&self, text: &str) -> Result<Embedding, OxidbError> {
                    // Simple test implementation: use text length as basis for embedding
                    let hash_value = text.len() % 10;
                    Ok(Embedding::from(vec![hash_value as f32; self.dimension]))
                }

                async fn embed_document(
                    &self,
                    document: &Document,
                ) -> Result<Embedding, OxidbError> {
                    Ok(Embedding::from(vec![
                        (document.id.chars().last().unwrap_or('0').to_digit(10).unwrap_or(0) % 10)
                            as f32;
                        self.dimension
                    ]))
                }
            }

            let model = TestModel { dimension: 1 };
            let docs = vec![
                Document::new("doc1".to_string(), "".to_string()),
                Document::new("doc2".to_string(), "".to_string()),
            ];
            // This test relies on the default implementation of embed_documents
            let embeddings = model.embed_documents(&docs).await.unwrap();
            assert_eq!(embeddings.len(), 2);
            assert_eq!(embeddings[0].vector, vec![1.0]);
            assert_eq!(embeddings[1].vector, vec![2.0]);
        });
    }
}
