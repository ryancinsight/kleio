use kleio::core::common::types::{ColumnType, Decimal, DecimalError, DecimalType};
use kleio::core::types::DataType;
use kleio::Value;
use std::collections::HashSet;

#[test]
fn verified_vendor_fixture_preserves_all_decimal_cells_and_adjacent_high_end() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/logical-migration/v1/expected.json")).unwrap();
    assert_eq!(fixture["columns"][1][1], "decimal(20,4)");
    let schema = DecimalType::new(20, 4).unwrap();
    let rows = fixture["rows"].as_array().unwrap();
    let mut parsed = Vec::new();
    for row in rows {
        let text = row[1].as_str().unwrap();
        let value = schema.parse_exact(text).unwrap();
        assert_eq!(value.to_string(), text);
        assert_eq!(value.scale(), 4);
        let restored: Decimal =
            serde_json::from_str(&serde_json::to_string(&value).unwrap()).unwrap();
        assert_eq!(restored.coefficient(), value.coefficient());
        assert_eq!(restored.scale(), 4);
        parsed.push(value);
    }
    assert_eq!(parsed[1].coefficient(), 99_999_999_999_999_999_999_i128);
    assert_eq!(parsed[4].coefficient(), 99_999_999_999_999_999_998_i128);
    assert_eq!(parsed[1].coefficient() - parsed[4].coefficient(), 1);
    assert!(parsed[4] < parsed[1]);
    assert_eq!(parsed[0].coefficient(), -100);
    assert_eq!(parsed[2].coefficient(), 0);
    assert!(parsed[0] < parsed[2] && parsed[2] < parsed[3] && parsed[3] < parsed[4]);
}

#[test]
fn exact_order_is_independent_of_scale_and_hash_consistent() {
    for a in -24_i128..=24 {
        for b in -24_i128..=24 {
            for sa in 0_u8..=5 {
                for sb in 0_u8..=5 {
                    let av = Decimal::from_coefficient(a, sa).unwrap();
                    let bv = Decimal::from_coefficient(b, sb).unwrap();
                    // Independent bounded common-denominator integer oracle.
                    let oracle = (a * 10_i128.pow(u32::from(5 - sa)))
                        .cmp(&(b * 10_i128.pow(u32::from(5 - sb))));
                    assert_eq!(av.cmp(&bv), oracle);
                    assert_eq!(av == bv, oracle.is_eq());
                }
            }
        }
    }
    let mut set = HashSet::new();
    for literal in ["1", "1.0", "1.000", "-0", "0.0", "0.00000"] {
        set.insert(Decimal::parse_literal(literal).unwrap());
    }
    assert_eq!(set.len(), 2);
    let high = Decimal::parse_literal("99999999999999999999999999999999999999").unwrap();
    let near_one = Decimal::parse_literal("0.99999999999999999999999999999999999999").unwrap();
    let tiny = Decimal::parse_literal("0.00000000000000000000000000000000000001").unwrap();
    assert!(tiny < near_one && near_one < Decimal::parse_literal("1").unwrap() && near_one < high);
    assert!(
        Decimal::from_coefficient(-high.coefficient(), 0).unwrap()
            < Decimal::from_coefficient(-near_one.coefficient(), 38).unwrap()
    );
}

#[test]
fn explicit_rescale_and_malformed_inputs_have_checked_outcomes() {
    let spec = DecimalType::new(20, 4).unwrap();
    assert_eq!(spec.parse_exact("1.2"), Err(DecimalError::ScaleMismatch));
    assert_eq!(spec.parse_rescaled_exact("1.2").unwrap().to_string(), "1.2000");
    assert_eq!(spec.parse_rescaled_exact("-1.23000").unwrap().to_string(), "-1.2300");
    assert_eq!(spec.parse_rescaled_exact("1.23001"), Err(DecimalError::InexactRescale));
    assert_eq!(spec.parse_exact("10000000000000000.0000"), Err(DecimalError::Overflow));
    assert_eq!(DecimalType::new(0, 0), Err(DecimalError::InvalidPrecision));
    assert_eq!(DecimalType::new(39, 0), Err(DecimalError::InvalidPrecision));
    assert_eq!(DecimalType::new(2, 3), Err(DecimalError::InvalidScale));
    assert_eq!(Decimal::from_coefficient(i128::MIN, 0), Err(DecimalError::Overflow));
    assert_eq!(Decimal::from_coefficient(i128::MAX, 0), Err(DecimalError::Overflow));
    assert_eq!(Decimal::from_coefficient(1, 39), Err(DecimalError::InvalidScale));
    let extreme = DecimalType::new(38, 0)
        .unwrap()
        .parse_exact("99999999999999999999999999999999999999")
        .unwrap();
    assert_eq!(
        DecimalType::new(38, 38).unwrap().rescale_exact(extreme),
        Err(DecimalError::Overflow)
    );
    assert_eq!(Decimal::parse_literal(".1").unwrap().to_string(), "0.1");
    assert_eq!(Decimal::parse_literal("-.1").unwrap().to_string(), "-0.1");
    assert_eq!(Decimal::parse_literal("+.1").unwrap().to_string(), "0.1");
    for malformed in [
        "", "+", "-", ".", "+.", "-.", "1.", "1..0", "1e3", " 1", "1 ", "１", "1_00", "NaN", "0x1",
        "--1",
    ] {
        assert!(Decimal::parse_literal(malformed).is_err(), "{malformed:?}");
    }
    assert_eq!(spec.parse_exact("-0.0000").unwrap().to_string(), "0.0000");
}

