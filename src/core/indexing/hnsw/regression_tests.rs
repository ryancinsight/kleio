use std::cmp::Ordering;

use super::graph::{HnswGraph, SearchCandidate};
use super::node::{DistanceFunction, HnswNode};
use super::tree::HnswIndex;

#[test]
fn issue_141_hnsw_search_candidate_ord_is_total_with_nan() {
    let a = SearchCandidate { node_id: 1, distance: f32::NAN };
    let b = SearchCandidate { node_id: 2, distance: 1.0 };
    let c = SearchCandidate { node_id: 3, distance: 2.0 };

    // Must be reflexive, antisymmetric, and transitive even with NaN.
    assert_eq!(a.cmp(&a), Ordering::Equal);
    assert_eq!(a, a);
    assert_eq!(a.cmp(&b), b.cmp(&a).reverse());
    assert_eq!(b.cmp(&c), c.cmp(&b).reverse());

    let mut items = [a.clone(), c.clone(), b.clone(), a];
    items.sort();
    for pair in items.windows(2) {
        assert_ne!(pair[0].cmp(&pair[1]), Ordering::Greater);
    }
}

#[test]
fn issue_141_hnsw_ml_uses_ln_m() {
    let g16 = HnswGraph::new(3, 16, 200, DistanceFunction::Euclidean);
    let expected_16 = 1.0 / 16.0_f64.ln();
    assert!((g16.ml - expected_16).abs() < 1e-12, "expected ml={expected_16}, got {}", g16.ml);

    let g8 = HnswGraph::new(3, 8, 100, DistanceFunction::Euclidean);
    let expected_8 = 1.0 / 8.0_f64.ln();
    assert!((g8.ml - expected_8).abs() < 1e-12, "expected ml={expected_8}, got {}", g8.ml);

    // max_connections <= 1 must stay finite (no inf/NaN).
    let g1 = HnswGraph::new(3, 1, 10, DistanceFunction::Euclidean);
    assert!(g1.ml.is_finite() && g1.ml == 0.0);
}

#[test]
fn issue_141_hnsw_insert_node_keeps_symmetric_connections_when_pruning() {
    // Small max_connections forces pruning on layer 0 immediately.
    let mut graph = HnswGraph::new(2, 2, 16, DistanceFunction::Euclidean);
    for i in 0..20 {
        let angle = (i as f32) * 0.3;
        graph.insert_node(vec![angle.cos(), angle.sin()], format!("pk_{i}").into_bytes()).unwrap();
    }

    // Verify graph edge symmetry and no dangling node references across all layers.
    for (&id, node) in &graph.nodes {
        for (layer, conns) in node.connections.iter().enumerate() {
            for &neighbor_id in conns {
                let neighbor = graph.get_node(neighbor_id).unwrap_or_else(|| {
                    panic!("dangling edge {id} -> {neighbor_id} at layer {layer}")
                });
                assert!(
                    neighbor.has_connection(layer, id),
                    "asymmetric edge: {id} -> {neighbor_id} at layer {layer} missing reverse"
                );
            }
        }
    }
}

#[test]
fn issue_141_hnsw_remove_node_clears_upper_layer_dangling_links() {
    let mut graph = HnswGraph::new(2, 4, 16, DistanceFunction::Euclidean);
    let n0 = graph.insert_node(vec![0.0, 0.0], b"n0".to_vec()).unwrap();
    let n1 = graph.insert_node(vec![1.0, 0.0], b"n1".to_vec()).unwrap();

    // Explicitly create a higher-layer node referencing n0 on a layer above graph.max_layer.
    let mut high = HnswNode::new(99, vec![2.0, 0.0], b"high".to_vec(), graph.max_layer + 2);
    high.add_connection(graph.max_layer + 2, n0);
    high.add_connection(0, n0);
    graph.nodes.insert(99, high);
    graph.max_layer += 2;
    // Lower graph.max_layer below high's top connection to directly test > max_layer cleanup too.
    graph.max_layer -= 1;

    assert!(graph.remove_node(n0).unwrap());
    let still_present =
        graph.nodes.values().any(|node| node.connections.iter().any(|c| c.contains(&n0)));
    assert!(!still_present, "remove_node left a dangling link to node {n0}");
    assert!(graph.get_node(n1).is_some());
}

#[test]
fn issue_141_hnsw_clear_preserves_configuration() {
    let mut index = HnswIndex::new("cos".to_string(), 3, 7, 42, DistanceFunction::Cosine).unwrap();
    index.insert_vector(vec![1.0, 0.0, 0.0], b"a".to_vec()).unwrap();
    index.clear();

    assert!(index.is_empty());
    assert_eq!(index.graph.max_connections, 7);
    assert_eq!(index.graph.max_connections_layer0, 14);
    assert_eq!(index.graph.ef_construction, 42);
    assert!(matches!(index.graph.distance_function, DistanceFunction::Cosine));
    let expected_ml = 1.0 / 7.0_f64.ln();
    assert!((index.graph.ml - expected_ml).abs() < 1e-12);
}

