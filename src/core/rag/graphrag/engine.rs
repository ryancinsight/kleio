//! GraphRAG engine implementation
//!
//! Core engine for GraphRAG operations following SOLID principles.

use super::types::{
    GraphRAGConfig, GraphRAGContext, GraphRAGResult, KnowledgeEdge, KnowledgeNode, ReasoningPath,
};
use crate::core::common::OxidbError;
use crate::core::graph::{EdgeId, GraphStore, NodeId};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn cmp_score_desc(a: f64, b: f64) -> std::cmp::Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater, // NaN sorts last
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => b.total_cmp(&a),
    }
}

/// Trait for GraphRAG engines following Interface Segregation Principle
#[async_trait]
pub trait GraphRAGEngine: Send + Sync {
    /// Query the knowledge graph with RAG
    async fn query(&self, context: &GraphRAGContext) -> Result<GraphRAGResult, OxidbError>;

    /// Add a document to the knowledge graph
    async fn add_document(
        &mut self,
        document: &crate::core::rag::document::Document,
    ) -> Result<NodeId, OxidbError>;

    /// Add a relationship between nodes
    async fn add_relationship(
        &mut self,
        source: NodeId,
        target: NodeId,
        relationship_type: &str,
        weight: f64,
    ) -> Result<(), OxidbError>;

    /// Update node embeddings
    async fn update_embeddings(&mut self, node_id: NodeId) -> Result<(), OxidbError>;

    /// Get reasoning paths between nodes
    async fn get_reasoning_paths(
        &self,
        start: NodeId,
        end: NodeId,
        max_depth: usize,
    ) -> Result<Vec<ReasoningPath>, OxidbError>;

    /// Clear the knowledge graph
    async fn clear(&mut self) -> Result<(), OxidbError>;
}

/// Implementation of the GraphRAG engine.
///
/// Defaults `E` to `dyn EmbeddingModel + Send + Sync` and `G` to `Box<dyn GraphStore>`
/// for backwards compatibility while allowing concrete embedders and graph stores to
/// monomorphize via [`GraphRAGEngineImpl::with_embedder`] and
/// [`GraphRAGEngineImpl::with_store_and_embedder`].
pub struct GraphRAGEngineImpl<
    E: crate::core::rag::embedder::EmbeddingModel + Send + Sync + ?Sized = dyn crate::core::rag::embedder::EmbeddingModel
        + Send
        + Sync,
    G: GraphStore = Box<dyn GraphStore>,
> {
    graph_store: Arc<Mutex<G>>,
    embedder: Arc<E>,
    #[allow(dead_code)]
    config: GraphRAGConfig,
    entities: HashMap<NodeId, KnowledgeNode>,
    relationships: HashMap<(NodeId, NodeId), KnowledgeEdge>,
}

impl GraphRAGEngineImpl {
    /// Create a new GraphRAG engine
    pub fn new(
        graph_store: Arc<Mutex<Box<dyn GraphStore>>>,
        embedder: Arc<dyn crate::core::rag::embedder::EmbeddingModel + Send + Sync>,
        config: GraphRAGConfig,
    ) -> Self {
        Self::with_store_and_embedder(graph_store, embedder, config)
    }
}

impl<E: crate::core::rag::embedder::EmbeddingModel + Send + Sync + ?Sized>
    GraphRAGEngineImpl<E, Box<dyn GraphStore>>
{
    /// Create a new GraphRAG engine monomorphized over a concrete or dynamic embedder.
    pub fn with_embedder(
        graph_store: Arc<Mutex<Box<dyn GraphStore>>>,
        embedder: Arc<E>,
        config: GraphRAGConfig,
    ) -> Self {
        Self::with_store_and_embedder(graph_store, embedder, config)
    }
}

