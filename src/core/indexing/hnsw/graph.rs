use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use tyche_core::{Counter, Seed, SplitMix64, UserDomain};

const HNSW_LAYER_DOMAIN: u64 = u64::from_le_bytes(*b"klhnsw01");
static HNSW_LAYER_DRAW: AtomicU64 = AtomicU64::new(0);

use super::error::{HnswError, HnswResult};
use super::node::{DistanceFunction, HnswNode, NodeId, Vector};

/// Priority queue item for distance-based searches
#[derive(Debug, Clone)]
pub struct SearchCandidate {
    pub node_id: NodeId,
    pub distance: f32,
}

pub(super) fn cmp_distance_min_heap(a: f32, b: f32) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less, // NaN sinks in BinaryHeap
        (false, true) => Ordering::Greater,
        (false, false) => b.total_cmp(&a),
    }
}

impl PartialEq for SearchCandidate {
    fn eq(&self, other: &Self) -> bool {
        let dist_eq = match (self.distance.is_nan(), other.distance.is_nan()) {
            (true, true) => true,
            (false, false) => self.distance.total_cmp(&other.distance).is_eq(),
            _ => false,
        };
        self.node_id == other.node_id && dist_eq
    }
}

impl Eq for SearchCandidate {}

impl Ord for SearchCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_distance_min_heap(self.distance, other.distance)
            .then_with(|| self.node_id.cmp(&other.node_id))
    }
}

impl PartialOrd for SearchCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// HNSW Graph structure managing the hierarchical navigable small world
#[derive(Debug)]
pub struct HnswGraph {
    /// All nodes in the graph
    pub(super) nodes: HashMap<NodeId, HnswNode>,

    /// Entry point node ID (highest layer node)
    entry_point: Option<NodeId>,

    /// Next node ID to assign
    next_node_id: NodeId,

    /// Vector dimension
    dimension: usize,

    /// Maximum connections per layer (M parameter)
    pub(super) max_connections: usize,

    /// Maximum connections for layer 0 (`M_L` parameter, typically 2*M)
    pub(super) max_connections_layer0: usize,

    /// Construction parameter (`ef_construction`)
    pub(super) ef_construction: usize,

    /// Distance function to use
    pub(super) distance_function: DistanceFunction,

    /// Maximum layer level
    pub(super) max_layer: usize,

    /// Layer assignment probability multiplier (ml parameter)
    pub(super) ml: f64,
}

impl HnswGraph {
    /// Create a new HNSW graph
    pub fn new(
        dimension: usize,
        max_connections: usize,
        ef_construction: usize,
        distance_function: DistanceFunction,
    ) -> Self {
        Self {
            nodes: HashMap::new(),
            entry_point: None,
            next_node_id: 0,
            dimension,
            max_connections,
            max_connections_layer0: max_connections * 2,
            ef_construction,
            distance_function,
            max_layer: 0,
            ml: if max_connections > 1 { 1.0 / (max_connections as f64).ln() } else { 0.0 },
        }
    }

    pub fn clear(&mut self) {
        self.nodes.clear();
        self.entry_point = None;
        self.next_node_id = 0;
        self.max_layer = 0;
    }

    /// Get the number of nodes in the graph
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Check if the graph is empty
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Get entry point node ID
    pub const fn entry_point(&self) -> Option<NodeId> {
        self.entry_point
    }

    /// Get a node by ID
    pub fn get_node(&self, node_id: NodeId) -> Option<&HnswNode> {
        self.nodes.get(&node_id)
    }

    /// Get a mutable node by ID
    #[allow(dead_code)]
    pub fn get_node_mut(&mut self, node_id: NodeId) -> Option<&mut HnswNode> {
        self.nodes.get_mut(&node_id)
    }

    /// Generate random layer for a new node using `tyche-core` open-unit counter draw.
    ///
    /// Uses `open_unit::<f64>` so `u` is strictly in `(0, 1)`, avoiding `-0.0.ln()` singularities.
    pub fn random_layer(&self) -> usize {
        let draw = HNSW_LAYER_DRAW.fetch_add(1, AtomicOrdering::Relaxed);
        let u = Counter::<UserDomain<HNSW_LAYER_DOMAIN>, SplitMix64>::open_unit::<f64>(
            Seed::new(0x4B4C_4549_4F48_4E53),
            self.next_node_id as u64,
            draw,
        );
        let level = (-u.ln() * self.ml).floor() as usize;
        level.min(16) // Cap at reasonable maximum
    }

