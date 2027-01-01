//! Graph storage implementations for Oxidb
//!
//! This module provides both in-memory and persistent storage for graph data.
//! Following SOLID principles with clear separation of concerns and ACID compliance.

use super::types::{Edge, EdgeId, GraphData, Node, NodeId, Relationship};
use super::{GraphOperations, GraphQuery, GraphTransaction, TraversalDirection};
use crate::core::common::types::Value;
use crate::core::common::OxidbError;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

/// Serializable representation of graph data for persistent storage
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerializedGraphData<N = Vec<Node>, E = Vec<Edge>> {
    nodes: N,
    edges: E,
    next_node_id: NodeId,
    next_edge_id: EdgeId,
}

// Keep the original JSON arrays and field order, borrowing each record for
// just one serializer call. Hash table iteration order remains unspecified.
#[cfg(any(unix, windows))]
struct Records<'a, K, V>(&'a HashMap<K, V>);

#[cfg(any(unix, windows))]
impl<K, V: Serialize> Serialize for Records<'_, K, V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.values())
    }
}

/// Graph storage trait for abstraction (Dependency Inversion Principle)
pub trait GraphStorage: Send + Sync {
    fn store_node(&mut self, node: Node) -> Result<(), OxidbError>;
    fn store_edge(&mut self, edge: Edge) -> Result<(), OxidbError>;
    fn load_node(&self, id: NodeId) -> Result<Option<Node>, OxidbError>;
    fn load_edge(&self, id: EdgeId) -> Result<Option<Edge>, OxidbError>;
    fn remove_node_storage(&mut self, id: NodeId) -> Result<bool, OxidbError>;
    fn remove_edge_storage(&mut self, id: EdgeId) -> Result<bool, OxidbError>;
    fn load_all_nodes(&self) -> Result<Vec<Node>, OxidbError>;
    fn load_all_edges(&self) -> Result<Vec<Edge>, OxidbError>;
    fn flush(&mut self) -> Result<(), OxidbError>;
}

/// Graph store trait combining storage and operations
pub trait GraphStore: GraphOperations + GraphQuery + GraphTransaction + Send + Sync {}

impl<T: GraphStore + ?Sized> GraphStore for Box<T> {}

/// In-memory graph storage implementation (KISS principle - keep it simple)
#[derive(Debug)]
pub struct InMemoryGraphStore {
    nodes: HashMap<NodeId, Node>,
    edges: HashMap<EdgeId, Edge>,
    node_edges: HashMap<NodeId, HashSet<EdgeId>>, // Node -> Edge mapping for fast traversal
    next_node_id: NodeId,
    next_edge_id: EdgeId,
    transaction_active: bool,
    transaction_nodes: HashMap<NodeId, Node>, // Transaction staging
    transaction_edges: HashMap<EdgeId, Edge>, // Transaction staging
    deleted_transaction_nodes: HashSet<NodeId>, // Tombstones for committed node deletes
    deleted_transaction_edges: HashSet<EdgeId>, // Tombstones for committed edge deletes
}

impl InMemoryGraphStore {
    /// Create a new in-memory graph store
    #[must_use]
    pub fn new() -> Self {
        Self {
            nodes: HashMap::new(),
            edges: HashMap::new(),
            node_edges: HashMap::new(),
            next_node_id: 1,
            next_edge_id: 1,
            transaction_active: false,
            transaction_nodes: HashMap::new(),
            transaction_edges: HashMap::new(),
            deleted_transaction_nodes: HashSet::new(),
            deleted_transaction_edges: HashSet::new(),
        }
    }

    fn node_exists(&self, node_id: NodeId) -> bool {
        if self.transaction_active {
            if self.deleted_transaction_nodes.contains(&node_id) {
                return false;
            }
            if self.transaction_nodes.contains_key(&node_id) {
                return true;
            }
        }
        self.nodes.contains_key(&node_id)
    }

    fn active_edge(&self, edge_id: EdgeId) -> Option<&Edge> {
        if self.transaction_active {
            if self.deleted_transaction_edges.contains(&edge_id) {
                return None;
            }
            if let Some(edge) = self.transaction_edges.get(&edge_id) {
                return Some(edge);
            }
        }
        self.edges.get(&edge_id)
    }

    /// Get next available node ID
    fn next_node_id(&mut self) -> NodeId {
        let id = self.next_node_id;
        self.next_node_id = self.next_node_id.saturating_add(1);
        id
    }

    /// Get next available edge ID
    fn next_edge_id(&mut self) -> EdgeId {
        let id = self.next_edge_id;
        self.next_edge_id = self.next_edge_id.saturating_add(1);
        id
    }

    /// Add edge to node mapping
    fn add_edge_to_node(&mut self, node_id: NodeId, edge_id: EdgeId) {
        self.node_edges.entry(node_id).or_default().insert(edge_id);
    }

    /// Remove edge from node mapping
    fn remove_edge_from_node(&mut self, node_id: NodeId, edge_id: EdgeId) {
        if let Some(edges) = self.node_edges.get_mut(&node_id) {
            edges.remove(&edge_id);
            if edges.is_empty() {
                self.node_edges.remove(&node_id);
            }
        }
    }
}