impl<E: crate::core::rag::embedder::EmbeddingModel + Send + Sync + ?Sized, G: GraphStore>
    GraphRAGEngineImpl<E, G>
{
    /// Create a new GraphRAG engine monomorphized over both a concrete graph store and embedder.
    pub fn with_store_and_embedder(
        graph_store: Arc<Mutex<G>>,
        embedder: Arc<E>,
        config: GraphRAGConfig,
    ) -> Self {
        Self {
            graph_store,
            embedder,
            config,
            entities: HashMap::new(),
            relationships: HashMap::new(),
        }
    }
}

#[async_trait]
impl<E: crate::core::rag::embedder::EmbeddingModel + Send + Sync + ?Sized, G: GraphStore>
    GraphRAGEngine for GraphRAGEngineImpl<E, G>
{
    async fn query(&self, context: &GraphRAGContext) -> Result<GraphRAGResult, OxidbError> {
        if context.max_results == 0 {
            return Ok(GraphRAGResult {
                documents: Vec::new(),
                reasoning_paths: Vec::new(),
                scores: Vec::new(),
                metadata: HashMap::new(),
            });
        }

        // Retrieve nodes based on query embedding similarity (precomputing query L2 norm once)
        let query_embedding = self.embedder.embed(&context.query).await?;
        let prepared_query =
            crate::core::vector::similarity::PreparedCosineQuery::new(&query_embedding.vector);

        // Score references first so only the top `max_results` nodes are cloned.
        let mut matching_docs: Vec<(&KnowledgeNode, f64)> = self
            .entities
            .values()
            .filter_map(|node| {
                node.embedding.as_ref().and_then(|embedding| {
                    match prepared_query.similarity(&embedding.vector) {
                        Ok(similarity) => {
                            let similarity_f64 = f64::from(similarity);
                            if similarity_f64 >= context.similarity_threshold {
                                Some((node, similarity_f64))
                            } else {
                                None
                            }
                        }
                        Err(_) => None,
                    }
                })
            })
            .collect();

        // Select top max_results in O(N + k log k) before cloning winners.
        if context.max_results < matching_docs.len() {
            matching_docs
                .select_nth_unstable_by(context.max_results, |a, b| cmp_score_desc(a.1, b.1));
            matching_docs.truncate(context.max_results);
        }
        matching_docs.sort_unstable_by(|a, b| cmp_score_desc(a.1, b.1));

        // Clone only the surviving top-k nodes.
        let mut documents = Vec::with_capacity(matching_docs.len());
        let mut scores = Vec::with_capacity(matching_docs.len());
        for (node, score) in matching_docs {
            documents.push(node.clone());
            scores.push(score);
        }

        Ok(GraphRAGResult {
            documents,
            reasoning_paths: Vec::new(),
            scores,
            metadata: HashMap::new(),
        })
    }

    async fn add_document(
        &mut self,
        document: &crate::core::rag::document::Document,
    ) -> Result<NodeId, OxidbError> {
        // Generate embedding for the document
        let embedding = self.embedder.embed(&document.content).await?;

        // Add to graph store first and adopt its assigned NodeId so local entity
        // IDs never diverge from the backing store (even if pre-populated or cleared).
        let metadata = document.metadata.clone().unwrap_or_default();
        let graph_data = crate::core::graph::GraphData::new("document".to_string())
            .with_properties(metadata.clone());
        let node_id = {
            let mut graph_store = self.graph_store.lock().map_err(|_| {
                OxidbError::Internal("Failed to acquire graph_store lock".to_string())
            })?;
            graph_store.add_node(graph_data)?
        };

        // Create knowledge node from document
        let knowledge_node = KnowledgeNode {
            id: node_id,
            node_type: "document".to_string(),
            content: document.content.clone(),
            embedding: Some(embedding),
            metadata,
        };

        // Store in local cache
        self.entities.insert(node_id, knowledge_node);

        Ok(node_id)
    }

    async fn add_relationship(
        &mut self,
        source: NodeId,
        target: NodeId,
        relationship_type: &str,
        weight: f64,
    ) -> Result<(), OxidbError> {
        // Add the edge to the graph store
        let relationship = crate::core::graph::Relationship {
            name: relationship_type.to_string(),
            direction: crate::core::graph::RelationshipDirection::Outgoing,
        };

        let edge_data =
            Some(crate::core::graph::GraphData::new(relationship_type.to_string()).with_property(
                "weight".to_string(),
                crate::core::common::types::Value::Float(weight),
            ));

        let mut store = self.graph_store.lock().map_err(|_| {
            OxidbError::Internal(
                "Failed to acquire graph_store lock (possibly poisoned)".to_string(),
            )
        })?;
        let edge_id = store.add_edge(source, target, relationship, edge_data)?;

        // Store knowledge edge with the real edge ID from the graph store
        let edge = KnowledgeEdge {
            id: edge_id,
            source,
            target,
            relationship_type: relationship_type.to_string(),
            weight,
            properties: HashMap::new(),
        };
        self.relationships.insert((source, target), edge);
        Ok(())
    }

    async fn update_embeddings(&mut self, node_id: NodeId) -> Result<(), OxidbError> {
        // Update the embedding for the node using the embedder
        if let Some(node) = self.entities.get_mut(&node_id) {
            let embedding = self.embedder.embed(&node.content).await?;
            node.embedding = Some(embedding);
            Ok(())
        } else {
            Err(OxidbError::NotFound(format!("Node not found: {node_id}")))
        }
    }

    async fn get_reasoning_paths(
        &self,
        start: NodeId,
        end: NodeId,
        max_depth: usize,
    ) -> Result<Vec<ReasoningPath>, OxidbError> {
        use std::collections::{HashMap, VecDeque};

        if start == end {
            // Return direct path for same node
            return Ok(vec![ReasoningPath {
                nodes: vec![start],
                edges: Vec::new(),
                score: 1.0,
                description: "Direct path to same node".to_string(),
            }]);
        }

        // Build an undirected adjacency index once in O(|E|) so BFS runs in O(|V| + |E|)
        // instead of scanning every relationship for every expanded node.
        let mut adjacency: HashMap<NodeId, Vec<(NodeId, EdgeId)>> =
            HashMap::with_capacity(self.entities.len().min(self.relationships.len() * 2));
        for (&(source, target), relationship) in &self.relationships {
            adjacency.entry(source).or_default().push((target, relationship.id));
            if source != target {
                adjacency.entry(target).or_default().push((source, relationship.id));
            }
        }

        let mut queue = VecDeque::new();
        let mut visited = HashMap::new();
        let mut paths = Vec::new();

        // Initialize with starting node
        queue.push_back((start, Vec::new(), Vec::new(), 0));
        visited.insert(start, 0);

        while let Some((current_node, path_nodes, path_edges, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }

            let Some(neighbors) = adjacency.get(&current_node) else {
                continue;
            };

            // Check relationships from current node
            for &(next_node, edge_id) in neighbors {
                // Skip if we've already visited this node at a shorter or equal depth
                if let Some(&previous_depth) = visited.get(&next_node) {
                    if previous_depth <= depth + 1 {
                        continue;
                    }
                }

                visited.insert(next_node, depth + 1);

                let mut new_path_nodes = path_nodes.clone();
                let mut new_path_edges = path_edges.clone();

                if new_path_nodes.is_empty() {
                    new_path_nodes.push(current_node);
                }
                new_path_nodes.push(next_node);
                new_path_edges.push(edge_id); // Store EdgeId instead of KnowledgeEdge

                // Check if we reached the target
                if next_node == end {
                    let score = self.calculate_path_score(&new_path_nodes, &new_path_edges);
                    let description =
                        self.generate_path_description(&new_path_nodes, &new_path_edges);

                    paths.push(ReasoningPath {
                        nodes: new_path_nodes,
                        edges: new_path_edges,
                        score,
                        description,
                    });
                } else {
                    // Continue searching from this node
                    queue.push_back((next_node, new_path_nodes, new_path_edges, depth + 1));
                }
            }
        }

        // Sort paths by score (highest first, NaN last)
        paths.sort_by(|a, b| cmp_score_desc(a.score, b.score));

        Ok(paths)
    }

    async fn clear(&mut self) -> Result<(), OxidbError> {
        // Clear local state
        self.entities.clear();
        self.relationships.clear();
        Ok(())
    }
}