    /// Calculate distance between two vectors
    pub fn distance(&self, a: &Vector, b: &Vector) -> f32 {
        self.distance_function.calculate(a, b)
    }

    /// Insert a new vector into the graph
    pub fn insert_node(&mut self, vector: Vector, primary_key: Vec<u8>) -> HnswResult<NodeId> {
        if vector.len() != self.dimension {
            return Err(HnswError::DimensionMismatch {
                expected: self.dimension,
                actual: vector.len(),
            });
        }

        let node_id = self.next_node_id;
        self.next_node_id = self.next_node_id.saturating_add(1);

        let layer = self.random_layer();
        let new_node = HnswNode::new(node_id, vector.clone(), primary_key, layer);

        if self.is_empty() {
            self.entry_point = Some(node_id);
            self.max_layer = layer;
            self.nodes.insert(node_id, new_node);
            return Ok(node_id);
        }

        let mut current_closest = vec![self.entry_point.ok_or(HnswError::EmptyGraph)?];
        for lc in (layer + 1..=self.max_layer).rev() {
            current_closest = self.search_layer(&vector, &current_closest, 1, lc)?;
        }

        // Insert before connecting/pruning so neighbor pruning sees this node's vector.
        self.nodes.insert(node_id, new_node);
        for lc in (0..=layer).rev() {
            let candidates =
                self.search_layer(&vector, &current_closest, self.ef_construction, lc)?;
            let max_conn = if lc == 0 { self.max_connections_layer0 } else { self.max_connections };
            let neighbors = self.select_neighbors_simple(&vector, &candidates, max_conn)?;
            for &neighbor_id in &neighbors {
                let connected =
                    self.nodes.get_mut(&neighbor_id).is_some_and(|n| n.add_connection(lc, node_id));
                if connected {
                    if let Some(n) = self.nodes.get_mut(&node_id) {
                        n.add_connection(lc, neighbor_id);
                    }
                    self.prune_connections(neighbor_id, lc, max_conn)?;
                }
            }
            current_closest = neighbors;
        }

        if layer > self.max_layer {
            self.entry_point = Some(node_id);
            self.max_layer = layer;
        }
        Ok(node_id)
    }

    /// Search for k nearest neighbors
    pub fn search(&self, query: &Vector, k: usize) -> HnswResult<Vec<NodeId>> {
        if query.len() != self.dimension {
            return Err(HnswError::DimensionMismatch {
                expected: self.dimension,
                actual: query.len(),
            });
        }

        if self.is_empty() {
            return Ok(Vec::new());
        }

        let entry_point = self.entry_point.ok_or(HnswError::EmptyGraph)?;
        let mut current_closest = vec![entry_point];

        // Search from top layer down to layer 1
        for lc in (1..=self.max_layer).rev() {
            current_closest = self.search_layer(query, &current_closest, 1, lc)?;
        }

        // Search layer 0 with ef = max(ef_construction, k)
        let ef = self.ef_construction.max(k);
        let candidates = self.search_layer(query, &current_closest, ef, 0)?;

        // Return top k candidates
        Ok(candidates.into_iter().take(k).collect())
    }

