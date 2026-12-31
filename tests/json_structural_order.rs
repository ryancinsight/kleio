use kleio::core::types::JsonValue;
use serde_json::{json, Value};
use std::cmp::Ordering;

#[test]
fn depth_boundary_retains_length_first_order() {
    for (a, b) in [
        (json!([99]), json!([0, 0])),
        (json!([1, 9]), json!([2, 0])),
        (json!({"z": 0}), json!({"a": 0, "b": 0})),
        (json!({"a": 9, "z": 0}), json!({"b": 0, "z": 0})),
    ] {
        let shorter = JsonValue(a);
        let longer = JsonValue(b);
        assert_eq!(shorter.cmp(&longer), Ordering::Less);
        for limit in [0, 1, 1000, usize::MAX] {
            assert_eq!(shorter.cmp_with_custom_depth(&longer, limit), Ordering::Less);
        }
    }
}

fn chain(mut v: Value, depth: usize, branching: bool) -> JsonValue {
    for _ in 0..depth {
        v = if branching { Value::Array(vec![v, Value::Null]) } else { Value::Array(vec![v]) };
    }
    JsonValue(v)
}

fn drop_chain(mut v: Value) {
    while let Value::Array(mut items) = v {
        v = items.remove(0);
    }
}

#[test]
fn directly_constructed_deep_values_preserve_exact_order() {
    for (depth, branching) in [(4096, false), (256, true)] {
        let a = chain(json!(1), depth, branching);
        let b = chain(json!(1), depth, branching);
        let c = chain(json!(2), depth, branching);
        assert!(a == b);
        for limit in [0, 1, 8, usize::MAX] {
            assert_eq!(a.cmp_with_custom_depth(&b, limit), Ordering::Equal);
            assert_eq!(a.cmp_with_custom_depth(&c, limit), Ordering::Less);
            assert_eq!(c.cmp_with_custom_depth(&a, limit), Ordering::Greater);
        }
        drop_chain(a.0);
        drop_chain(b.0);
        drop_chain(c.0);
    }
}
