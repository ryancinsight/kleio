use kleio::core::types::JsonValue;
use serde_json::json;
use std::cmp::Ordering;

#[test]
fn depth_boundary_retains_length_first_order() {
    let shorter = JsonValue(json!([99]));
    let longer = JsonValue(json!([0, 0]));
    for limit in [0, 1, 1000] {
        assert_eq!(shorter.cmp_with_custom_depth(&longer, limit), Ordering::Less);
    }
}
