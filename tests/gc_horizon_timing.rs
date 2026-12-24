#![cfg(not(target_arch = "wasm32"))]
#[path = "support/gc_fixture.rs"]
mod fixture;
use kleio::core::storage::engine::traits::{GcHorizon, KeyValueStore};
use std::time::Instant;

fn run<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    label: &str,
    mut store: S,
    active: bool,
    distinct: bool,
) {
    let committed = fixture::committed_ids(distinct);
    let horizon = if active { GcHorizon::ReadersMayBeActive } else { GcHorizon::Quiescent };
    // Repeat the active no-op to amortize timer jitter; idle removal is timed
    // exactly once because repeated collections would measure a different case.
    let rounds = if active { 100 } else { 1 };
    let start = Instant::now();
    for _ in 0..rounds {
        std::hint::black_box(&mut store).gc(horizon, std::hint::black_box(&committed)).unwrap();
    }
    let ns = start.elapsed().as_nanos();
    fixture::verify(&store, active, distinct);
    println!("GC_HORIZON_TIMING,{label},{active},{distinct},{rounds},{ns}");
}

#[test]
#[ignore = "manual paired release comparison"]
fn gc_horizon_timing() {
    for distinct in [false, true] {
        for active in [true, false] {
            run("memory", fixture::memory(distinct), active, distinct);
            let dir = tempfile::tempdir().unwrap();
            run("file", fixture::file(&dir.path().join("gc.db"), distinct), active, distinct);
        }
    }
}