impl Default for InMemoryGraphStore {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphOperations for InMemoryGraphStore {
    fn add_node(&mut self, data: GraphData) -> Result<NodeId, OxidbError> {
        let id = self.next_node_id();
        let node = Node::new(id, data);

        if self.transaction_active {
            self.transaction_nodes.insert(id, node);
        } else {
            self.nodes.insert(id, node);
        }

        Ok(id)
    }

    fn add_edge(
        &mut self,
        from: NodeId,
        to: NodeId,
        relationship: Relationship,
        data: Option<GraphData>,
    ) -> Result<EdgeId, OxidbError> {
        // Verify nodes exist (respecting staged adds and deletes)
        if !self.node_exists(from) {
            return Err(OxidbError::InvalidInput {
                message: format!("From node {from} does not exist"),
            });
        }

        if !self.node_exists(to) {
            return Err(OxidbError::InvalidInput {
                message: format!("To node {to} does not exist"),
            });
        }

        let id = self.next_edge_id();
        let edge = Edge::new(id, from, to, relationship, data);

        if self.transaction_active {
            self.transaction_edges.insert(id, edge);
        } else {
            self.edges.insert(id, edge);
            self.add_edge_to_node(from, id);
            if from != to {
                // Avoid duplicate entries for self-loops
                self.add_edge_to_node(to, id);
            }
        }

        Ok(id)
    }

    fn get_node(&self, node_id: NodeId) -> Result<Option<Node>, OxidbError> {
        if self.transaction_active {
            if self.deleted_transaction_nodes.contains(&node_id) {
                return Ok(None);
            }
            if let Some(node) = self.transaction_nodes.get(&node_id) {
                return Ok(Some(node.clone()));
            }
        }

        Ok(self.nodes.get(&node_id).cloned())
    }

    fn get_edge(&self, edge_id: EdgeId) -> Result<Option<Edge>, OxidbError> {
        Ok(self.active_edge(edge_id).cloned())
    }

    fn remove_node(&mut self, node_id: NodeId) -> Result<bool, OxidbError> {
        if !self.node_exists(node_id) {
            return Ok(false);
        }

        // Collect all incident edges from committed and staged state
        let mut incident_edges: Vec<EdgeId> =
            self.node_edges.get(&node_id).into_iter().flatten().copied().collect();
        if self.transaction_active {
            for (&edge_id, edge) in &self.transaction_edges {
                if edge.from_node == node_id || edge.to_node == node_id {
                    incident_edges.push(edge_id);
                }
            }
        }
        incident_edges.sort_unstable();
        incident_edges.dedup();
        for edge_id in incident_edges {
            self.remove_edge(edge_id)?;
        }

        if self.transaction_active {
            let removed_staged = self.transaction_nodes.remove(&node_id).is_some();
            let removed_committed =
                self.nodes.contains_key(&node_id) && self.deleted_transaction_nodes.insert(node_id);
            Ok(removed_staged || removed_committed)
        } else {
            self.node_edges.remove(&node_id);
            Ok(self.nodes.remove(&node_id).is_some())
        }
    }