#[test]
fn issue_141_hnsw_cosine_delete_vector_exact_and_zero_vectors() {
    let mut index = HnswIndex::new("cos".to_string(), 3, 8, 32, DistanceFunction::Cosine).unwrap();
    index.insert_vector(vec![1.0, 0.0, 0.0], b"unit".to_vec()).unwrap();
    index.insert_vector(vec![0.0, 0.0, 0.0], b"zero".to_vec()).unwrap();

    // Collinear vector with different scale must NOT match unit vector (with or without pk).
    assert!(index.delete_vector(&vec![2.0, 0.0, 0.0], Some(&b"unit".to_vec())).is_err());
    assert!(!index.delete_vector(&vec![2.0, 0.0, 0.0], None).unwrap());
    assert!(index.contains_key(&b"unit".to_vec()));

    // Collinear vector that DOES exist must delete only the exact matching vector.
    index.insert_vector(vec![2.0, 0.0, 0.0], b"double".to_vec()).unwrap();
    assert!(index.delete_vector(&vec![2.0, 0.0, 0.0], None).unwrap());
    assert!(!index.contains_key(&b"double".to_vec()));
    assert!(index.contains_key(&b"unit".to_vec()));

    // Zero vector must delete cleanly both by value and with pk.
    assert!(index.delete_vector(&vec![0.0, 0.0, 0.0], Some(&b"zero".to_vec())).unwrap());
    assert!(!index.contains_key(&b"zero".to_vec()));

    index.insert_vector(vec![0.0, 0.0, 0.0], b"zero2".to_vec()).unwrap();
    assert!(index.delete_vector(&vec![0.0, 0.0, 0.0], None).unwrap());
    assert!(!index.contains_key(&b"zero2".to_vec()));
}

#[test]
fn issue_141_hnsw_insert_node_retains_closer_new_node_during_pruning() {
    // M=1 => max_connections_layer0 = 2. Fill node 0's neighborhood with two far nodes,
    // then insert a very close node 3. Before the fix, node 3 was absent from self.nodes
    // during prune_connections and was silently dropped from node 0's neighbor set.
    let mut graph = HnswGraph::new(2, 1, 16, DistanceFunction::Euclidean);
    let n0 = graph.insert_node(vec![0.0, 0.0], b"n0".to_vec()).unwrap();
    let n1 = graph.insert_node(vec![10.0, 0.0], b"n1".to_vec()).unwrap();
    let n2 = graph.insert_node(vec![0.0, 10.0], b"n2".to_vec()).unwrap();
    let n3 = graph.insert_node(vec![0.01, 0.0], b"n3".to_vec()).unwrap();

    let n0_conns = graph.get_node(n0).unwrap().connections_at_layer(0).unwrap();
    assert!(
        n0_conns.contains(&n3),
        "expected closer node {n3} to be kept when pruning node {n0}: {n0_conns:?}"
    );
    assert!(graph.get_node(n3).unwrap().has_connection(0, n0));
    assert!(!(n0_conns.contains(&n1) && n0_conns.contains(&n2)));
}

#[test]
fn issue_141_hnsw_nan_vectors_do_not_panic_and_zero_m_works() {
    let mut index =
        HnswIndex::new("nan".to_string(), 2, 4, 16, DistanceFunction::Euclidean).unwrap();
    for i in 0..8 {
        index.insert_vector(vec![i as f32, 0.0], format!("v{i}").into_bytes()).unwrap();
    }
    index.insert_vector(vec![f32::NAN, 0.0], b"nan1".to_vec()).unwrap();
    index.insert_vector(vec![0.0, f32::NAN], b"nan2".to_vec()).unwrap();

    let _ = index.search_vector(&vec![1.0, 0.0], 10).unwrap();
    let _ = index.search_with_ef(&vec![f32::NAN, 0.0], 10, 16).unwrap();
    assert!(!index.delete_vector(&vec![f32::NAN, 0.0], None).unwrap());

    // max_connections = 0 must not panic or produce NaN/Inf ml.
    let mut g0 = HnswGraph::new(2, 0, 8, DistanceFunction::Euclidean);
    assert!(g0.ml.is_finite() && g0.ml == 0.0);
    g0.insert_node(vec![1.0, 2.0], b"a".to_vec()).unwrap();
    g0.insert_node(vec![3.0, 4.0], b"b".to_vec()).unwrap();
    let _ = g0.search(&vec![1.0, 2.0], 2).unwrap();
}
