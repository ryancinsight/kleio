use kleio::core::types::{DataType, JsonValue};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

#[derive(Default)]
// Compare complete write boundaries, not just concatenated bytes or a
// coincidentally equal final hash.
struct RecordingHasher(Vec<Vec<u8>>);

impl Hasher for RecordingHasher {
    fn finish(&self) -> u64 {
        0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0.push(bytes.to_vec());
    }
}

fn hash_input(value: &impl Hash) -> Vec<Vec<u8>> {
    let mut hash = RecordingHasher::default();
    value.hash(&mut hash);
    hash.0
}

fn wrap(mut value: Value, depth: usize) -> JsonValue {
    for index in 0..depth {
        value = if index % 2 == 0 {
            Value::Array(vec![value])
        } else {
            Value::Object([("nested".into(), value)].into_iter().collect())
        };
    }
    JsonValue(value)
}

#[test]
fn provider_equality_controls_hash_and_order_at_every_depth() {
    for depth in [0, 1, 5, 24] {
        let positive = wrap(json!(0.0), depth);
        let negative = wrap(json!(-0.0), depth);
        let equal = positive.0 == negative.0;
        assert_eq!(positive == negative, equal);
        if equal {
            assert_eq!(hash_input(&positive), hash_input(&negative));
            assert_eq!(
                hash_input(&DataType::JsonBlob(positive.clone())),
                hash_input(&DataType::JsonBlob(negative.clone()))
            );
        }
        let order = positive.cmp(&negative);
        assert_eq!(order.is_eq(), equal);
        for threshold in [0, 1, 4, 16, usize::MAX] {
            assert_eq!(positive.cmp_with_custom_depth(&negative, threshold), order);
            assert_eq!(negative.cmp_with_custom_depth(&positive, threshold), order.reverse());
        }
    }
}

#[test]
fn exact_order_is_length_first_and_independent_of_depth() {
    for (left, right) in [
        (json!([99]), json!([0, 0])),
        (json!([1, 9]), json!([2, 0])),
        (json!({"z": 0}), json!({"a": 0, "b": 0})),
        (json!({"a": 9, "z": 0}), json!({"b": 0, "z": 0})),
    ] {
        let left = JsonValue(left);
        let right = JsonValue(right);
        for depth in [0, 1, 2, 1000] {
            assert_eq!(left.cmp_with_custom_depth(&right, depth), Ordering::Less);
        }
        assert_eq!(left.cmp(&right), Ordering::Less);
    }
    let left = JsonValue(serde_json::from_str(r#"{"z":{"a":0},"a":[1,2]}"#).unwrap());
    let right = JsonValue(serde_json::from_str(r#"{"a":[1,2],"z":{"a":0}}"#).unwrap());
    assert_eq!(left, right);
    assert_eq!(left.cmp(&right), Ordering::Equal);
    assert_eq!(hash_input(&left), hash_input(&right));
}

fn drop_chain(mut value: Value) {
    // serde_json owns the public recursive representation. Destroy the test
    // fixture iteratively so it tests our traits rather than provider Drop.
    loop {
        value = match value {
            Value::Array(mut children) => {
                assert_eq!(children.len(), 1);
                children.pop().unwrap()
            }
            Value::Object(mut children) => {
                assert_eq!(children.len(), 1);
                children.remove("nested").unwrap()
            }
            _ => return,
        };
    }
}

#[test]
fn direct_deep_values_preserve_exact_order_with_bounded_recursion() {
    let low = wrap(json!(1), 4096);
    let equal = wrap(json!(1), 4096);
    let high = wrap(json!(2), 4096);
    assert!(low == equal);
    assert_eq!(low.cmp(&equal), Ordering::Equal);
    assert_eq!(hash_input(&low), hash_input(&equal));
    for limit in [0, 1, 8, 1000, usize::MAX] {
        assert_eq!(low.cmp_with_custom_depth(&high, limit), Ordering::Less);
        assert_eq!(high.cmp_with_custom_depth(&low, limit), Ordering::Greater);
    }
    drop_chain(low.0);
    drop_chain(equal.0);
    drop_chain(high.0);
}

#[test]
fn json_safe_map_preserves_structural_equal_hash_inputs() {
    use kleio::core::types::JsonSafeMap;

    let left =
        JsonSafeMap([(vec![1], DataType::JsonBlob(JsonValue(json!([0.0]))))].into_iter().collect());
    let right = JsonSafeMap(
        [(vec![1], DataType::JsonBlob(JsonValue(json!([-0.0]))))].into_iter().collect(),
    );
    let same = json!([0.0]) == json!([-0.0]);
    assert_eq!(left == right, same);
    assert_eq!(left.cmp(&right).is_eq(), same);
    if same {
        assert_eq!(hash_input(&left), hash_input(&right));
    }
}

#[test]
fn branching_depth_spill_keeps_late_differences_and_hash_equality() {
    fn make(value: Value) -> JsonValue {
        let mut value = value;
        for _ in 0..256 {
            value = Value::Array(vec![value, json!("later")]);
        }
        JsonValue(value)
    }
    fn drop_branch(mut value: Value) {
        while let Value::Array(mut children) = value {
            assert_eq!(children.pop().unwrap(), json!("later"));
            value = children.pop().unwrap();
        }
    }
    let a = make(json!(1));
    let b = make(json!(1));
    let c = make(json!(2));
    assert!(a == b);
    assert_eq!(hash_input(&a), hash_input(&b));
    for limit in [0, 1, 8, usize::MAX] {
        assert_eq!(a.cmp_with_custom_depth(&b, limit), Ordering::Equal);
        assert_eq!(a.cmp_with_custom_depth(&c, limit), Ordering::Less);
        assert_eq!(c.cmp_with_custom_depth(&a, limit), Ordering::Greater);
    }
    drop_branch(a.0);
    drop_branch(b.0);
    drop_branch(c.0);
}

#[test]
fn order_and_hash_laws_on_mixed_structures() {
    let values: Vec<_> = [
        json!(null),
        json!(false),
        json!(true),
        json!(-1),
        json!(0),
        json!(1),
        json!(0.0),
        json!(-0.0),
        json!(1.0),
        json!(""),
        json!("x"),
        json!([]),
        json!([0]),
        json!([0.0]),
        json!([1]),
        json!([0, 1]),
        json!({}),
        json!({"a":0}),
        json!({"a":0.0}),
        json!({"a":-0.0}),
        json!({"b":null}),
        json!({"a":1,"b":0}),
    ]
    .into_iter()
    .map(JsonValue)
    .collect();
    for a in &values {
        for b in &values {
            let order = a.cmp(b);
            assert_eq!(order, b.cmp(a).reverse());
            assert_eq!(order.is_eq(), a == b);
            assert_eq!(a == b, a.0 == b.0);
            for limit in [0, 1, 8] {
                assert_eq!(a.cmp_with_custom_depth(b, limit), order);
            }
            if a == b {
                assert_eq!(hash_input(a), hash_input(b));
            }
            for c in &values {
                if a <= b && b <= c {
                    assert!(a <= c);
                }
            }
        }
    }
}
