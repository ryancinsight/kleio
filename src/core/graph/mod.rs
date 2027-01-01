//! Graph database module for Oxidb
//!
//! This module provides graph storage and traversal capabilities following SOLID design principles:
//! - Single Responsibility: Each component handles one aspect of graph operations
//! - Open/Closed: Extensible for new graph algorithms without modifying existing code
//! - Liskov Substitution: Graph implementations can be substituted seamlessly
//! - Interface Segregation: Focused interfaces for different graph operations
//! - Dependency Inversion: Depends on abstractions, not concrete implementations
//!
//! CUPID principles:
//! - Composable: Graph components work together seamlessly
//! - Unix-like: Simple, focused interfaces
//! - Predictable: Consistent behavior across operations
//! - Idiomatic: Rust-native patterns and ownership
//! - Domain-focused: Graph-specific abstractions

pub mod algorithms;
pub mod storage;
pub mod traversal;
pub mod types;

// Re-export key types and traits for convenience
pub use algorithms::{GraphAlgorithms, PathFinding};
pub use storage::{GraphStorage, GraphStore, InMemoryGraphStore};
pub use traversal::{GraphTraversal, TraversalDirection, TraversalStrategy};
pub use types::{
    Edge, EdgeId, GraphData, Node, NodeGroups, NodeId, Relationship, RelationshipDirection,
};

use crate::core::common::types::Value;
use crate::core::common::OxidbError;
// Remove unused import

/// Core graph operations trait following Interface Segregation Principle
pub trait GraphOperations {
    /// Add a node to the graph
    fn add_node(&mut self, data: GraphData) -> Result<NodeId, OxidbError>;

    /// Add an edge between two nodes
    fn add_edge(
        &mut self,
        from: NodeId,
        to: NodeId,
        relationship: Relationship,
        data: Option<GraphData>,
    ) -> Result<EdgeId, OxidbError>;

    /// Get a node by ID
    fn get_node(&self, node_id: NodeId) -> Result<Option<Node>, OxidbError>;

    /// Get an edge by ID
    fn get_edge(&self, edge_id: EdgeId) -> Result<Option<Edge>, OxidbError>;

    /// Remove a node and all its edges
    fn remove_node(&mut self, node_id: NodeId) -> Result<bool, OxidbError>;

    /// Remove an edge
    fn remove_edge(&mut self, edge_id: EdgeId) -> Result<bool, OxidbError>;

    /// Get all neighbors of a node
    fn get_neighbors(
        &self,
        node_id: NodeId,
        direction: TraversalDirection,
    ) -> Result<Vec<NodeId>, OxidbError>;
}

/// Graph query interface for complex graph operations
pub trait GraphQuery {
    /// Find nodes by properties
    fn find_nodes_by_property(
        &self,
        property: &str,
        value: &Value,
    ) -> Result<Vec<NodeId>, OxidbError>;

    /// Find shortest path between two nodes
    fn find_shortest_path(
        &self,
        from: NodeId,
        to: NodeId,
    ) -> Result<Option<Vec<NodeId>>, OxidbError>;

    /// Perform graph traversal with custom strategy
    fn traverse(
        &self,
        start: NodeId,
        strategy: TraversalStrategy,
        max_depth: Option<usize>,
    ) -> Result<Vec<NodeId>, OxidbError>;

    /// Count nodes with specific relationship
    fn count_nodes_with_relationship(
        &self,
        relationship: &Relationship,
        direction: TraversalDirection,
    ) -> Result<usize, OxidbError>;
}

/// Graph transaction interface for ACID compliance
pub trait GraphTransaction {
    /// Begin a graph transaction
    fn begin_transaction(&mut self) -> Result<(), OxidbError>;

    /// Commit graph transaction
    fn commit_transaction(&mut self) -> Result<(), OxidbError>;

    /// Rollback graph transaction
    fn rollback_transaction(&mut self) -> Result<(), OxidbError>;
}

impl<T: GraphOperations + ?Sized> GraphOperations for Box<T> {
    fn add_node(&mut self, data: GraphData) -> Result<NodeId, OxidbError> {
        (**self).add_node(data)
    }

