use super::super::node::DistanceFunction;
use super::*;

#[test]
fn test_graph_creation() {
    let graph = HnswGraph::new(3, 16, 200, DistanceFunction::Euclidean);
    assert_eq!(graph.dimension, 3);
    assert_eq!(graph.max_connections, 16);
    assert_eq!(graph.ef_construction, 200);
    assert!(graph.is_empty());
    assert!(graph.entry_point().is_none());
}

#[test]
fn test_single_node_insertion() {
    let mut graph = HnswGraph::new(3, 16, 200, DistanceFunction::Euclidean);
    let vector = vec![1.0, 2.0, 3.0];
    let pk = b"test".to_vec();

    let node_id = graph.insert_node(vector.clone(), pk).unwrap();
    assert_eq!(node_id, 0);
    assert_eq!(graph.len(), 1);
    assert_eq!(graph.entry_point(), Some(0));

    let node = graph.get_node(0).unwrap();
    assert_eq!(node.vector, vector);
    assert_eq!(node.id, 0);
}

#[test]
fn test_multiple_node_insertion() {
    let mut graph = HnswGraph::new(2, 4, 10, DistanceFunction::Euclidean);

    let vectors = [vec![1.0, 0.0], vec![0.0, 1.0], vec![2.0, 0.0], vec![0.0, 2.0]];

    for (i, vector) in vectors.iter().enumerate() {
        let pk = format!("pk_{}", i).as_bytes().to_vec();
        let node_id = graph.insert_node(vector.clone(), pk).unwrap();
        assert_eq!(node_id, i);
    }

    assert_eq!(graph.len(), 4);
    assert!(graph.entry_point().is_some());
}

#[test]
fn test_search() {
    let mut graph = HnswGraph::new(2, 4, 10, DistanceFunction::Euclidean);

    let vectors = [vec![1.0, 0.0], vec![0.0, 1.0], vec![2.0, 0.0], vec![0.0, 2.0]];

    for (i, vector) in vectors.iter().enumerate() {
        let pk = format!("pk_{}", i).as_bytes().to_vec();
        graph.insert_node(vector.clone(), pk).unwrap();
    }

    // Search for closest to [1.1, 0.0] (should be node 0: [1.0, 0.0])
    let query = vec![1.1, 0.0];
    let results = graph.search(&query, 2).unwrap();

    assert!(!results.is_empty());
    assert!(results.contains(&0)); // Should contain the closest vector
}

#[test]
fn test_node_removal() {
    let mut graph = HnswGraph::new(2, 4, 10, DistanceFunction::Euclidean);

    let vector = vec![1.0, 0.0];
    let pk = b"test".to_vec();
    let node_id = graph.insert_node(vector, pk).unwrap();

    assert_eq!(graph.len(), 1);
    assert!(graph.remove_node(node_id).unwrap());
    assert_eq!(graph.len(), 0);
    assert!(graph.entry_point().is_none());
}

#[test]
fn test_dimension_mismatch() {
    let mut graph = HnswGraph::new(3, 16, 200, DistanceFunction::Euclidean);
    let wrong_vector = vec![1.0, 2.0]; // 2D instead of 3D
    let pk = b"test".to_vec();

    let result = graph.insert_node(wrong_vector, pk);
    assert!(matches!(result, Err(HnswError::DimensionMismatch { .. })));
}

#[test]
fn test_search_candidate_nan_sinks_below_finite() {
    let pos_nan = SearchCandidate { node_id: 1, distance: f32::NAN };
    let neg_nan = SearchCandidate { node_id: 2, distance: -f32::NAN };
    let far = SearchCandidate { node_id: 3, distance: 10.0 };
    let near = SearchCandidate { node_id: 4, distance: 0.5 };
    let neg_inf = SearchCandidate { node_id: 5, distance: f32::NEG_INFINITY };

    // PartialEq and Ord agree when both distances are NaN (regardless of sign)
    let pos_nan_same_id = SearchCandidate { node_id: 1, distance: f32::NAN };
    let neg_nan_same_id = SearchCandidate { node_id: 1, distance: -f32::NAN };
    assert_eq!(pos_nan_same_id, neg_nan_same_id);
    assert_eq!(pos_nan_same_id.cmp(&neg_nan_same_id), Ordering::Equal);

    let mut heap = BinaryHeap::from([pos_nan, neg_nan, far, near, neg_inf]);
    let popped_ids: Vec<NodeId> = std::iter::from_fn(|| heap.pop().map(|c| c.node_id)).collect();

    // Min-heap order: finite values ascending, then both +NaN and -NaN at the end
    assert_eq!(&popped_ids[..3], &[5, 4, 3]);
    assert!(popped_ids[3..].contains(&1));
    assert!(popped_ids[3..].contains(&2));
}

#[test]
fn test_hnsw_nan_distances_sort_last_in_search_and_select() {
    let mut graph = HnswGraph::new(2, 4, 16, DistanceFunction::Euclidean);
    let n_pos_nan = graph.insert_node(vec![f32::NAN, 0.0], b"pos_nan".to_vec()).unwrap();
    let n_neg_nan = graph.insert_node(vec![-f32::NAN, 0.0], b"neg_nan".to_vec()).unwrap();
    let n_near = graph.insert_node(vec![0.5, 0.0], b"near".to_vec()).unwrap();
    let n_far = graph.insert_node(vec![10.0, 0.0], b"far".to_vec()).unwrap();

    let query = vec![0.0, 0.0];
    let selected =
        graph.select_neighbors_simple(&query, &[n_pos_nan, n_neg_nan, n_far, n_near], 4).unwrap();
    assert_eq!(&selected[..2], &[n_near, n_far]);
    assert!(selected[2..].contains(&n_pos_nan));
    assert!(selected[2..].contains(&n_neg_nan));

    let searched =
        graph.search_layer(&query, &[n_pos_nan, n_neg_nan, n_far, n_near], 4, 0).unwrap();
    assert_eq!(&searched[..2], &[n_near, n_far]);
    assert!(searched[2..].contains(&n_pos_nan));
    assert!(searched[2..].contains(&n_neg_nan));
}
