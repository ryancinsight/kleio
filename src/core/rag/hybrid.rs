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

/// Hybrid RAG engine combining vector and graph approaches
pub struct HybridRAGEngine<E: EmbeddingModel + Send + Sync> {
    /// Vector retriever for similarity search
    vector_retriever: Arc<dyn Retriever>,
    /// Graph RAG engine for relationship-based retrieval
    graph_engine: Arc<dyn GraphRAGEngine>,
    /// Embedding model for query processing
    embedding_model: Arc<E>,
    /// Configuration
    config: HybridRAGConfig,
}

impl<E: EmbeddingModel + Send + Sync> HybridRAGEngine<E> {
    /// Create a new hybrid RAG engine
    pub fn new(
        vector_retriever: Arc<dyn Retriever>,
        graph_engine: Arc<dyn GraphRAGEngine>,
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
            let entity_set: HashSet<_> = entity_ids.iter().cloned().collect();
            vector_results.retain(|doc| entity_set.contains(&doc.id));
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
        let mut hybrid_results: HashMap<String, HybridRAGResult> = HashMap::new();
        let query_emb = Embedding { vector: query_embedding.to_vec() };

        // Process vector results using actual cosine similarity (never fabricated rank scores)
        for doc in vector_results {
            let vector_score =
                doc.embedding.as_ref().map(|e| self.calculate_similarity(&query_emb, e));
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

        // Process graph results - convert KnowledgeNode to Document
        for (idx, node) in graph_result.documents.iter().enumerate() {
            let node_id = node.id.to_string();
            let graph_score = graph_result.scores.get(idx).map(|&s| s as f32);
            let node_sim =
                node.embedding.as_ref().map(|e| self.calculate_similarity(&query_emb, e));
            let matching_path =
                graph_result.reasoning_paths.iter().find(|p| p.nodes.contains(&node.id));
            let graph_path =
                matching_path.map(|p| p.nodes.iter().map(ToString::to_string).collect());
            let related_entities = matching_path
                .map(|p| {
                    p.nodes
                        .iter()
                        .filter(|&&nid| nid != node.id)
                        .filter_map(|nid| {
                            graph_result
                                .documents
                                .iter()
                                .find(|n| n.id == *nid)
                                .map(|n| n.content.clone())
                        })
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

        // Sort results by hybrid score
        let mut results: Vec<_> = hybrid_results.into_values().collect();
        results.sort_by(|a, b| match (a.hybrid_score.is_nan(), b.hybrid_score.is_nan()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => b.hybrid_score.total_cmp(&a.hybrid_score),
        });

        // Limit results
        results.truncate(self.config.max_vector_results);

        Ok(results)
    }

    /// Calculate similarity between two embeddings
    #[allow(dead_code)]
    fn calculate_similarity(&self, embedding1: &Embedding, embedding2: &Embedding) -> f32 {
        let vec1 = embedding1.as_slice();
        let vec2 = embedding2.as_slice();

        if vec1.len() != vec2.len() {
            return 0.0;
        }

        // Cosine similarity
        let dot_product: f32 = vec1.iter().zip(vec2.iter()).map(|(a, b)| a * b).sum();
        let norm1: f32 = vec1.iter().map(|x| x * x).sum::<f32>().sqrt();
        let norm2: f32 = vec2.iter().map(|x| x * x).sum::<f32>().sqrt();

        if norm1 == 0.0 || norm2 == 0.0 {
            0.0
        } else {
            dot_product / (norm1 * norm2)
        }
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
pub struct HybridRAGEngineBuilder<E: EmbeddingModel> {
    vector_retriever: Option<Arc<dyn Retriever>>,
    graph_engine: Option<Arc<dyn GraphRAGEngine>>,
    embedding_model: Option<Arc<E>>,
    config: HybridRAGConfig,
}

impl<E: EmbeddingModel> Default for HybridRAGEngineBuilder<E> {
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

    pub fn with_vector_retriever(mut self, retriever: Arc<dyn Retriever>) -> Self {
        self.vector_retriever = Some(retriever);
        self
    }

    pub fn with_graph_engine(mut self, engine: Arc<dyn GraphRAGEngine>) -> Self {
        self.graph_engine = Some(engine);
        self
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

    pub fn build(self) -> Result<HybridRAGEngine<E>, OxidbError> {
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
mod tests {
    use super::*;
    use crate::core::rag::embedder::SemanticEmbedder;
    use crate::core::rag::graphrag::GraphRAGEngineImpl;
    use crate::core::rag::retriever::InMemoryRetriever;
    use std::sync::{Arc, Mutex};

    #[test]
    fn test_hybrid_config() {
        moirai_executor::block_on(async {
            let config = HybridRAGConfig::default();
            assert_eq!(config.vector_weight, 0.5);
            assert_eq!(config.graph_weight, 0.5);
            assert_eq!(config.max_vector_results, 20);
        });
    }

    #[test]
    fn test_hybrid_score_calculation() {
        moirai_executor::block_on(async {
            let vector_retriever = Arc::new(InMemoryRetriever::new(Vec::new()));
            let graph_store = crate::core::graph::InMemoryGraphStore::new();
            let embedder = Arc::new(SemanticEmbedder::new(128));
            let config = crate::core::rag::graphrag::GraphRAGConfig::default();
            let graph_engine = Arc::new(GraphRAGEngineImpl::new(
                Arc::new(Mutex::new(Box::new(graph_store))),
                embedder.clone(),
                config,
            ));

            let engine = HybridRAGEngine::new(
                vector_retriever,
                graph_engine,
                embedder,
                HybridRAGConfig::default(),
            );

            let score = engine.calculate_hybrid_score(Some(0.8), Some(0.6));
            assert_eq!(score, 0.8 * 0.5 + 0.6 * 0.5); // 0.4 + 0.3 = 0.7
        });
    }

    #[test]
    fn test_builder() {
        moirai_executor::block_on(async {
            let vector_retriever = Arc::new(InMemoryRetriever::new(Vec::new()));
            let graph_store = crate::core::graph::InMemoryGraphStore::new();
            let embedder = Arc::new(SemanticEmbedder::new(128));
            let config = crate::core::rag::graphrag::GraphRAGConfig::default();
            let graph_engine = Arc::new(GraphRAGEngineImpl::new(
                Arc::new(Mutex::new(Box::new(graph_store))),
                embedder.clone(),
                config,
            ));

            let engine = HybridRAGEngineBuilder::new()
                .with_vector_retriever(vector_retriever)
                .with_graph_engine(graph_engine)
                .with_embedding_model(embedder)
                .with_vector_weight(0.7)
                .build()
                .unwrap();

            assert_eq!(engine.config().vector_weight, 0.7);
            assert_eq!(engine.config().graph_weight, 0.3);
        });
    }

    #[test]
    fn test_combine_results_nan_sorting() {
        moirai_executor::block_on(async {
            let vector_retriever = Arc::new(InMemoryRetriever::new(Vec::new()));
            let graph_store = crate::core::graph::InMemoryGraphStore::new();
            let embedder = Arc::new(SemanticEmbedder::new(4));
            let graph_engine = Arc::new(GraphRAGEngineImpl::new(
                Arc::new(Mutex::new(Box::new(graph_store))),
                embedder.clone(),
                crate::core::rag::graphrag::GraphRAGConfig::default(),
            ));

            let engine = HybridRAGEngine::new(
                vector_retriever,
                graph_engine,
                embedder,
                HybridRAGConfig { enable_vector_filtering: false, ..HybridRAGConfig::default() },
            );

            let make_node = |id: u64| KnowledgeNode {
                id,
                node_type: "doc".to_string(),
                content: format!("node_{id}"),
                metadata: HashMap::new(),
                embedding: None,
            };

            let graph_result = GraphRAGResult {
                documents: vec![make_node(1), make_node(2), make_node(3), make_node(4)],
                reasoning_paths: Vec::new(),
                scores: vec![f64::NAN, 0.2, -f64::NAN, 0.9],
                metadata: HashMap::new(),
            };

            let results = engine
                .combine_results(Vec::new(), graph_result, &[1.0, 0.0, 0.0, 0.0])
                .await
                .unwrap();
            let ids: Vec<&str> = results.iter().map(|r| r.document.id.as_str()).collect();

            // Finite scores descend first, and both +NaN and -NaN sink to the end
            assert_eq!(&ids[..2], &["4", "2"]);
            assert!(results[0].hybrid_score > results[1].hybrid_score);
            assert!(results[2].hybrid_score.is_nan());
            assert!(results[3].hybrid_score.is_nan());
            assert!(ids[2..].contains(&"1"));
            assert!(ids[2..].contains(&"3"));
        });
    }
}
