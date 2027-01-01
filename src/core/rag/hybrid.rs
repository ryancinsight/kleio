// src/core/rag/hybrid.rs
//! Hybrid RAG implementation that combines vector search and GraphRAG

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::core::common::types::Value;
use crate::core::common::OxidbError;
use crate::core::rag::{
    document::{Document, Embedding},
    embedder::EmbeddingModel,
    graphrag::{GraphRAGContext, GraphRAGEngine, GraphRAGResult, KnowledgeNode},
    retriever::{Retriever, SimilarityMetric},
};

/// Configuration for hybrid RAG
#[derive(Debug, Clone)]
pub struct HybridRAGConfig {
    /// Weight for vector similarity score (0.0 to 1.0)
    pub vector_weight: f32,
    /// Weight for graph-based score (0.0 to 1.0)
    pub graph_weight: f32,
    /// Maximum number of vector results to consider
    pub max_vector_results: usize,
    /// Maximum graph traversal depth
    pub max_graph_depth: usize,
    /// Minimum similarity threshold for vector search
    pub min_similarity: f32,
    /// Whether to use graph relationships to expand vector results
    pub enable_graph_expansion: bool,
    /// Whether to use vector similarity to filter graph results
    pub enable_vector_filtering: bool,
}

impl Default for HybridRAGConfig {
    fn default() -> Self {
        Self {
            vector_weight: 0.5,
            graph_weight: 0.5,
            max_vector_results: 20,
            max_graph_depth: 3,
            min_similarity: 0.5,
            enable_graph_expansion: true,
            enable_vector_filtering: true,
        }
    }
}

/// Result from hybrid RAG query
#[derive(Debug, Clone)]
pub struct HybridRAGResult {
    /// The retrieved document
    pub document: Document,
    /// Combined score from vector and graph
    pub hybrid_score: f32,
    /// Vector similarity score
    pub vector_score: Option<f32>,
    /// Graph-based relevance score
    pub graph_score: Option<f32>,
    /// Path from query to this document in the graph
    pub graph_path: Option<Vec<String>>,
    /// Related entities from the graph
    pub related_entities: Vec<String>,
}

/// Hybrid RAG engine combining vector and graph approaches.
///
/// Defaults `R` and `G` to `dyn Retriever` and `dyn GraphRAGEngine` so dynamic
/// callers keep working unchanged while concrete retrievers and graph engines
/// monomorphize without virtual dispatch.
pub struct HybridRAGEngine<
    E: EmbeddingModel + Send + Sync,
    R: Retriever + ?Sized = dyn Retriever,
    G: GraphRAGEngine + ?Sized = dyn GraphRAGEngine,
> {
    /// Vector retriever for similarity search
    vector_retriever: Arc<R>,
    /// Graph RAG engine for relationship-based retrieval
    graph_engine: Arc<G>,
    /// Embedding model for query processing
    embedding_model: Arc<E>,
    /// Configuration
    config: HybridRAGConfig,
}

