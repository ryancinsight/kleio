#![cfg(not(target_arch = "wasm32"))]
//! Requested allocation and allocator-boundary retained bytes for traversal,
//! not operating-system RSS or a claim about transient realloc peaks.
use kleio::core::types::JsonValue;
use mnemosyne::counting::{measure, measure_attempts, AttemptAllocator, CountingAllocator};
use serde_json::{json, Value};
use std::{
    alloc::System,
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    hint::black_box,
};

#[global_allocator]
static ALLOCATOR: AttemptAllocator<CountingAllocator<System>> =
    AttemptAllocator::new(CountingAllocator::new(System));

fn chain(depth: usize, branching: bool) -> JsonValue {
    let mut value = json!(1);
    for _ in 0..depth {
        value = if branching {
            Value::Array(vec![value, Value::Null])
        } else {
            Value::Array(vec![value])
        };
    }
    JsonValue(value)
}

fn drop_chain(mut value: Value) {
    while let Value::Array(mut children) = value {
        value = children.remove(0);
    }
}

fn hash(value: &JsonValue) -> u64 {
    let mut state = DefaultHasher::new();
    value.hash(&mut state);
    state.finish()
}

#[test]
fn active_ancestor_storage_is_bounded_and_released() {
    for depth in [64, 256, 1024, 4096] {
        for branching in [false, true] {
            let a = chain(depth, branching);
            let b = chain(depth, branching);
            assert!(a == b);
            assert_eq!(hash(&a), hash(&b));
            let ((order, delta), attempts) =
                measure_attempts(|| measure(|| black_box(a.cmp(black_box(&b)))));
            let attempts = attempts.unwrap();
            assert!(order.is_eq());
            let ((digest, hash_delta), hash_attempts) =
                measure_attempts(|| measure(|| black_box(hash(black_box(&a)))));
            let hash_attempts = hash_attempts.unwrap();
            assert_eq!(digest, hash(&b));
            assert_eq!(delta.bytes_retained(), 0);
            assert_eq!(hash_delta.bytes_retained(), 0);
            if branching {
                // Both cursors' geometric spill growth requests linear bytes,
                // with a logarithmic number of requests. Frame sizes differ
                // across provider/build targets, so use a conservative bound.
                assert!(attempts.operations() <= 32);
                assert!(hash_attempts.operations() <= 16);
                assert!(attempts.requested_bytes <= depth * 2048);
                assert!(hash_attempts.requested_bytes <= depth * 1024);
            } else {
                assert_eq!((attempts.operations(), attempts.requested_bytes), (0, 0));
                assert_eq!((hash_attempts.operations(), hash_attempts.requested_bytes), (0, 0));
            }
            eprintln!(
                "depth={depth} branching={branching} cmp_requests={} cmp_requested_bytes={} cmp_retained={} hash_requests={} hash_requested_bytes={} hash_retained={}",
                attempts.operations(), attempts.requested_bytes, delta.bytes_retained(),
                hash_attempts.operations(), hash_attempts.requested_bytes, hash_delta.bytes_retained()
            );
            drop_chain(a.0);
            drop_chain(b.0);
        }
    }
}
