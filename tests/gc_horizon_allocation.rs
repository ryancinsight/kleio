#![cfg(not(target_arch = "wasm32"))]
#[path = "support/gc_fixture.rs"]
mod fixture;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;
use kleio::core::storage::engine::traits::{GcHorizon, KeyValueStore};

fn run<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    label: &str,
    mut store: S,
    active: bool,
    distinct: bool,
) {
    let committed = fixture::committed_ids(distinct);
    let horizon = if active { GcHorizon::ReadersMayBeActive } else { GcHorizon::Quiescent };
    let ((), counts) = thread_alloc::measure(|| store.gc(horizon, &committed).unwrap());
    fixture::verify(&store, active, distinct);
    println!("GC_HORIZON_ALLOC,{label},{active},{distinct},{},{}", counts.0, counts.1);
    assert_eq!(counts, (0, 0));
}

#[test]
fn both_gc_horizons_avoid_temporary_allocations() {
    for distinct in [false, true] {
        for active in [true, false] {
            run("memory", fixture::memory(distinct), active, distinct);
            let dir = tempfile::tempdir().unwrap();
            run("file", fixture::file(&dir.path().join("gc.db"), distinct), active, distinct);
        }
    }
}