    fn add_edge(
        &mut self,
        from: NodeId,
        to: NodeId,
        relationship: Relationship,
        data: Option<GraphData>,
    ) -> Result<EdgeId, OxidbError> {
        (**self).add_edge(from, to, relationship, data)
    }

    fn get_node(&self, node_id: NodeId) -> Result<Option<Node>, OxidbError> {
        (**self).get_node(node_id)
    }

    fn get_edge(&self, edge_id: EdgeId) -> Result<Option<Edge>, OxidbError> {
        (**self).get_edge(edge_id)
    }

    fn remove_node(&mut self, node_id: NodeId) -> Result<bool, OxidbError> {
        (**self).remove_node(node_id)
    }

    fn remove_edge(&mut self, edge_id: EdgeId) -> Result<bool, OxidbError> {
        (**self).remove_edge(edge_id)
    }

    fn get_neighbors(
        &self,
        node_id: NodeId,
        direction: TraversalDirection,
    ) -> Result<Vec<NodeId>, OxidbError> {
        (**self).get_neighbors(node_id, direction)
    }
}

impl<T: GraphQuery + ?Sized> GraphQuery for Box<T> {
    fn find_nodes_by_property(
        &self,
        property: &str,
        value: &Value,
    ) -> Result<Vec<NodeId>, OxidbError> {
        (**self).find_nodes_by_property(property, value)
    }

    fn find_shortest_path(
        &self,
        from: NodeId,
        to: NodeId,
    ) -> Result<Option<Vec<NodeId>>, OxidbError> {
        (**self).find_shortest_path(from, to)
    }

    fn traverse(
        &self,
        start: NodeId,
        strategy: TraversalStrategy,
        max_depth: Option<usize>,
    ) -> Result<Vec<NodeId>, OxidbError> {
        (**self).traverse(start, strategy, max_depth)
    }

    fn count_nodes_with_relationship(
        &self,
        relationship: &Relationship,
        direction: TraversalDirection,
    ) -> Result<usize, OxidbError> {
        (**self).count_nodes_with_relationship(relationship, direction)
    }
}

impl<T: GraphTransaction + ?Sized> GraphTransaction for Box<T> {
    fn begin_transaction(&mut self) -> Result<(), OxidbError> {
        (**self).begin_transaction()
    }

    fn commit_transaction(&mut self) -> Result<(), OxidbError> {
        (**self).commit_transaction()
    }

    fn rollback_transaction(&mut self) -> Result<(), OxidbError> {
        (**self).rollback_transaction()
    }
}

/// Factory for creating graph instances following the Factory pattern
pub struct GraphFactory;

impl GraphFactory {
    /// Create a new in-memory graph store with full `GraphStore` capabilities
    /// Returns a trait object that provides `GraphOperations`, `GraphQuery`, and `GraphTransaction`
    pub fn create_memory_graph() -> Result<Box<dyn storage::GraphStore>, OxidbError> {
        Ok(Box::new(storage::InMemoryGraphStore::new()))
    }

