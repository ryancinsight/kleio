#![cfg(any(target_os = "linux", target_os = "macos", windows))]

#[path = "support/thread_alloc.rs"]
mod thread_alloc;

use kleio::core::graph::{storage::PersistentGraphStore, GraphData, GraphOperations, Relationship};
use kleio::Value;

#[test]
fn replacement_storage_is_bounded_across_graph_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.db");
    let mut store = PersistentGraphStore::new(&path).unwrap();
    let root = store.add_node(GraphData::new("root".into())).unwrap();
    store.flush().unwrap();
    let mut measure = |n| {
        for _ in 0..n {
            let data = GraphData::new("leaf".into())
                .with_property("value".into(), Value::Text("x".repeat(1024)));
            let id = store.add_node(data).unwrap();
            store.add_edge(root, id, Relationship::new("child".into()), None).unwrap();
        }
        let start = std::time::Instant::now();
        let (result, budget) = thread_alloc::measure(|| store.flush());
        result.unwrap();
        eprintln!(
            "added={n} attempts={} requested={} elapsed={:?}",
            budget.0,
            budget.1,
            start.elapsed()
        );
        budget
    };
    let _warm = measure(1);
    let small = measure(8);
    let medium = measure(64);
    let large = measure(2048);
    assert!(std::fs::metadata(&path).unwrap().len() > 2_000_000);
    assert!(small.1 < medium.1, "{small:?} -> {medium:?}");
    assert!(large.0 <= small.0 + 8 && large.1 <= small.1 + 40 * 1024, "{small:?} -> {large:?}");
    assert!(large.1 <= medium.1 + 8192, "{medium:?} -> {large:?}");
}
