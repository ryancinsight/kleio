use kleio::core::common::types::{Decimal, DecimalType};
use kleio::core::indexing::decimal_key::{DecimalIndexComparison as C, DecimalIndexKeyCodec};
use kleio::core::indexing::BlinkTreeIndex;

const OPS: [C; 6] = [C::Eq, C::Ne, C::Lt, C::Le, C::Gt, C::Ge];

fn raw_compare(a: i128, b: i128, op: C) -> bool {
    match op {
        C::Eq => a == b,
        C::Ne => a != b,
        C::Lt => a < b,
        C::Le => a <= b,
        C::Gt => a > b,
        C::Ge => a >= b,
    }
}

#[test]
fn exhaustive_fixed_scale_range_matches_independent_integer_oracle() {
    let codec = DecimalIndexKeyCodec::new(DecimalType::new(2, 1).unwrap());
    let actual_keys: Vec<_> = (-99_i128..=99)
        .map(|coefficient| {
            let value = Decimal::from_coefficient(coefficient, 1).unwrap();
            let key = codec.encode(Some(value)).unwrap().unwrap();
            assert_eq!(codec.decode(&key).unwrap().coefficient(), coefficient);
            (coefficient, key)
        })
        .collect();
    assert!(actual_keys.windows(2).all(|pair| pair[0].1 < pair[1].1));
    for coefficient in -120_i128..=120 {
        for scale in 0..=2_u8 {
            let threshold = Decimal::from_coefficient(coefficient, scale).unwrap();
            let reference = coefficient * 10_i128.pow(u32::from(2 - scale));
            for op in OPS {
                let ranges = codec.ranges(op, Some(threshold)).unwrap();
                if let [Some(a), Some(b)] = ranges {
                    assert!(a.last < b.first);
                }
                for &(coefficient, key) in &actual_keys {
                    let hit = ranges
                        .iter()
                        .flatten()
                        .any(|range| range.first <= key && key <= range.last);
                    assert_eq!(
                        hit,
                        raw_compare(coefficient * 10, reference, op),
                        "{coefficient} {op:?} {threshold}"
                    );
                }
            }
        }
    }
    assert_eq!(codec.encode(None).unwrap(), None);
    for op in OPS {
        assert_eq!(codec.ranges(op, None).unwrap(), [None, None]);
    }
    assert!(codec.encode(Some(Decimal::parse_literal("1.00").unwrap())).is_err());
    assert!(codec.encode(Some(Decimal::parse_literal("10.0").unwrap())).is_err());
    for bad in [&[][..], &[0_u8; 15][..], &[0_u8; 17][..], &[0_u8; 16][..], &[255_u8; 16][..]] {
        assert!(codec.decode(bad).is_err());
    }
}

#[test]
fn signed_38_digit_extrema_and_cross_scale_thresholds() {
    let codec = DecimalIndexKeyCodec::new(DecimalType::new(38, 0).unwrap());
    let max = 10_i128.pow(38) - 1;
    let values = [-max, -max + 1, -1, 0, 1, max - 1, max];
    for op in OPS {
        for threshold in values {
            let ranges =
                codec.ranges(op, Some(Decimal::from_coefficient(threshold, 0).unwrap())).unwrap();
            for coefficient in values {
                let key = codec
                    .encode(Some(Decimal::from_coefficient(coefficient, 0).unwrap()))
                    .unwrap()
                    .unwrap();
                assert_eq!(codec.decode(&key).unwrap().coefficient(), coefficient);
                assert_eq!(
                    ranges.iter().flatten().any(|r| r.first <= key && key <= r.last),
                    raw_compare(coefficient, threshold, op)
                );
            }
        }
    }
    let codec = DecimalIndexKeyCodec::new(DecimalType::new(20, 4).unwrap());
    let threshold = Decimal::parse_literal("-9999999999999999.99985").unwrap();
    let lower = Decimal::parse_literal("-9999999999999999.9999").unwrap();
    let upper = Decimal::parse_literal("-9999999999999999.9998").unwrap();
    let [Some(r), None] = codec.ranges(C::Lt, Some(threshold)).unwrap() else { panic!("range") };
    assert_eq!(r.last, codec.encode(Some(lower)).unwrap().unwrap());
    let [Some(r), None] = codec.ranges(C::Gt, Some(threshold)).unwrap() else { panic!("range") };
    assert_eq!(r.first, codec.encode(Some(upper)).unwrap().unwrap());
    assert_eq!(codec.ranges(C::Eq, Some(threshold)).unwrap(), [None, None]);
    let full = codec.ranges(C::Ne, Some(threshold)).unwrap();
    assert_eq!(
        full,
        codec
            .ranges(
                C::Lt,
                Some(Decimal::parse_literal("99999999999999999999999999999999999999").unwrap())
            )
            .unwrap()
    );
    // Positive scale-up overflow would be unsafe if multiplied before bounds.
    let wide = DecimalIndexKeyCodec::new(DecimalType::new(38, 38).unwrap());
    for threshold in
        [Decimal::from_coefficient(max, 0).unwrap(), Decimal::from_coefficient(-max, 0).unwrap()]
    {
        assert_eq!(wide.ranges(C::Eq, Some(threshold)).unwrap(), [None, None]);
        assert!(wide.ranges(C::Ne, Some(threshold)).unwrap()[0].is_some());
    }
}