    /// Create a persistent graph store with full `GraphStore` capabilities
    /// Returns a trait object that provides `GraphOperations`, `GraphQuery`, and `GraphTransaction`
    pub fn create_persistent_graph(
        path: impl AsRef<std::path::Path>,
    ) -> Result<Box<dyn storage::GraphStore>, OxidbError> {
        Ok(Box::new(storage::PersistentGraphStore::new(path)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_graph_factory_memory() {
        let graph = GraphFactory::create_memory_graph().unwrap();
        assert_eq!(graph.get_node(0).unwrap(), None);
        assert_eq!(graph.get_edge(0).unwrap(), None);
        assert!(graph
            .find_nodes_by_property("name", &Value::Text("Alice".into()))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_basic_graph_operations() {
        let mut graph = GraphFactory::create_memory_graph().unwrap();

        // Add nodes
        let node1_data = GraphData::new("user".to_string())
            .with_property("name".to_string(), Value::Text("Alice".to_string()));
        let node1_id = graph.add_node(node1_data).unwrap();

        let node2_data = GraphData::new("user".to_string())
            .with_property("name".to_string(), Value::Text("Bob".to_string()));
        let node2_id = graph.add_node(node2_data).unwrap();

        // Add edge
        let relationship = Relationship::new("FOLLOWS".to_string());
        let edge_id = graph.add_edge(node1_id, node2_id, relationship, None).unwrap();

        // Verify nodes exist
        assert!(graph.get_node(node1_id).unwrap().is_some());
        assert!(graph.get_node(node2_id).unwrap().is_some());
        assert!(graph.get_edge(edge_id).unwrap().is_some());

        // Check neighbors
        let neighbors = graph.get_neighbors(node1_id, TraversalDirection::Outgoing).unwrap();
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0], node2_id);
    }

    #[test]
    fn test_comprehensive_graph_store_capabilities() {
        let mut graph = GraphFactory::create_memory_graph().unwrap();

        // Test GraphOperations - basic CRUD operations
        let node1_data = GraphData::new("person".to_string())
            .with_property("name".to_string(), Value::Text("Alice".to_string()));
        let node1_id = graph.add_node(node1_data).unwrap();

        let node2_data = GraphData::new("person".to_string())
            .with_property("name".to_string(), Value::Text("Bob".to_string()));
        let node2_id = graph.add_node(node2_data).unwrap();

        let node3_data = GraphData::new("person".to_string())
            .with_property("name".to_string(), Value::Text("Charlie".to_string()));
        let node3_id = graph.add_node(node3_data).unwrap();

        // Add edges to create a path: Alice -> Bob -> Charlie
        let friendship = Relationship::new("FRIENDS".to_string());
        graph.add_edge(node1_id, node2_id, friendship.clone(), None).unwrap();
        graph.add_edge(node2_id, node3_id, friendship, None).unwrap();

        // Test GraphQuery - advanced querying capabilities
        // Find nodes by property
        let alice_nodes =
            graph.find_nodes_by_property("name", &Value::Text("Alice".to_string())).unwrap();
        assert_eq!(alice_nodes.len(), 1);
        assert_eq!(alice_nodes[0], node1_id);

        // Find shortest path
        assert_eq!(
            graph.find_shortest_path(node1_id, node3_id).unwrap(),
            Some(vec![node1_id, node2_id, node3_id])
        );

        // Test traversal
        let traversal_result =
            graph.traverse(node1_id, TraversalStrategy::BreadthFirst, Some(2)).unwrap();
        assert_eq!(traversal_result, vec![node1_id, node2_id, node3_id]);
        assert_eq!(
            graph.traverse(node1_id, TraversalStrategy::BreadthFirst, Some(1)).unwrap(),
            vec![node1_id, node2_id]
        );

        // Test GraphTransaction - transaction capabilities
        graph.begin_transaction().unwrap();

        // Add node in transaction
        let node4_data = GraphData::new("person".to_string())
            .with_property("name".to_string(), Value::Text("Diana".to_string()));
        let node4_id = graph.add_node(node4_data.clone()).unwrap();

        // Commit transaction
        graph.commit_transaction().unwrap();

        // Verify exact committed value before staging contradictory changes.
        assert_eq!(graph.get_node(node4_id).unwrap().unwrap().data, node4_data);
        let committed_node = graph.get_node(node2_id).unwrap().unwrap();

        // Stage a new node/edge and deletion of a bridge in the committed chain.
        graph.begin_transaction().unwrap();
        let temp_node_data = GraphData::new("temp".to_string());
        let temp_node_id = graph.add_node(temp_node_data.clone()).unwrap();
        let temp_edge_id =
            graph.add_edge(node1_id, temp_node_id, Relationship::new("TEMP".into()), None).unwrap();
        assert_eq!(graph.get_node(temp_node_id).unwrap().unwrap().data, temp_node_data);
        assert_eq!(graph.get_edge(temp_edge_id).unwrap().unwrap().to_node, temp_node_id);
        assert!(graph.remove_node(node2_id).unwrap());
        assert_eq!(graph.get_node(node2_id).unwrap(), None);
        assert_eq!(graph.find_shortest_path(node1_id, node3_id).unwrap(), None);

        // Rollback removes staged additions and restores deleted adjacency.
        graph.rollback_transaction().unwrap();
        assert_eq!(graph.get_node(temp_node_id).unwrap(), None);
        assert_eq!(graph.get_edge(temp_edge_id).unwrap(), None);
        assert_eq!(graph.get_node(node2_id).unwrap(), Some(committed_node));
        assert_eq!(
            graph.find_shortest_path(node1_id, node3_id).unwrap(),
            Some(vec![node1_id, node2_id, node3_id])
        );
        assert_eq!(graph.get_node(node4_id).unwrap().unwrap().data, node4_data);
    }

    #[test]
    fn test_persistent_graph_store_comprehensive_capabilities() {
        // Each process owns a separate path; no shared temporary filename.
        let temp_dir = tempfile::tempdir().unwrap();
        let storage_path = temp_dir.path().join("graph.db");

        // Test that create_persistent_graph returns full GraphStore capabilities
        let mut graph = GraphFactory::create_persistent_graph(&storage_path).unwrap();

        // Test GraphOperations - basic CRUD operations
        let node1_data = GraphData::new("person".to_string())
            .with_property("name".to_string(), Value::Text("Alice".to_string()));
        let node1_id = graph.add_node(node1_data).unwrap();

        let node2_data = GraphData::new("person".to_string())
            .with_property("name".to_string(), Value::Text("Bob".to_string()));
        let node2_id = graph.add_node(node2_data).unwrap();

        let node3_data = GraphData::new("person".to_string())
            .with_property("name".to_string(), Value::Text("Charlie".to_string()));
        let node3_id = graph.add_node(node3_data).unwrap();

        // Add edges to create a path: Alice -> Bob -> Charlie
        let friendship = Relationship::new("FRIENDS".to_string());
        graph.add_edge(node1_id, node2_id, friendship.clone(), None).unwrap();
        graph.add_edge(node2_id, node3_id, friendship, None).unwrap();

        // Test GraphQuery - advanced querying capabilities (now accessible!)
        let alice_nodes =
            graph.find_nodes_by_property("name", &Value::Text("Alice".to_string())).unwrap();
        assert_eq!(alice_nodes.len(), 1);
        assert_eq!(alice_nodes[0], node1_id);

        assert_eq!(
            graph.find_shortest_path(node1_id, node3_id).unwrap(),
            Some(vec![node1_id, node2_id, node3_id])
        );

        let traversal_result =
            graph.traverse(node1_id, TraversalStrategy::BreadthFirst, Some(2)).unwrap();
        assert_eq!(traversal_result, vec![node1_id, node2_id, node3_id]);

        // Test GraphTransaction - transaction capabilities (now accessible!)
        graph.begin_transaction().unwrap();

        let node4_data = GraphData::new("person".to_string())
            .with_property("name".to_string(), Value::Text("Diana".to_string()));
        let node4_id = graph.add_node(node4_data.clone()).unwrap();

        graph.commit_transaction().unwrap();

        // Read the committed snapshot through a separate store before the
        // writer is dropped (its Drop implementation can also flush).
        let reopened = GraphFactory::create_persistent_graph(&storage_path).unwrap();
        assert_eq!(reopened.get_node(node4_id).unwrap().unwrap().data, node4_data);
        assert_eq!(
            reopened.find_shortest_path(node1_id, node3_id).unwrap(),
            Some(vec![node1_id, node2_id, node3_id])
        );
        drop(reopened);

        // A rollback must not persist its transient node or destroy the bridge.
        graph.begin_transaction().unwrap();
        let rolled_back_id = graph.add_node(GraphData::new("temp".into())).unwrap();
        assert!(graph.remove_node(node2_id).unwrap());
        assert_eq!(graph.find_shortest_path(node1_id, node3_id).unwrap(), None);
        graph.rollback_transaction().unwrap();
        drop(graph);

        let reopened = GraphFactory::create_persistent_graph(&storage_path).unwrap();
        assert_eq!(reopened.get_node(rolled_back_id).unwrap(), None);
        assert_eq!(reopened.get_node(node4_id).unwrap().unwrap().data, node4_data);
        assert_eq!(
            reopened.find_shortest_path(node1_id, node3_id).unwrap(),
            Some(vec![node1_id, node2_id, node3_id])
        );
    }
}
