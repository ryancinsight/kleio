#![cfg(not(target_arch = "wasm32"))]

use kleio::core::types::JsonValue;
use mnemosyne::counting::{measure_attempts, AttemptAllocator};
use serde_json::{json, Value};
use std::{
    alloc::System,
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    hint::black_box,
    time::Instant,
};

#[global_allocator]
static ALLOCATOR: AttemptAllocator<System> = AttemptAllocator::new(System);

fn checksum(value: &JsonValue) -> u64 {
    let mut state = DefaultHasher::new();
    value.hash(&mut state);
    state.finish()
}

fn fixture(profile: &str) -> (JsonValue, JsonValue, usize) {
    let (value, count) = match profile {
        "scalar" => (json!(1.5), 200_000),
        "wide" => (json!((0..1024).collect::<Vec<_>>()), 4096),
        "objects" => (
            json!((0..128)
                .map(|i| json!({"a":[i,i+1], "b":{"id":i,"name":"value"}}))
                .collect::<Vec<_>>()),
            512,
        ),
        "deep" => {
            let mut value = json!(1);
            for _ in 0..64 {
                value = Value::Array(vec![value]);
            }
            (value, 2048)
        }
        _ => panic!("unknown test fixture"),
    };
    (JsonValue(value.clone()), JsonValue(value), count)
}

// This is an intentionally explicit native paired benchmark, not a timing
// assertion in ordinary CI. Allocation attempts measure cumulative requests.
#[test]
#[ignore = "run release binaries in balanced fresh processes"]
fn paired_json_traversal() {
    for profile in ["scalar", "wide", "objects", "deep"] {
        let (left, right, count) = fixture(profile);
        assert_eq!(left.cmp(&right), std::cmp::Ordering::Equal);
        assert_eq!(checksum(&left), checksum(&right));
        let (_, cmp) = measure_attempts(|| black_box(left.cmp(black_box(&right))));
        let (_, hash) = measure_attempts(|| black_box(checksum(black_box(&left))));
        let cmp = cmp.unwrap();
        let hash = hash.unwrap();
        for sample in 0..4 {
            let start = Instant::now();
            for _ in 0..count {
                black_box(black_box(&left).cmp(black_box(&right)));
            }
            let cmp_ns = start.elapsed().as_nanos() as f64 / count as f64;
            let start = Instant::now();
            for _ in 0..count {
                black_box(checksum(black_box(&left)));
            }
            let hash_ns = start.elapsed().as_nanos() as f64 / count as f64;
            eprintln!("JSON profile={profile} sample={sample} count={count} cmp_ns={cmp_ns:.4} hash_ns={hash_ns:.4} cmp_calls={} cmp_bytes={} hash_calls={} hash_bytes={}",cmp.operations(),cmp.requested_bytes,hash.operations(),hash.requested_bytes);
        }
    }
}

#[test]
fn warmed_default_shallow_traversal_is_allocation_free() {
    // An externally unified insertion-order provider may need sorted pair
    // buffers for noncanonical key order. These fixtures are canonical.
    for profile in ["scalar", "wide", "objects"] {
        let (left, right, _) = fixture(profile);
        assert_eq!(left.cmp(&right), std::cmp::Ordering::Equal);
        assert!(left == right);
        assert_eq!(checksum(&left), checksum(&right));
        // Initialized a one-time probe outside the request measurement.
        let ((), counts) = measure_attempts(|| {
            assert_eq!(black_box(&left).cmp(black_box(&right)), std::cmp::Ordering::Equal);
            assert!(black_box(&left) == black_box(&right));
            assert_eq!(checksum(black_box(&left)), checksum(black_box(&right)));
        });
        let counts = counts.expect("representable allocation count");
        assert_eq!((counts.operations(), counts.requested_bytes), (0, 0), "{profile}");
    }
}