#[test]
fn persisted_blink_tree_exact_decimal_keys_match_scan_oracle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.blink");
    let spec = DecimalType::new(20, 4).unwrap();
    let codec = DecimalIndexKeyCodec::new(spec);
    let rows = [
        (11, -99_999_999_999_999_999_999_i128),
        (4, 100),
        (7, 0),
        (2, -100),
        (9, 99_999_999_999_999_999_999),
        (8, 99_999_999_999_999_999_998),
        (5, 100),
        (1, -1),
        (6, 1),
    ];
    let mut tree = BlinkTreeIndex::new("decimal".into(), path.clone(), 5).unwrap();
    for (id, coefficient) in rows {
        let value = Decimal::from_coefficient(coefficient, 4).unwrap();
        let key = codec.encode(Some(value)).unwrap().unwrap();
        tree.insert(key.to_vec(), i32::to_be_bytes(id).to_vec()).unwrap();
    }
    assert_eq!(codec.encode(None).unwrap(), None);
    let check = |tree: &BlinkTreeIndex| {
        // These coefficients are all safe to multiply by ten for the
        // independent common-scale oracle. Thresholds exercise split keys.
        for threshold in [
            -999_999_999_999_999_999_999_i128,
            -999_999_999_999_999_999_985,
            -1001,
            -1000,
            -995,
            0,
            1,
            999,
            1000,
            1001,
            999_999_999_999_999_999_985,
            999_999_999_999_999_999_990,
        ] {
            let value = Decimal::from_coefficient(threshold, 5).unwrap();
            for op in OPS {
                let ranges = codec.ranges(op, Some(value)).unwrap();
                let mut observed = Vec::new();
                for range in ranges.into_iter().flatten() {
                    let hits =
                        tree.range_scan(&range.first.to_vec(), &range.last.to_vec()).unwrap();
                    for (key, pks) in hits {
                        let canonical = codec.decode(&key).unwrap();
                        assert_eq!(canonical.scale(), 4);
                        for pk in pks {
                            observed.push(i32::from_be_bytes(pk.try_into().unwrap()));
                        }
                    }
                }
                observed.sort_unstable();
                let mut expected: Vec<_> = rows
                    .iter()
                    .filter(|(_, coefficient)| raw_compare(coefficient * 10, threshold, op))
                    .map(|(id, _)| *id)
                    .collect();
                expected.sort_unstable();
                assert_eq!(observed, expected, "persisted provider {op:?} threshold={threshold}");
            }
        }
        let key = codec.encode(Some(spec.parse_exact("0.0100").unwrap())).unwrap().unwrap();
        let mut ids: Vec<_> = tree
            .find_primary_keys(&key.to_vec())
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|pk| i32::from_be_bytes(pk.try_into().unwrap()))
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![4, 5]);
    };
    check(&tree);
    // Admission is pure and precedes any provider insertion. Rejecting a
    // noncanonical stored scale/precision or a malformed raw key cannot
    // modify the established index file.
    let before = std::fs::read(&path).unwrap();
    assert!(codec.encode(Some(Decimal::parse_literal("0.01000").unwrap())).is_err());
    assert!(codec.encode(Some(Decimal::parse_literal("10000000000000000.0000").unwrap())).is_err());
    assert!(codec.decode(&[0_u8; 15]).is_err());
    assert!(codec.decode(&[255_u8; 16]).is_err());
    assert_eq!(codec.encode(None).unwrap(), None);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    drop(tree);
    let tree = BlinkTreeIndex::new("decimal".into(), path, 5).unwrap();
    check(&tree);
}