    fn remove_edge(&mut self, edge_id: EdgeId) -> Result<bool, OxidbError> {
        if self.transaction_active {
            let removed_staged = self.transaction_edges.remove(&edge_id).is_some();
            let removed_committed =
                self.edges.contains_key(&edge_id) && self.deleted_transaction_edges.insert(edge_id);
            Ok(removed_staged || removed_committed)
        } else if let Some(edge) = self.edges.remove(&edge_id) {
            self.remove_edge_from_node(edge.from_node, edge_id);
            self.remove_edge_from_node(edge.to_node, edge_id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn get_neighbors(
        &self,
        node_id: NodeId,
        direction: TraversalDirection,
    ) -> Result<Vec<NodeId>, OxidbError> {
        let mut neighbors = Vec::new();
        let mut push_edge = |edge: &Edge| match direction {
            TraversalDirection::Outgoing => {
                if edge.from_node == node_id && self.node_exists(edge.to_node) {
                    neighbors.push(edge.to_node);
                }
            }
            TraversalDirection::Incoming => {
                if edge.to_node == node_id && self.node_exists(edge.from_node) {
                    neighbors.push(edge.from_node);
                }
            }
            TraversalDirection::Both => {
                if edge.from_node == node_id && self.node_exists(edge.to_node) {
                    neighbors.push(edge.to_node);
                } else if edge.to_node == node_id && self.node_exists(edge.from_node) {
                    neighbors.push(edge.from_node);
                }
            }
        };

        if let Some(edge_ids) = self.node_edges.get(&node_id) {
            for &edge_id in edge_ids {
                if let Some(edge) = self.active_edge(edge_id) {
                    push_edge(edge);
                }
            }
        }
        if self.transaction_active {
            for (&edge_id, edge) in &self.transaction_edges {
                if !self.deleted_transaction_edges.contains(&edge_id)
                    && (edge.from_node == node_id || edge.to_node == node_id)
                {
                    push_edge(edge);
                }
            }
        }

        neighbors.sort_unstable();
        neighbors.dedup();
        Ok(neighbors)
    }
}

impl GraphQuery for InMemoryGraphStore {
    fn find_nodes_by_property(
        &self,
        property: &str,
        value: &Value,
    ) -> Result<Vec<NodeId>, OxidbError> {
        let mut matching_nodes = Vec::new();

        for (node_id, node) in &self.nodes {
            if self.transaction_active && self.deleted_transaction_nodes.contains(node_id) {
                continue;
            }
            if let Some(prop_value) = node.get_property(property) {
                if prop_value == value {
                    matching_nodes.push(*node_id);
                }
            }
        }

        // Also check transaction staging
        if self.transaction_active {
            for (node_id, node) in &self.transaction_nodes {
                if self.deleted_transaction_nodes.contains(node_id) {
                    continue;
                }
                if let Some(prop_value) = node.get_property(property) {
                    if prop_value == value {
                        matching_nodes.push(*node_id);
                    }
                }
            }
        }

        matching_nodes.sort_unstable();
        matching_nodes.dedup();
        Ok(matching_nodes)
    }

    fn find_shortest_path(
        &self,
        from: NodeId,
        to: NodeId,
    ) -> Result<Option<Vec<NodeId>>, OxidbError> {
        if !self.node_exists(from) || !self.node_exists(to) {
            return Ok(None);
        }
        if from == to {
            return Ok(Some(vec![from]));
        }

        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        let mut parent = HashMap::new();

        queue.push_back(from);
        visited.insert(from);

        while let Some(current) = queue.pop_front() {
            let neighbors = self.get_neighbors(current, TraversalDirection::Both)?;

            for neighbor in neighbors {
                if !visited.contains(&neighbor) {
                    visited.insert(neighbor);
                    parent.insert(neighbor, current);
                    queue.push_back(neighbor);

                    if neighbor == to {
                        // Reconstruct path
                        let mut path = Vec::new();
                        let mut current_node = to;

                        while let Some(&prev) = parent.get(&current_node) {
                            path.push(current_node);
                            current_node = prev;
                        }
                        path.push(from);
                        path.reverse();

                        return Ok(Some(path));
                    }
                }
            }
        }

        Ok(None) // No path found
    }

    fn traverse(
        &self,
        start: NodeId,
        strategy: super::TraversalStrategy,
        max_depth: Option<usize>,
    ) -> Result<Vec<NodeId>, OxidbError> {
        if !self.node_exists(start) {
            return Ok(Vec::new());
        }
        let mut visited = Vec::new();
        let mut to_visit = VecDeque::new();
        let mut visited_set = HashSet::new();

        to_visit.push_back((start, 0));

        while let Some((current, depth)) = to_visit.pop_front() {
            if let Some(max_d) = max_depth {
                if depth > max_d {
                    continue;
                }
            }

            if visited_set.contains(&current) {
                continue;
            }

            visited_set.insert(current);
            visited.push(current);

            let neighbors = self.get_neighbors(current, TraversalDirection::Both)?;

            match strategy {
                super::TraversalStrategy::BreadthFirst => {
                    for neighbor in neighbors {
                        if !visited_set.contains(&neighbor) {
                            to_visit.push_back((neighbor, depth + 1));
                        }
                    }
                }
                super::TraversalStrategy::DepthFirst => {
                    for neighbor in neighbors.into_iter().rev() {
                        if !visited_set.contains(&neighbor) {
                            to_visit.push_front((neighbor, depth + 1));
                        }
                    }
                }
            }
        }

        Ok(visited)
    }

    fn count_nodes_with_relationship(
        &self,
        relationship: &Relationship,
        direction: TraversalDirection,
    ) -> Result<usize, OxidbError> {
        let mut counted_nodes = HashSet::new();

        let mut count_edge = |edge: &Edge| {
            if edge.relationship.name == relationship.name {
                match direction {
                    TraversalDirection::Outgoing => {
                        counted_nodes.insert(edge.from_node);
                    }
                    TraversalDirection::Incoming => {
                        counted_nodes.insert(edge.to_node);
                    }
                    TraversalDirection::Both => {
                        counted_nodes.insert(edge.from_node);
                        counted_nodes.insert(edge.to_node);
                    }
                }
            }
        };

        for (edge_id, edge) in &self.edges {
            if self.transaction_active && self.deleted_transaction_edges.contains(edge_id) {
                continue;
            }
            count_edge(edge);
        }
        if self.transaction_active {
            for (edge_id, edge) in &self.transaction_edges {
                if !self.deleted_transaction_edges.contains(edge_id) {
                    count_edge(edge);
                }
            }
        }

        Ok(counted_nodes.len())
    }
}

impl GraphTransaction for InMemoryGraphStore {
    fn begin_transaction(&mut self) -> Result<(), OxidbError> {
        if self.transaction_active {
            return Err(OxidbError::Transaction("Transaction already active".to_string()));
        }

        self.transaction_active = true;
        self.transaction_nodes.clear();
        self.transaction_edges.clear();
        self.deleted_transaction_nodes.clear();
        self.deleted_transaction_edges.clear();
        Ok(())
    }

    fn commit_transaction(&mut self) -> Result<(), OxidbError> {
        if !self.transaction_active {
            return Err(OxidbError::Transaction("No active transaction to commit".to_string()));
        }

        // Validate that no staged edge would dangle after applying tombstones.
        for edge in self.transaction_edges.values() {
            if !self.node_exists(edge.from_node) || !self.node_exists(edge.to_node) {
                return Err(OxidbError::InvalidInput {
                    message: format!(
                        "Staged edge {} references missing node(s) ({} -> {})",
                        edge.id, edge.from_node, edge.to_node
                    ),
                });
            }
        }

        // Apply staged deletions first.
        let edges_to_delete: Vec<EdgeId> = self.deleted_transaction_edges.drain().collect();
        for edge_id in edges_to_delete {
            if let Some(edge) = self.edges.remove(&edge_id) {
                self.remove_edge_from_node(edge.from_node, edge_id);
                self.remove_edge_from_node(edge.to_node, edge_id);
            }
        }
        let nodes_to_delete: Vec<NodeId> = self.deleted_transaction_nodes.drain().collect();
        for node_id in nodes_to_delete {
            self.nodes.remove(&node_id);
            if let Some(edge_ids) = self.node_edges.remove(&node_id) {
                for edge_id in edge_ids {
                    if let Some(edge) = self.edges.remove(&edge_id) {
                        self.remove_edge_from_node(edge.from_node, edge_id);
                        self.remove_edge_from_node(edge.to_node, edge_id);
                    }
                }
            }
        }

        // Apply staged additions.
        for (id, node) in self.transaction_nodes.drain() {
            self.nodes.insert(id, node);
        }

        let edges_to_add: Vec<_> = self.transaction_edges.drain().collect();
        for (id, edge) in edges_to_add {
            self.add_edge_to_node(edge.from_node, id);
            if edge.from_node != edge.to_node {
                self.add_edge_to_node(edge.to_node, id);
            }
            self.edges.insert(id, edge);
        }

        self.transaction_active = false;
        Ok(())
    }

    fn rollback_transaction(&mut self) -> Result<(), OxidbError> {
        if !self.transaction_active {
            return Err(OxidbError::Transaction("No active transaction to rollback".to_string()));
        }

        // Discard all transaction changes
        self.transaction_nodes.clear();
        self.transaction_edges.clear();
        self.deleted_transaction_nodes.clear();
        self.deleted_transaction_edges.clear();
        self.transaction_active = false;
        Ok(())
    }
}

impl GraphStore for InMemoryGraphStore {}

/// Single-writer graph storage in a trusted, stable local directory.
/// Flush publishes a complete snapshot with process-interruption protection.
/// It does not request durable sync or provide concurrent edit isolation.
/// Existing files must support Consus protected replacement.
#[derive(Debug)]
pub struct PersistentGraphStore {
    storage_path: std::path::PathBuf,
    published: bool,
    memory_store: InMemoryGraphStore,
    dirty: bool, // Track if data has been modified since last save
    auto_flush_threshold: Option<usize>, // Optional: auto-flush after N operations
    operation_count: usize,
}

impl PersistentGraphStore {
    /// Open a persistent graph, or initialize an empty store at an absent path.
    ///
    /// An existing file must contain a serialized graph (including a valid empty
    /// graph). Read and decoding failures are returned rather than silently
    /// opening an empty store that could later overwrite the existing file.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, OxidbError> {
        let storage_path = path.as_ref().to_path_buf();
        let memory_store = InMemoryGraphStore::new();

        let mut store = Self {
            storage_path,
            published: false,
            memory_store,
            dirty: false,
            auto_flush_threshold: None,
            operation_count: 0,
        };

        store.load_from_disk()?;
        Ok(store)
    }

    /// Create a new persistent graph store with auto-flush after N operations
    pub fn with_auto_flush(path: impl AsRef<Path>, threshold: usize) -> Result<Self, OxidbError> {
        let mut store = Self::new(path)?;
        store.auto_flush_threshold = Some(threshold);
        Ok(store)
    }

    /// Explicitly flush changes to disk
    pub fn flush(&mut self) -> Result<(), OxidbError> {
        if self.dirty {
            self.save_to_disk()?;
            self.published = true;
            self.dirty = false;
        }
        Ok(())
    }

    /// Check if there are uncommitted changes
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Mark data as modified and potentially trigger auto-flush
    fn mark_dirty(&mut self) -> Result<(), OxidbError> {
        self.dirty = true;
        self.operation_count += 1;

        // Auto-flush if threshold is reached
        if let Some(threshold) = self.auto_flush_threshold {
            if self.operation_count >= threshold {
                self.flush()?;
                self.operation_count = 0;
            }
        }

        Ok(())
    }

    /// Load graph data from disk
    fn load_from_disk(&mut self) -> Result<(), OxidbError> {
        #[cfg(any(unix, windows))]
        let read = consus_io::staged::open_regular(&self.storage_path).and_then(|mut file| {
            use std::io::Read;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        #[cfg(not(any(unix, windows)))]
        let read = std::fs::read(&self.storage_path);
        let data = match read {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // A dangling symlink is an existing path, not an empty store.
                if matches!(
                    std::fs::symlink_metadata(&self.storage_path),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound
                ) {
                    return Ok(());
                }
                return Err(OxidbError::Storage(format!("Failed to read graph storage: {error}")));
            }
            Err(error) => {
                return Err(OxidbError::Storage(format!("Failed to read graph storage: {error}")));
            }
        };

        let serialized_data: SerializedGraphData = serde_json::from_slice(&data)
            .map_err(|e| OxidbError::Storage(format!("Failed to deserialize graph data: {}", e)))?;

        // Populate memory store with loaded data
        self.memory_store.nodes.clear();
        self.memory_store.edges.clear();
        self.memory_store.node_edges.clear();

        // Load nodes
        for node in serialized_data.nodes {
            self.memory_store.nodes.insert(node.id, node);
        }

        // Load edges and build node-edge mappings
        for edge in serialized_data.edges {
            let edge_id = edge.id;
            let from_node = edge.from_node;
            let to_node = edge.to_node;

            self.memory_store.edges.insert(edge_id, edge);
            self.memory_store.add_edge_to_node(from_node, edge_id);
            self.memory_store.add_edge_to_node(to_node, edge_id);
        }

        // Update ID counters to prevent conflicts
        self.memory_store.next_node_id = serialized_data.next_node_id;
        self.memory_store.next_edge_id = serialized_data.next_edge_id;

        self.dirty = false;
        self.published = true;
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    fn save_to_disk(&self) -> Result<(), OxidbError> {
        Err(OxidbError::Storage("Staged graph publication is unavailable on this target".into()))
    }

    #[cfg(any(unix, windows))]
    fn save_to_disk(&self) -> Result<(), OxidbError> {
        // Only first publication may create directories. A missing parent
        // on replacement is an error and must stay missing for recovery.
        if let Some(parent) = self.storage_path.parent().filter(|_| !self.published) {
            std::fs::create_dir_all(parent).map_err(|e| {
                OxidbError::Storage(format!("Failed to create storage directory: {}", e))
            })?;
        }

        use consus_io::staged::{Mode, StagedWrite};
        use std::io::{BufWriter, Write};

        let mut stage = if self.published {
            StagedWrite::replace_preserving(&self.storage_path)
        } else {
            StagedWrite::new(&self.storage_path, Mode::Create)
        }
        .map_err(|e| OxidbError::Storage(format!("Failed to stage graph storage: {e}")))?;

        let snapshot = SerializedGraphData {
            nodes: Records(&self.memory_store.nodes),
            edges: Records(&self.memory_store.edges),
            next_node_id: self.memory_store.next_node_id,
            next_edge_id: self.memory_store.next_edge_id,
        };
        {
            // Avoid charging a full 32 KiB buffer for small snapshots. This
            // is a sizing hint only. Oversized records still stream normally.
            let records =
                self.memory_store.nodes.len().saturating_add(self.memory_store.edges.len());
            let capacity = records.saturating_mul(256).clamp(1024, 32 * 1024);
            let mut writer = BufWriter::with_capacity(capacity, stage.stream());
            serde_json::to_writer(&mut writer, &snapshot)
                .map_err(|e| OxidbError::Storage(format!("Failed to serialize graph data: {e}")))?;
            writer
                .flush()
                .map_err(|e| OxidbError::Storage(format!("Failed to flush graph data: {e}")))?;
        }
        stage
            .commit_visible()
            .map_err(|e| OxidbError::Storage(format!("Failed to publish graph data: {e}")))
    }
}

impl Drop for PersistentGraphStore {
    /// Ensure data is persisted when the store is dropped
    fn drop(&mut self) {
        if self.dirty {
            if let Err(e) = self.flush() {
                eprintln!("Warning: Failed to flush data during drop: {e:?}");
            }
        }
    }
}

// Delegate all operations to the in-memory store with efficient persistence
impl GraphOperations for PersistentGraphStore {
    fn add_node(&mut self, data: GraphData) -> Result<NodeId, OxidbError> {
        let result = self.memory_store.add_node(data);
        if result.is_ok() {
            self.mark_dirty()?; // Mark as dirty and potentially auto-flush
        }
        result
    }

    fn add_edge(
        &mut self,
        from: NodeId,
        to: NodeId,
        relationship: Relationship,
        data: Option<GraphData>,
    ) -> Result<EdgeId, OxidbError> {
        let result = self.memory_store.add_edge(from, to, relationship, data);
        if result.is_ok() {
            self.mark_dirty()?; // Mark as dirty and potentially auto-flush
        }
        result
    }

    fn get_node(&self, node_id: NodeId) -> Result<Option<Node>, OxidbError> {
        self.memory_store.get_node(node_id)
    }

    fn get_edge(&self, edge_id: EdgeId) -> Result<Option<Edge>, OxidbError> {
        self.memory_store.get_edge(edge_id)
    }

    fn remove_node(&mut self, node_id: NodeId) -> Result<bool, OxidbError> {
        let result = self.memory_store.remove_node(node_id);
        if result.is_ok() && result.as_ref().unwrap() == &true {
            self.mark_dirty()?; // Mark as dirty only if node was actually removed
        }
        result
    }

    fn remove_edge(&mut self, edge_id: EdgeId) -> Result<bool, OxidbError> {
        let result = self.memory_store.remove_edge(edge_id);
        if result.is_ok() && result.as_ref().unwrap() == &true {
            self.mark_dirty()?; // Mark as dirty only if edge was actually removed
        }
        result
    }

    fn get_neighbors(
        &self,
        node_id: NodeId,
        direction: TraversalDirection,
    ) -> Result<Vec<NodeId>, OxidbError> {
        self.memory_store.get_neighbors(node_id, direction)
    }
}

impl GraphQuery for PersistentGraphStore {
    fn find_nodes_by_property(
        &self,
        property: &str,
        value: &Value,
    ) -> Result<Vec<NodeId>, OxidbError> {
        self.memory_store.find_nodes_by_property(property, value)
    }

    fn find_shortest_path(
        &self,
        from: NodeId,
        to: NodeId,
    ) -> Result<Option<Vec<NodeId>>, OxidbError> {
        self.memory_store.find_shortest_path(from, to)
    }

    fn traverse(
        &self,
        start: NodeId,
        strategy: super::TraversalStrategy,
        max_depth: Option<usize>,
    ) -> Result<Vec<NodeId>, OxidbError> {
        self.memory_store.traverse(start, strategy, max_depth)
    }

    fn count_nodes_with_relationship(
        &self,
        relationship: &Relationship,
        direction: TraversalDirection,
    ) -> Result<usize, OxidbError> {
        self.memory_store.count_nodes_with_relationship(relationship, direction)
    }
}

impl GraphTransaction for PersistentGraphStore {
    fn begin_transaction(&mut self) -> Result<(), OxidbError> {
        self.memory_store.begin_transaction()
    }

    fn commit_transaction(&mut self) -> Result<(), OxidbError> {
        let result = self.memory_store.commit_transaction();
        if result.is_ok() {
            // Publish the in-memory commit. Failed publication remains retryable.
            self.dirty = true; // Ensure we persist even if no operations were marked dirty
            self.flush()?; // Propagate any disk errors to caller
        }
        result
    }

    fn rollback_transaction(&mut self) -> Result<(), OxidbError> {
        self.memory_store.rollback_transaction()
        // No need to persist on rollback - changes are discarded
    }
}

impl GraphStore for PersistentGraphStore {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_in_memory_graph_operations() {
        let mut store = InMemoryGraphStore::new();

        // Add nodes
        let node1_data = GraphData::new("user".to_string())
            .with_property("name".to_string(), Value::Text("Alice".to_string()));
        let node1_id = store.add_node(node1_data).unwrap();

        let node2_data = GraphData::new("user".to_string())
            .with_property("name".to_string(), Value::Text("Bob".to_string()));
        let node2_id = store.add_node(node2_data).unwrap();

        // Add edge
        let relationship = Relationship::new("FOLLOWS".to_string());
        let edge_id = store.add_edge(node1_id, node2_id, relationship, None).unwrap();

        // Test retrieval
        assert!(store.get_node(node1_id).unwrap().is_some());
        assert!(store.get_node(node2_id).unwrap().is_some());
        assert!(store.get_edge(edge_id).unwrap().is_some());

        // Test neighbors
        let neighbors = store.get_neighbors(node1_id, TraversalDirection::Outgoing).unwrap();
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0], node2_id);
    }

    #[test]
    fn test_graph_transactions() {
        let mut store = InMemoryGraphStore::new();

        // Start transaction
        store.begin_transaction().unwrap();

        // Add node in transaction
        let node_data = GraphData::new("test".to_string());
        let node_id = store.add_node(node_data).unwrap();

        // Node should not be visible outside transaction yet
        assert!(store.transaction_active);

        // Commit transaction
        store.commit_transaction().unwrap();

        // Node should now be visible
        assert!(store.get_node(node_id).unwrap().is_some());
        assert!(!store.transaction_active);
    }

    #[test]
    fn test_shortest_path() {
        let mut store = InMemoryGraphStore::new();

        // Create a simple path: 1 -> 2 -> 3
        let node1 = store.add_node(GraphData::new("node".to_string())).unwrap();
        let node2 = store.add_node(GraphData::new("node".to_string())).unwrap();
        let node3 = store.add_node(GraphData::new("node".to_string())).unwrap();

        let rel = Relationship::new("CONNECTS".to_string());
        store.add_edge(node1, node2, rel.clone(), None).unwrap();
        store.add_edge(node2, node3, rel, None).unwrap();

        // Find shortest path
        let path = store.find_shortest_path(node1, node3).unwrap().unwrap();
        assert_eq!(path, vec![node1, node2, node3]);
    }

    #[test]
    fn test_persistent_store_dirty_tracking() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage_path = temp_dir.path().join("test_graph.db");

        let mut store = PersistentGraphStore::new(&storage_path).unwrap();

        // Initially not dirty
        assert!(!store.is_dirty());

        // Add node should mark as dirty
        let node_data = GraphData::new("test".to_string());
        let node_id = store.add_node(node_data).unwrap();
        assert!(store.is_dirty());

        // Flush should clear dirty flag
        store.flush().unwrap();
        assert!(!store.is_dirty());

        // Remove node should mark as dirty
        store.remove_node(node_id).unwrap();
        assert!(store.is_dirty());
    }

    #[test]
    fn test_persistent_store_auto_flush() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage_path = temp_dir.path().join("test_graph_auto_flush.db");

        let mut store = PersistentGraphStore::with_auto_flush(&storage_path, 2).unwrap();

        // Add first node - should be dirty
        let node_data1 = GraphData::new("test1".to_string());
        store.add_node(node_data1).unwrap();
        assert!(store.is_dirty());

        // Add second node - should trigger auto-flush
        let node_data2 = GraphData::new("test2".to_string());
        store.add_node(node_data2).unwrap();
        assert!(!store.is_dirty()); // Auto-flushed
    }