#[test]
fn wire_is_exact_validated_and_legacy_formats_are_unchanged() {
    let spec = DecimalType::new(20, 4).unwrap();
    assert_eq!(serde_json::to_string(&spec).unwrap(), r#"{"precision":20,"scale":4}"#);
    let value = spec.parse_exact("9999999999999999.9999").unwrap();
    assert_eq!(
        serde_json::to_string(&value).unwrap(),
        r#"{"coefficient":"99999999999999999999","scale":4}"#
    );
    for malformed in [
        r#"{"coefficient":99999999999999999999,"scale":4}"#,
        r#"{"coefficient":"0001","scale":4}"#,
        r#"{"coefficient":"-0","scale":4}"#,
        r#"{"coefficient":"+1","scale":4}"#,
        r#"{"coefficient":"100000000000000000000000000000000000000","scale":0}"#,
        r#"{"coefficient":"1","scale":39}"#,
        r#"{"coefficient":"1","coefficient":"2","scale":4}"#,
        r#"{"coefficient":"1","scale":4,"unknown":1}"#,
    ] {
        assert!(serde_json::from_str::<Decimal>(malformed).is_err(), "{malformed}");
    }
    for malformed in [
        r#"{"precision":0,"scale":0}"#,
        r#"{"precision":2,"scale":3}"#,
        r#"{"precision":2,"scale":1,"scale":0}"#,
    ] {
        assert!(serde_json::from_str::<DecimalType>(malformed).is_err());
    }
    for text in
        [r#"{"Integer":9007199254740993}"#, r#"{"Text":"NULL"}"#, r#""Null""#, r#"{"Float":1.25}"#]
    {
        let old: Value = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&old).unwrap(), text);
    }
    for text in [r#"{"Integer":9007199254740993}"#, r#"{"String":"NULL"}"#, r#""Null""#] {
        let old: DataType = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&old).unwrap(), text);
    }
    for text in [r#""Integer""#, r#""Text""#, r#"{"Vector":3}"#] {
        let old: ColumnType = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&old).unwrap(), text);
    }
}

#[test]
fn bounded_preflight_does_not_mutate_scratch_on_error() {
    let spec = DecimalType::new(20, 4).unwrap();
    let sentinel = Some(spec.parse_exact("12.3456").unwrap());
    let mut scratch = [sentinel; 3];
    for source in [
        [Some("1.0000"), None, Some("1.00001")],
        [Some("1.0000"), Some("malformed"), Some("2.0000")],
        [Some("1.0000"), Some("10000000000000000.0000"), None],
    ] {
        assert!(spec.preflight_exact_into(&source, &mut scratch).is_err());
        assert_eq!(scratch, [sentinel; 3]);
    }
    assert_eq!(
        spec.preflight_exact_into(&[Some("1.0000")], &mut scratch),
        Err(DecimalError::BatchLengthMismatch)
    );
    assert_eq!(scratch, [sentinel; 3]);
    let source = vec![Some("1.0000"); 1025];
    let mut too_large = vec![sentinel; 1025];
    assert_eq!(
        spec.preflight_exact_into(&source, &mut too_large),
        Err(DecimalError::BatchTooLarge)
    );
    assert!(too_large.iter().all(|v| *v == sentinel));
    spec.preflight_exact_into(
        &[Some("9999999999999999.9999"), None, Some("-0.0100")],
        &mut scratch,
    )
    .unwrap();
    assert_eq!(scratch[0].unwrap().coefficient(), 99_999_999_999_999_999_999);
    assert!(scratch[1].is_none());
    assert_eq!(scratch[2].unwrap().coefficient(), -100);
}

#[test]
fn python_decimal_extreme_signed_and_cross_scale_oracle() {
    #[derive(serde::Deserialize)]
    struct OrderCase((String, u8), (String, u8), i8);
    let cases: Vec<OrderCase> =
        serde_json::from_str(include_str!("fixtures/decimal-v1/order.json")).unwrap();
    assert_eq!(cases.len(), 152);
    for OrderCase((a, sa), (b, sb), expected) in cases {
        let av = Decimal::from_coefficient(a.parse().unwrap(), sa).unwrap();
        let bv = Decimal::from_coefficient(b.parse().unwrap(), sb).unwrap();
        let observed = match av.cmp(&bv) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        };
        assert_eq!(observed, expected, "{a}e-{sa} versus {b}e-{sb}");
    }
}
