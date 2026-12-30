use kleio::core::graph::{storage::PersistentGraphStore, GraphData, GraphOperations, Relationship};
use kleio::Value;
use std::time::Instant;

#[test]
#[ignore = "paired release measurement in graph-cost workflow"]
fn measure_graph_flush() {
    for n in [8, 1024, 8192] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.db");
        let mut store = PersistentGraphStore::new(&path).unwrap();
        let root = store.add_node(GraphData::new("root".into())).unwrap();
        for _ in 0..n {
            let data = GraphData::new("leaf".into())
                .with_property("value".into(), Value::Text("x".repeat(256)));
            let id = store.add_node(data).unwrap();
            store.add_edge(root, id, Relationship::new("child".into()), None).unwrap();
        }
        store.flush().unwrap();
        let mut samples = Vec::new();
        for i in 0..17 {
            let id = store.add_node(GraphData::new("marker".into())).unwrap();
            assert!(store.remove_node(id).unwrap());
            let start = Instant::now();
            store.flush().unwrap();
            let elapsed = start.elapsed().as_nanos();
            if i >= 2 {
                samples.push(elapsed);
            }
        }
        samples.sort_unstable();
        let len = std::fs::metadata(&path).unwrap().len();
        let disk = PersistentGraphStore::new(&path).unwrap();
        assert!(disk.get_node(root).unwrap().is_some());
        eprintln!("leaves={n} bytes={len} median_ns={} samples={samples:?}", samples[7]);
    }
}
