#![cfg(not(target_arch = "wasm32"))]
#[path = "support/owned_wal_put_fixture.rs"]
mod fixture;
use kleio::core::storage::engine::implementations::SimpleFileKvStore;
use std::time::Instant;

#[test]
#[ignore = "manual paired release timing; no counting allocator installed"]
fn owned_put_timing_measure() {
    for value_bytes in [64, 65536] {
        for unique in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = SimpleFileKvStore::new(dir.path().join("owned.db")).unwrap();
            let inputs = fixture::inputs(unique, value_bytes);
            let start = Instant::now();
            fixture::write(&mut store, inputs);
            let elapsed = start.elapsed().as_nanos();
            fixture::verify(&mut store, unique, value_bytes);
            println!("OWNED_TIMING,{unique},{value_bytes},{},{elapsed}", fixture::WRITES);
        }
    }
}
