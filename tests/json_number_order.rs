use kleio::core::types::JsonValue;
use serde_json::{Number, Value};
use std::cmp::Ordering;

fn parse(token: &str) -> JsonValue {
    JsonValue(serde_json::from_str::<Value>(token).unwrap())
}

fn check_pair(left: &JsonValue, right: &JsonValue, expected: Ordering) {
    assert_eq!(left.cmp(right), expected, "{left:?} vs {right:?}");
    assert_eq!(right.cmp(left), expected.reverse(), "{right:?} vs {left:?}");
    assert_eq!(left == right, expected.is_eq());
}

#[test]
fn public_number_order_preserves_provider_equality() {
    let arbitrary_precision = Number::from_u128(u128::MAX).is_some();
    let negative_zero = parse("-0.0");
    let positive_zero = parse("0.0");
    // Provider Eq is authoritative: binary64 signed zeros compare equal, while
    // a feature-unified provider may preserve the distinct decimal tokens.
    let zero_order = if negative_zero.0 == positive_zero.0 {
        Ordering::Equal
    } else {
        assert!(arbitrary_precision);
        negative_zero.0.to_string().cmp(&positive_zero.0.to_string())
    };
    check_pair(&negative_zero, &positive_zero, zero_order);

    for (left, right) in [
        ("-9007199254740993", "-9007199254740992"),
        ("-1", "0"),
        ("9007199254740992", "9007199254740993"),
        ("9223372036854775807", "9223372036854775808"),
        ("9223372036854775808", "18446744073709551615"),
    ] {
        check_pair(&parse(left), &parse(right), Ordering::Less);
    }

    if arbitrary_precision {
        // Independent decimal inequalities; neither the adjacent exponents nor
        // the long fractions can be distinguished by rounded binary64 values.
        for (left, right) in [
            ("9007199254740993.0", "9007199254740993.1"),
            ("-9007199254740993.1", "-9007199254740993.0"),
            (
                "1.00000000000000000000000000000000000001",
                "1.00000000000000000000000000000000000002",
            ),
            (
                "1e1000000000000000000000000000000000000000",
                "1e1000000000000000000000000000000000000001",
            ),
            (
                "1e-1000000000000000000000000000000000000001",
                "1e-1000000000000000000000000000000000000000",
            ),
        ] {
            check_pair(&parse(left), &parse(right), Ordering::Less);
        }
        let (a, b) = (parse("1.0"), parse("1e0"));
        let representation_order = if a.0 == b.0 { Ordering::Equal } else { Ordering::Less };
        check_pair(&a, &b, representation_order);
    }
}
