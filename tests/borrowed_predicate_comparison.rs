use kleio::core::common::types::{Row, Value};
use kleio::core::zero_cost::{BorrowedPredicate, BorrowedValue, ComparisonOp};

const OPS: [ComparisonOp; 6] = [
    ComparisonOp::Equal,
    ComparisonOp::NotEqual,
    ComparisonOp::LessThan,
    ComparisonOp::LessThanOrEqual,
    ComparisonOp::GreaterThan,
    ComparisonOp::GreaterThanOrEqual,
];

// Numeric ranks provide the reference independently of floating-point comparisons.
// Both signed zeros have the same rank; NaNs are explicitly unordered.
const VALUES: [(f64, Option<i32>); 12] = [
    (f64::NEG_INFINITY, Some(0)),
    (-f64::MAX, Some(1)),
    (-1.0, Some(2)),
    (-f64::from_bits(1), Some(3)),
    (-0.0, Some(4)),
    (0.0, Some(4)),
    (f64::from_bits(1), Some(5)),
    (1.0, Some(6)),
    (f64::MAX, Some(7)),
    (f64::INFINITY, Some(8)),
    (f64::NAN, None),
    (f64::from_bits(0xfff8_0000_0000_0042), None),
];

fn expected(row_rank: Option<i32>, predicate_rank: Option<i32>) -> [bool; 6] {
    match (row_rank, predicate_rank) {
        (Some(row), Some(predicate)) => match row.cmp(&predicate) {
            std::cmp::Ordering::Less => [false, true, true, true, false, false],
            std::cmp::Ordering::Equal => [true, false, false, true, false, true],
            std::cmp::Ordering::Greater => [false, true, false, false, true, true],
        },
        _ => [false, true, false, false, false, false],
    }
}

#[test]
fn public_borrowed_float_predicate_matches_ieee_truth_table() {
    for (lhs, rhs) in [(2.0, 1.0), (0.0, 1.0)] {
        let row = Row::new(vec![Value::Float(lhs)]);
        assert!(
            BorrowedPredicate::new(0, ComparisonOp::NotEqual, BorrowedValue::Float(rhs))
                .evaluate(&row),
            "{lhs} != {rhs}"
        );
    }
    for (row_value, row_rank) in VALUES {
        let row = Row::new(vec![Value::Float(row_value)]);
        for (predicate_value, predicate_rank) in VALUES {
            for (op, truth) in OPS.into_iter().zip(expected(row_rank, predicate_rank)) {
                let predicate =
                    BorrowedPredicate::new(0, op, BorrowedValue::Float(predicate_value));
                assert_eq!(
                    predicate.evaluate(&row),
                    truth,
                    "{row_value:?} {op:?} {predicate_value:?}"
                );
            }
        }
    }
}

#[test]
fn public_borrowed_integer_and_incompatible_types_keep_contract() {
    let row = Row::new(vec![Value::Integer(2)]);
    for rhs in [1_i64, 2, 3] {
        for (op, truth) in OPS.into_iter().zip(expected(Some(2), Some(rhs as i32))) {
            assert_eq!(
                BorrowedPredicate::new(0, op, BorrowedValue::Integer(rhs)).evaluate(&row),
                truth
            );
            assert!(!BorrowedPredicate::new(0, op, BorrowedValue::Float(rhs as f64)).evaluate(&row));
            assert!(!BorrowedPredicate::new(1, op, BorrowedValue::Integer(rhs)).evaluate(&row));
        }
    }
    let row = Row::new(vec![Value::Float(2.0)]);
    for op in [ComparisonOp::Like, ComparisonOp::NotLike, ComparisonOp::In, ComparisonOp::NotIn] {
        assert!(!BorrowedPredicate::new(0, op, BorrowedValue::Float(2.0)).evaluate(&row));
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn scalar_comparison_requests_no_allocations() {
    use std::hint::black_box;
    use thread_alloc::measure;

    let rows = VALUES.map(|(value, _)| Row::new(vec![Value::Float(value)]));
    let predicates = OPS.map(|op| BorrowedPredicate::new(0, op, BorrowedValue::Float(1.0)));
    let expected_hits: usize = VALUES
        .iter()
        .map(|&(_, rank)| expected(rank, Some(6)).iter().filter(|&&hit| hit).count())
        .sum();
    let (hits, counts) = measure(|| {
        let mut hits = 0;
        for _ in 0..10_000 {
            for row in &rows {
                for predicate in &predicates {
                    hits += usize::from(black_box(predicate).evaluate(black_box(row)));
                }
            }
        }
        hits
    });
    assert_eq!(hits, 10_000 * expected_hits);
    assert_eq!(counts, (0, 0));
    let (_, deliberate) = measure(|| black_box(vec![7_u8; 128]));
    assert_eq!(deliberate, (1, 128));
}