impl<E: EmbeddingModel + Send + Sync, R: Retriever + ?Sized, G: GraphRAGEngine + ?Sized>
    HybridRAGEngine<E, R, G>
{
    /// Create a new hybrid RAG engine
    pub fn new(
        vector_retriever: Arc<R>,
        graph_engine: Arc<G>,
        embedding_model: Arc<E>,
        config: HybridRAGConfig,
    ) -> Self {
        Self { vector_retriever, graph_engine, embedding_model, config }
    }

    /// Query using hybrid approach
    pub async fn query(
        &self,
        query: &str,
        context: Option<&GraphRAGContext>,
    ) -> Result<Vec<HybridRAGResult>, OxidbError> {
        // Get query embedding
        let query_embedding = self
            .embedding_model
            .as_ref()
            .embed(query)
            .await
            .map_err(|e| OxidbError::Internal(format!("Failed to embed query: {e}")))?;

        // Perform vector search
        let vector_results = self
            .vector_retriever
            .retrieve(&query_embedding, self.config.max_vector_results, SimilarityMetric::Cosine)
            .await?;

        // Perform graph-based retrieval when enabled
        let graph_results = if self.config.enable_graph_expansion {
            let graph_context = GraphRAGContext {
                query: query.to_string(),
                max_results: context.map_or(self.config.max_vector_results, |c| c.max_results),
                similarity_threshold: f64::from(self.config.min_similarity),
                max_depth: self.config.max_graph_depth,
                parameters: context.map(|c| c.parameters.clone()).unwrap_or_default(),
            };
            self.graph_engine.query(&graph_context).await?
        } else {
            GraphRAGResult {
                documents: Vec::new(),
                reasoning_paths: Vec::new(),
                scores: Vec::new(),
                metadata: HashMap::new(),
            }
        };

        // Combine results
        self.combine_results(vector_results, graph_results, query_embedding.as_slice()).await
    }

    /// Query with specific entities as starting points
    pub async fn query_with_entities(
        &self,
        query: &str,
        entity_ids: &[String],
        context: Option<&GraphRAGContext>,
    ) -> Result<Vec<HybridRAGResult>, OxidbError> {
        // Get query embedding
        let query_embedding = self
            .embedding_model
            .as_ref()
            .embed(query)
            .await
            .map_err(|e| OxidbError::Internal(format!("Failed to embed query: {e}")))?;

        // Perform vector search
        let mut vector_results = self
            .vector_retriever
            .retrieve(&query_embedding, self.config.max_vector_results, SimilarityMetric::Cosine)
            .await?;

        // Filter vector results by entities if specified
        if !entity_ids.is_empty() {
            let entity_set: HashSet<&str> = entity_ids.iter().map(String::as_str).collect();
            vector_results.retain(|doc| entity_set.contains(doc.id.as_str()));
        }

        // Perform graph traversal from specified entities when enabled
        let graph_result = if self.config.enable_graph_expansion {
            let mut parameters = context.map(|c| c.parameters.clone()).unwrap_or_default();
            parameters.insert("entity_ids".to_string(), Value::Text(entity_ids.join(",")));
            let graph_context = GraphRAGContext {
                query: query.to_string(),
                max_results: context.map_or(self.config.max_vector_results, |c| c.max_results),
                similarity_threshold: f64::from(self.config.min_similarity),
                max_depth: self.config.max_graph_depth,
                parameters,
            };
            self.graph_engine.query(&graph_context).await?
        } else {
            GraphRAGResult {
                documents: Vec::new(),
                reasoning_paths: Vec::new(),
                scores: Vec::new(),
                metadata: HashMap::new(),
            }
        };
        self.combine_results(vector_results, graph_result, query_embedding.as_slice()).await
    }

    /// Combine vector and graph results
    async fn combine_results(
        &self,
        vector_results: Vec<Document>,
        graph_result: GraphRAGResult,
        query_embedding: &[f32],
    ) -> Result<Vec<HybridRAGResult>, OxidbError> {
        let mut hybrid_results: HashMap<String, HybridRAGResult> =
            HashMap::with_capacity(vector_results.len() + graph_result.documents.len());

        // Process vector results using SIMD cosine similarity (never fabricated rank scores)
        for doc in vector_results {
            let vector_score = doc
                .embedding
                .as_ref()
                .map(|e| Self::calculate_slice_similarity(query_embedding, e.as_slice()));
            if vector_score.is_some_and(|s| s.is_nan() || s < self.config.min_similarity) {
                continue;
            }
            let hybrid_score = self.calculate_hybrid_score(vector_score, None);
            hybrid_results.insert(
                doc.id.clone(),
                HybridRAGResult {
                    document: doc,
                    hybrid_score,
                    vector_score,
                    graph_score: None,
                    graph_path: None,
                    related_entities: Vec::new(),
                },
            );
        }

        // Index graph document content and first matching reasoning path by NodeId once
        // so both path and related-entity lookups are O(1).
        let node_contents: HashMap<_, &str> =
            graph_result.documents.iter().map(|n| (n.id, n.content.as_str())).collect();
        let mut first_path_by_node: HashMap<_, &crate::core::rag::graphrag::ReasoningPath> =
            HashMap::new();
        for path in &graph_result.reasoning_paths {
            for &nid in &path.nodes {
                first_path_by_node.entry(nid).or_insert(path);
            }
        }

        // Process graph results - convert KnowledgeNode to Document
        for (idx, node) in graph_result.documents.iter().enumerate() {
            let node_id = node.id.to_string();
            let graph_score = graph_result.scores.get(idx).map(|&s| s as f32);
            let node_sim = node
                .embedding
                .as_ref()
                .map(|e| Self::calculate_slice_similarity(query_embedding, e.as_slice()));
            let matching_path = first_path_by_node.get(&node.id).copied();
            let graph_path =
                matching_path.map(|p| p.nodes.iter().map(ToString::to_string).collect());
            let related_entities = matching_path
                .map(|p| {
                    p.nodes
                        .iter()
                        .filter(|&&nid| nid != node.id)
                        .filter_map(|nid| node_contents.get(nid).map(|&c| c.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            if let Some(existing) = hybrid_results.get_mut(&node_id) {
                existing.graph_score = graph_score;
                existing.graph_path = graph_path;
                existing.related_entities = related_entities;
                existing.hybrid_score =
                    self.calculate_hybrid_score(existing.vector_score, graph_score);
            } else {
                if self.config.enable_vector_filtering
                    && !node_sim.is_some_and(|s| s >= self.config.min_similarity)
                {
                    continue;
                }
                let doc = Document {
                    id: node_id.clone(),
                    content: node.content.clone(),
                    metadata: Some(node.metadata.clone()),
                    embedding: node
                        .embedding
                        .as_ref()
                        .map(|e| Embedding { vector: e.vector.clone() }),
                };
                hybrid_results.insert(
                    node_id,
                    HybridRAGResult {
                        document: doc,
                        hybrid_score: self.calculate_hybrid_score(node_sim, graph_score),
                        vector_score: node_sim,
                        graph_score,
                        graph_path,
                        related_entities,
                    },
                );
            }
        }

        // Select top max_vector_results by hybrid score in O(N + k log k).
        let mut results: Vec<_> = hybrid_results.into_values().collect();
        let cmp_desc = |a: &HybridRAGResult, b: &HybridRAGResult| match (
            a.hybrid_score.is_nan(),
            b.hybrid_score.is_nan(),
        ) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => b.hybrid_score.total_cmp(&a.hybrid_score),
        };
        let limit = self.config.max_vector_results;
        if limit == 0 {
            results.clear();
        } else if limit < results.len() {
            results.select_nth_unstable_by(limit, cmp_desc);
            results.truncate(limit);
        }
        results.sort_unstable_by(cmp_desc);

        Ok(results)
    }

    fn calculate_slice_similarity(vec1: &[f32], vec2: &[f32]) -> f32 {
        crate::core::vector::similarity::cosine_similarity(vec1, vec2).unwrap_or(0.0)
    }

    /// Calculate similarity between two embeddings
    #[allow(dead_code)]
    fn calculate_similarity(&self, embedding1: &Embedding, embedding2: &Embedding) -> f32 {
        Self::calculate_slice_similarity(embedding1.as_slice(), embedding2.as_slice())
    }

    /// Calculate graph-based score
    #[allow(dead_code)]
    fn calculate_graph_score(&self, result: &GraphRAGResult) -> f32 {
        let path_penalty = if let Some(path) = result.reasoning_paths.first() {
            // Shorter paths get higher scores
            1.0 / (path.nodes.len() as f32).mul_add(0.1, 1.0)
        } else {
            0.5
        };

        let entity_boost = 1.0 + (result.documents.len() as f32 * 0.05).min(0.5);

        // Use the average of all scores if available
        let avg_score = if !result.scores.is_empty() {
            (result.scores.iter().sum::<f64>() / result.scores.len() as f64) as f32
        } else {
            0.5
        };

        avg_score * path_penalty * entity_boost
    }

    /// Calculate combined hybrid score
    fn calculate_hybrid_score(&self, vector_score: Option<f32>, graph_score: Option<f32>) -> f32 {
        match (vector_score, graph_score) {
            (Some(v), Some(g)) => {
                v.mul_add(self.config.vector_weight, g * self.config.graph_weight)
            }
            (Some(v), None) => v * self.config.vector_weight,
            (None, Some(g)) => g * self.config.graph_weight,
            (None, None) => 0.0,
        }
    }

    /// Convert KnowledgeNode to Document
    #[allow(dead_code)]
    async fn entity_to_document(&self, node: KnowledgeNode) -> Option<Document> {
        let content = format!("{}: {}", node.node_type, node.content);
        let mut metadata = node.metadata.clone();
        metadata.insert("node_type".to_string(), Value::Text(node.node_type));
        metadata.insert("node_id".to_string(), Value::Integer(node.id as i64));

        Some(Document {
            id: node.id.to_string(),
            content,
            metadata: Some(metadata),
            embedding: node.embedding.as_ref().map(|e| Embedding { vector: e.vector.clone() }),
        })
    }

    /// Update configuration
    pub fn set_config(&mut self, config: HybridRAGConfig) {
        self.config = config;
    }

    /// Get current configuration
    pub fn config(&self) -> &HybridRAGConfig {
        &self.config
    }
}

/// Builder for HybridRAGEngine
pub struct HybridRAGEngineBuilder<
    E: EmbeddingModel,
    R: Retriever + ?Sized = dyn Retriever,
    G: GraphRAGEngine + ?Sized = dyn GraphRAGEngine,
> {
    vector_retriever: Option<Arc<R>>,
    graph_engine: Option<Arc<G>>,
    embedding_model: Option<Arc<E>>,
    config: HybridRAGConfig,
}

impl<E: EmbeddingModel, R: Retriever + ?Sized, G: GraphRAGEngine + ?Sized> Default
    for HybridRAGEngineBuilder<E, R, G>
{
    fn default() -> Self {
        Self {
            vector_retriever: None,
            graph_engine: None,
            embedding_model: None,
            config: HybridRAGConfig::default(),
        }
    }
}

impl<E: EmbeddingModel> HybridRAGEngineBuilder<E> {
    pub fn new() -> Self {
        Self::default()
    }
}

impl<E: EmbeddingModel, R: Retriever + ?Sized, G: GraphRAGEngine + ?Sized>
    HybridRAGEngineBuilder<E, R, G>
{
    pub fn with_vector_retriever<R2: Retriever + ?Sized>(
        self,
        retriever: Arc<R2>,
    ) -> HybridRAGEngineBuilder<E, R2, G> {
        HybridRAGEngineBuilder {
            vector_retriever: Some(retriever),
            graph_engine: self.graph_engine,
            embedding_model: self.embedding_model,
            config: self.config,
        }
    }

    pub fn with_graph_engine<G2: GraphRAGEngine + ?Sized>(
        self,
        engine: Arc<G2>,
    ) -> HybridRAGEngineBuilder<E, R, G2> {
        HybridRAGEngineBuilder {
            vector_retriever: self.vector_retriever,
            graph_engine: Some(engine),
            embedding_model: self.embedding_model,
            config: self.config,
        }
    }

    pub fn with_embedding_model(mut self, model: Arc<E>) -> Self {
        self.embedding_model = Some(model);
        self
    }

    pub fn with_config(mut self, config: HybridRAGConfig) -> Self {
        self.config = config;
        self
    }

    pub fn with_vector_weight(mut self, weight: f32) -> Self {
        self.config.vector_weight = weight.clamp(0.0, 1.0);
        self.config.graph_weight = (1.0 - weight).clamp(0.0, 1.0);
        self
    }

    pub fn build(self) -> Result<HybridRAGEngine<E, R, G>, OxidbError> {
        let vector_retriever = self
            .vector_retriever
            .ok_or_else(|| OxidbError::Configuration("Vector retriever not set".to_string()))?;
        let graph_engine = self
            .graph_engine
            .ok_or_else(|| OxidbError::Configuration("Graph engine not set".to_string()))?;
        let embedding_model = self
            .embedding_model
            .ok_or_else(|| OxidbError::Configuration("Embedding model not set".to_string()))?;

        Ok(HybridRAGEngine::new(vector_retriever, graph_engine, embedding_model, self.config))
    }
}

#[cfg(test)]
mod tests;