    #[test]
    fn test_persistent_store_transaction_commit_persistence() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage_path = temp_dir.path().join("test_graph_transaction.db");

        let mut store = PersistentGraphStore::new(&storage_path).unwrap();

        // Start transaction
        store.begin_transaction().unwrap();

        // Add node in transaction
        let node_data = GraphData::new("test".to_string());
        store.add_node(node_data).unwrap();

        // Should not be dirty yet (changes are staged)
        // Note: This behavior depends on implementation details

        // Commit should flush to disk
        store.commit_transaction().unwrap();
        assert!(!store.is_dirty()); // Should be flushed
    }

    #[test]
    fn test_persistent_store_error_propagation() {
        let temp_dir = tempfile::tempdir().unwrap();
        // A regular file cannot be used as a parent directory on any platform.
        let blocker = temp_dir.path().join("blocked");
        let storage_path = blocker.join("test.db");
        let mut store = PersistentGraphStore::new(&storage_path).unwrap();
        std::fs::write(&blocker, b"blocker").unwrap();
        let node_data = GraphData::new("test".to_string());
        let node_id = store.add_node(node_data.clone()).unwrap();

        let error = store.flush().unwrap_err();
        assert!(matches!(
            error,
            OxidbError::Storage(message) if message.starts_with("Failed to create storage directory:")
        ));

        // Failed persistence neither discards unsaved nodes nor changes the blocker.
        assert!(store.is_dirty());
        assert_eq!(store.get_node(node_id).unwrap().unwrap().data, node_data);
        assert_eq!(std::fs::read(&blocker).unwrap(), b"blocker");
        assert!(!storage_path.exists());

        // After resolving the filesystem error, the same instance can be retried.
        std::fs::remove_file(&blocker).unwrap();
        store.flush().unwrap();
        assert!(!store.is_dirty());
        drop(store);

        let reopened = PersistentGraphStore::new(&storage_path).unwrap();
        assert!(!reopened.is_dirty());
        assert_eq!(reopened.get_node(node_id).unwrap().unwrap().data, node_data);
    }