    /// Search within a specific layer
    fn search_layer(
        &self,
        query: &Vector,
        entry_points: &[NodeId],
        num_closest: usize,
        layer: usize,
    ) -> HnswResult<Vec<NodeId>> {
        let mut visited = std::collections::HashSet::new();
        let mut candidates = BinaryHeap::new();
        let mut w = BinaryHeap::new();

        // Initialize with entry points
        for &ep in entry_points {
            if let Some(node) = self.get_node(ep) {
                let distance = self.distance(query, &node.vector);
                candidates.push(SearchCandidate { node_id: ep, distance });
                w.push(SearchCandidate {
                    node_id: ep,
                    distance: -distance, // Negative for max-heap behavior
                });
                visited.insert(ep);
            }
        }

        while let Some(candidate) = candidates.pop() {
            // Get furthest point in w
            let furthest = w.peek().map_or(f32::INFINITY, |c| -c.distance);

            if candidate.distance > furthest {
                break;
            }

            // Check neighbors
            if let Some(node) = self.get_node(candidate.node_id) {
                if let Some(connections) = node.connections_at_layer(layer) {
                    for &neighbor_id in connections {
                        if !visited.contains(&neighbor_id) {
                            visited.insert(neighbor_id);

                            if let Some(neighbor) = self.get_node(neighbor_id) {
                                let distance = self.distance(query, &neighbor.vector);

                                if w.len() < num_closest {
                                    candidates
                                        .push(SearchCandidate { node_id: neighbor_id, distance });
                                    w.push(SearchCandidate {
                                        node_id: neighbor_id,
                                        distance: -distance,
                                    });
                                } else if let Some(furthest) = w.peek() {
                                    if distance < -furthest.distance {
                                        candidates.push(SearchCandidate {
                                            node_id: neighbor_id,
                                            distance,
                                        });
                                        w.pop();
                                        w.push(SearchCandidate {
                                            node_id: neighbor_id,
                                            distance: -distance,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Convert max-heap to sorted result (closest first, NaN last)
        let mut result: Vec<_> = w.into_vec();
        result.sort_by(|a, b| cmp_distance_min_heap(-b.distance, -a.distance));

        Ok(result.into_iter().map(|c| c.node_id).collect())
    }

    /// Simple neighbor selection (closest neighbors)
    fn select_neighbors_simple(
        &self,
        query: &Vector,
        candidates: &[NodeId],
        max_neighbors: usize,
    ) -> HnswResult<Vec<NodeId>> {
        let mut scored_candidates: Vec<_> = candidates
            .iter()
            .filter_map(|&node_id| {
                self.get_node(node_id).map(|node| SearchCandidate {
                    node_id,
                    distance: self.distance(query, &node.vector),
                })
            })
            .collect();

        scored_candidates.sort_by(|a, b| cmp_distance_min_heap(b.distance, a.distance));

        Ok(scored_candidates.into_iter().take(max_neighbors).map(|c| c.node_id).collect())
    }

    /// Prune connections for a node if it exceeds maximum
    fn prune_connections(
        &mut self,
        node_id: NodeId,
        layer: usize,
        max_connections: usize,
    ) -> HnswResult<()> {
        if let Some(node) = self.nodes.get(&node_id) {
            if node.connection_count_at_layer(layer) <= max_connections {
                return Ok(());
            }

            // Get current connections and their distances
            let connections: Vec<NodeId> = node
                .connections_at_layer(layer)
                .unwrap_or(&std::collections::HashSet::new())
                .iter()
                .copied()
                .collect();

            let node_vector = node.vector.clone();

            // Find closest connections to keep
            let to_keep =
                self.select_neighbors_simple(&node_vector, &connections, max_connections)?;

            // Remove connections not in the keep list
            let to_remove: Vec<NodeId> =
                connections.into_iter().filter(|id| !to_keep.contains(id)).collect();

            // Update connections
            if let Some(node) = self.nodes.get_mut(&node_id) {
                for &remove_id in &to_remove {
                    node.remove_connection(layer, remove_id);
                }
            }

            // Remove bidirectional connections
            for remove_id in to_remove {
                if let Some(neighbor) = self.nodes.get_mut(&remove_id) {
                    neighbor.remove_connection(layer, node_id);
                }
            }
        }

        Ok(())
    }

    /// Remove a node from the graph
    pub fn remove_node(&mut self, node_id: NodeId) -> HnswResult<bool> {
        if self.nodes.remove(&node_id).is_some() {
            for neighbor in self.nodes.values_mut() {
                for connections in &mut neighbor.connections {
                    connections.remove(&node_id);
                }
            }
            if self.entry_point == Some(node_id) {
                self.entry_point = self.find_new_entry_point();
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Find a new entry point after the current one is removed
    fn find_new_entry_point(&mut self) -> Option<NodeId> {
        let mut max_layer = 0;
        let mut entry_candidate = None;

        for (node_id, node) in &self.nodes {
            if node.layer >= max_layer {
                max_layer = node.layer;
                entry_candidate = Some(*node_id);
            }
        }

        self.max_layer = max_layer;
        entry_candidate
    }
}

#[cfg(test)]
mod tests;