impl<E: crate::core::rag::embedder::EmbeddingModel + Send + Sync + ?Sized, G: GraphStore>
    GraphRAGEngineImpl<E, G>
{
    fn lookup_edge_for_hop(
        &self,
        nodes: &[NodeId],
        hop_index: usize,
        edge_id: EdgeId,
    ) -> Option<&KnowledgeEdge> {
        if let (Some(&src), Some(&dst)) = (nodes.get(hop_index), nodes.get(hop_index + 1)) {
            if let Some(edge) =
                self.relationships.get(&(src, dst)).filter(|edge| edge.id == edge_id)
            {
                return Some(edge);
            }
            if let Some(edge) =
                self.relationships.get(&(dst, src)).filter(|edge| edge.id == edge_id)
            {
                return Some(edge);
            }
        }
        self.relationships.values().find(|r| r.id == edge_id)
    }

    /// Calculate score for a reasoning path based on path length and edge weights
    fn calculate_path_score(&self, nodes: &[NodeId], edges: &[EdgeId]) -> f64 {
        if edges.is_empty() {
            return 1.0;
        }

        // Calculate score based on path length (shorter paths get higher scores)
        // and average edge weights
        let mut total_weight = 0.0;
        let mut valid_edges = 0;

        for (i, &edge_id) in edges.iter().enumerate() {
            if let Some(relationship) = self.lookup_edge_for_hop(nodes, i, edge_id) {
                total_weight += relationship.weight;
                valid_edges += 1;
            }
        }

        if valid_edges == 0 {
            return 0.1; // Low score for invalid paths
        }

        let avg_weight = total_weight / valid_edges as f64;
        let length_penalty = 1.0 / (edges.len() as f64).sqrt();

        avg_weight * length_penalty
    }

    /// Generate human-readable description for a reasoning path
    fn generate_path_description(&self, nodes: &[NodeId], edges: &[EdgeId]) -> String {
        if nodes.len() <= 1 {
            return "Direct reference".to_string();
        }

        let mut description = String::new();
        description.push_str("Reasoning path: ");

        for (i, &edge_id) in edges.iter().enumerate() {
            if i > 0 {
                description.push_str(" → ");
            }

            if let Some(relationship) = self.lookup_edge_for_hop(nodes, i, edge_id) {
                let source_name = self
                    .entities
                    .get(&relationship.source)
                    .map(|e| e.content.as_str())
                    .unwrap_or("Unknown");
                let target_name = self
                    .entities
                    .get(&relationship.target)
                    .map(|e| e.content.as_str())
                    .unwrap_or("Unknown");

                description.push_str(&format!(
                    "{} --[{}]--> {}",
                    source_name, relationship.relationship_type, target_name
                ));
            } else {
                description.push_str("Unknown connection");
            }
        }

        description
    }
}

#[cfg(test)]
mod tests {
    use super::cmp_score_desc;

    #[test]
    fn test_cmp_score_desc_nan_sorts_last() {
        let mut scores = [f64::NAN, 0.25, -f64::NAN, 1.0, -0.5];
        scores.sort_unstable_by(|a, b| cmp_score_desc(*a, *b));
        assert_eq!(scores[0], 1.0);
        assert_eq!(scores[1], 0.25);
        assert_eq!(scores[2], -0.5);
        assert!(scores[3].is_nan());
        assert!(scores[4].is_nan());
    }
}