    fn assert_existing_graph_rejected(original: &[u8]) {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("graph.db");
        std::fs::write(&path, original).unwrap();

        let mut result = PersistentGraphStore::new(&path);
        if let Ok(store) = &mut result {
            // This branch independently demonstrates the old data-loss behavior.
            store.add_node(GraphData::new("replacement".to_string())).unwrap();
            store.flush().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), original, "existing bytes were replaced");
        }
        assert!(matches!(
            result.unwrap_err(),
            OxidbError::Storage(message) if message.starts_with("Failed to deserialize graph data:")
        ));
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn test_persistent_store_rejects_corrupt_existing_graph() {
        assert_existing_graph_rejected(br#"{"nodes":[{"id":42"#);
    }

    #[test]
    fn test_persistent_store_rejects_empty_existing_graph() {
        assert_existing_graph_rejected(b"");
    }

    #[test]
    fn test_persistent_store_rejects_directory_as_graph() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("graph.db");
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            PersistentGraphStore::new(&path),
            Err(OxidbError::Storage(message)) if message.starts_with("Failed to read graph storage:")
        ));
        assert!(path.is_dir());
    }

    #[test]
    fn test_persistent_store_reopens_valid_empty_graph() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("graph.db");
        let mut store = PersistentGraphStore::new(&path).unwrap();
        let node = store.add_node(GraphData::new("removed".to_string())).unwrap();
        store.remove_node(node).unwrap();
        store.flush().unwrap();
        drop(store);

        let reopened = PersistentGraphStore::new(&path).unwrap();
        assert!(reopened.get_node(node).unwrap().is_none());
        assert!(!reopened.is_dirty());
    }

    #[cfg(unix)]
    #[test]
    fn test_persistent_store_rejects_dangling_symlink() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("graph.db");
        let target = temp_dir.path().join("absent.db");
        std::os::unix::fs::symlink(&target, &path).unwrap();

        assert!(matches!(
            PersistentGraphStore::new(&path),
            Err(OxidbError::Storage(message)) if message.starts_with("Failed to read graph storage:")
        ));
        assert_eq!(std::fs::read_link(&path).unwrap(), target);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn persistent_stream_retains_encoding_siblings_and_ids() {
        for filename in ["graph.db", "graph.tmp"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(filename);
            let sibling =
                dir.path().join(if filename == "graph.db" { "graph.tmp" } else { "graph.db" });
            std::fs::write(&sibling, b"unrelated").unwrap();
            let mut store = PersistentGraphStore::new(&path).unwrap();
            let from = store
                .add_node(
                    GraphData::new("α".into())
                        .with_property("quote".into(), Value::Text("line\n\"\\雪".repeat(8192))),
                )
                .unwrap();
            store.flush().unwrap();
            let to = store.add_node(GraphData::new("to".into())).unwrap();
            let edge = store
                .add_edge(
                    from,
                    to,
                    Relationship::new("visits".into()),
                    Some(GraphData::new("data".into())),
                )
                .unwrap();
            // Compute the old representation from the very same map iteration.
            let inner = &store.memory_store;
            let legacy: SerializedGraphData = SerializedGraphData {
                nodes: inner.nodes.values().cloned().collect(),
                edges: inner.edges.values().cloned().collect(),
                next_node_id: inner.next_node_id,
                next_edge_id: inner.next_edge_id,
            };
            let expected = serde_json::to_vec(&legacy).unwrap();
            store.flush().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), expected);
            assert_eq!(std::fs::read(&sibling).unwrap(), b"unrelated");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
            let mut reopened = PersistentGraphStore::new(&path).unwrap();
            assert_eq!(reopened.get_edge(edge).unwrap(), store.get_edge(edge).unwrap());
            assert_eq!(reopened.get_node(from).unwrap(), store.get_node(from).unwrap());
            assert_eq!(
                reopened.add_node(GraphData::new("next".into())).unwrap(),
                legacy.next_node_id
            );
            assert_eq!(
                reopened.add_edge(to, from, Relationship::new("return".into()), None).unwrap(),
                legacy.next_edge_id
            );
            reopened.flush().unwrap();
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn persistent_late_create_and_locked_replace_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.tmp");
        let mut store = PersistentGraphStore::new(&path).unwrap();
        let first = store.add_node(GraphData::new("one".into())).unwrap();
        std::fs::write(&path, b"winner").unwrap();
        assert!(store.flush().is_err());
        assert!(store.is_dirty());
        assert_eq!(std::fs::read(&path).unwrap(), b"winner");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        std::fs::remove_file(&path).unwrap();
        store.flush().unwrap();
        let old = std::fs::read(&path).unwrap();
        let lock = std::fs::File::open(&path).unwrap();
        lock.try_lock().unwrap();
        let second = store.add_node(GraphData::new("two".into())).unwrap();
        assert!(store.flush().is_err());
        assert!(store.is_dirty());
        drop(lock);
        assert_eq!(std::fs::read(&path).unwrap(), old);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        store.flush().unwrap();
        assert!(!store.is_dirty());
        let reopened = PersistentGraphStore::new(&path).unwrap();
        for id in [first, second] {
            assert_eq!(reopened.get_node(id).unwrap(), store.get_node(id).unwrap());
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn persistent_missing_parent_does_not_recreate_a_published_graph() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("graphs");
        let saved = dir.path().join("moved");
        let path = parent.join("data.db");
        let mut store = PersistentGraphStore::new(&path).unwrap();
        store.add_node(GraphData::new("original".into())).unwrap();
        store.flush().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let id = store.add_node(GraphData::new("pending".into())).unwrap();
        std::fs::rename(&parent, &saved).unwrap();
        assert!(store.flush().is_err());
        assert!(store.is_dirty());
        assert!(!parent.try_exists().unwrap());
        assert_eq!(std::fs::read(saved.join("data.db")).unwrap(), bytes);
        std::fs::rename(&saved, &parent).unwrap();
        store.flush().unwrap();
        assert!(!store.is_dirty());
        assert!(PersistentGraphStore::new(&path).unwrap().get_node(id).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn persistent_rejects_live_link_on_open_and_flush_and_preserves_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.tmp");
        let actual = dir.path().join("real");
        let mut store = PersistentGraphStore::new(&path).unwrap();
        store.add_node(GraphData::new("one".into())).unwrap();
        store.flush().unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::rename(&path, &actual).unwrap();
        let bytes = std::fs::read(&actual).unwrap();
        symlink(&actual, &path).unwrap();
        assert!(PersistentGraphStore::new(&path).is_err());
        let id = store.add_node(GraphData::new("two".into())).unwrap();
        assert!(store.flush().is_err());
        assert!(store.is_dirty());
        assert_eq!(std::fs::read_link(&path).unwrap(), actual);
        assert_eq!(std::fs::read(&actual).unwrap(), bytes);
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&actual, &path).unwrap();
        store.flush().unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o600);
        assert!(PersistentGraphStore::new(&path).unwrap().get_node(id).unwrap().is_some());
    }

    #[cfg(windows)]
    #[test]
    fn persistent_tmp_retains_protected_windows_acl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.tmp");
        let mut store = PersistentGraphStore::new(&path).unwrap();
        store.add_node(GraphData::new("first".into())).unwrap();
        store.flush().unwrap();
        let acl = |protect: bool| {
            let out = std::process::Command::new("powershell.exe")
                .env("GRAPH_FIXTURE",&path)
                .env("PROTECT",if protect {"yes"} else {"no"})
                .args(["-NoProfile","-NonInteractive","-Command",r#"
$ErrorActionPreference = 'Stop'
$p = $env:GRAPH_FIXTURE
if ($env:PROTECT -eq 'yes') {
  $a = [IO.File]::GetAccessControl($p)
  $a.SetAccessRuleProtection($true,$false)
  $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
  $a.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid,'FullControl','Allow'))
  [IO.File]::SetAccessControl($p,$a)
}
$a = [IO.File]::GetAccessControl($p)
if (!$a.AreAccessRulesProtected -or $a.Access.Count -ne 1 -or $a.Access[0].IsInherited) { throw 'ACL widened' }
$a.GetSecurityDescriptorSddlForm([Security.AccessControl.AccessControlSections]::Access -bor [Security.AccessControl.AccessControlSections]::Owner -bor [Security.AccessControl.AccessControlSections]::Group)
"#]).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            out.stdout
        };
        let expected = acl(true);
        let id = store.add_node(GraphData::new("second".into())).unwrap();
        store.flush().unwrap();
        assert_eq!(acl(false), expected);
        assert!(PersistentGraphStore::new(&path).unwrap().get_node(id).unwrap().is_some());
    }
}
