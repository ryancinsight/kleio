//! Builder pattern for GraphRAG engine construction
//!
//! Provides a fluent API for configuring and building GraphRAG engines.

use super::engine::GraphRAGEngineImpl;
use super::types::GraphRAGConfig;
use crate::core::common::OxidbError;
use crate::core::graph::GraphStore;
use crate::core::rag::embedder::EmbeddingModel;
use std::sync::{Arc, Mutex};

/// Builder for GraphRAG engines.
///
/// Defaults `E` to `dyn EmbeddingModel + Send + Sync` and `G` to `Box<dyn GraphStore>`
/// for backwards compatibility while monomorphizing automatically when concrete stores
/// or embedders are supplied via [`Self::with_graph_store`] / [`Self::with_embedder`].
pub struct GraphRAGEngineBuilder<
    E: EmbeddingModel + Send + Sync + ?Sized = dyn EmbeddingModel + Send + Sync,
    G: GraphStore = Box<dyn GraphStore>,
> {
    graph_store: Option<Arc<Mutex<G>>>,
    embedder: Option<Arc<E>>,
    config: GraphRAGConfig,
}

impl<E: EmbeddingModel + Send + Sync + ?Sized, G: GraphStore> Default
    for GraphRAGEngineBuilder<E, G>
{
    fn default() -> Self {
        Self { graph_store: None, embedder: None, config: GraphRAGConfig::default() }
    }
}

impl GraphRAGEngineBuilder {
    /// Create a new builder
    pub fn new() -> Self {
        Self::default()
    }
}

impl<E: EmbeddingModel + Send + Sync + ?Sized, G: GraphStore> GraphRAGEngineBuilder<E, G> {
    /// Set the graph store, monomorphizing the resulting engine over `T`.
    pub fn with_graph_store<T: GraphStore>(self, store: T) -> GraphRAGEngineBuilder<E, T> {
        GraphRAGEngineBuilder {
            graph_store: Some(Arc::new(Mutex::new(store))),
            embedder: self.embedder,
            config: self.config,
        }
    }

    /// Set a shared graph store handle, monomorphizing the resulting engine over `T`.
    pub fn with_shared_graph_store<T: GraphStore>(
        self,
        store: Arc<Mutex<T>>,
    ) -> GraphRAGEngineBuilder<E, T> {
        GraphRAGEngineBuilder {
            graph_store: Some(store),
            embedder: self.embedder,
            config: self.config,
        }
    }

    /// Set the embedding model, monomorphizing over `E2` (accepts both concrete
    /// `Arc<ConcreteEmbedder>` and `Arc<dyn EmbeddingModel + Send + Sync>`).
    pub fn with_embedder<E2: EmbeddingModel + Send + Sync + ?Sized>(
        self,
        embedder: Arc<E2>,
    ) -> GraphRAGEngineBuilder<E2, G> {
        GraphRAGEngineBuilder {
            graph_store: self.graph_store,
            embedder: Some(embedder),
            config: self.config,
        }
    }

    /// Set the similarity threshold
    pub fn with_similarity_threshold(mut self, threshold: f64) -> Self {
        self.config.default_similarity_threshold = threshold;
        self
    }

    /// Set the maximum traversal depth
    pub fn with_max_depth(mut self, depth: usize) -> Self {
        self.config.max_traversal_depth = depth;
        self
    }

    /// Enable or disable caching
    pub fn with_caching(mut self, enable: bool) -> Self {
        self.config.enable_caching = enable;
        self
    }

    /// Build the GraphRAG engine
    pub fn build(self) -> Result<GraphRAGEngineImpl<E, G>, OxidbError> {
        let graph_store = self
            .graph_store
            .ok_or_else(|| OxidbError::Configuration("Graph store not configured".to_string()))?;

        let embedder = self.embedder.ok_or_else(|| {
            OxidbError::Configuration("Embedding model not configured".to_string())
        })?;

        Ok(GraphRAGEngineImpl::with_store_and_embedder(graph_store, embedder, self.config))
    }
}
