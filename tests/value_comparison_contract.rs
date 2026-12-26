use std::cmp::Ordering::{self, Equal, Greater, Less};
use std::hint::black_box;

use kleio::core::common::types::{
    Decimal, SqlDate, SqlInterval, SqlTime, SqlTimestamp, SqlTimestampTz,
};
use kleio::core::graph::storage::InMemoryGraphStore;
use kleio::core::graph::types::GraphData;
use kleio::core::graph::{GraphOperations, GraphQuery};
use kleio::core::zero_cost::views::ValueView;
use kleio::{Connection, QueryResult, Value};

#[path = "support/thread_alloc.rs"]
mod thread_alloc;

// Compare the exact integer and the binary rational encoded by IEEE 754, without
// converting the integer to float or rounding the float to an integer.
fn numeric_reference(a: i64, b: f64) -> Option<Ordering> {
    let bits = b.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let negative = bits >> 63 != 0;
    if exponent == 0x7ff {
        return (fraction == 0).then_some(if negative { Greater } else { Less });
    }
    let significand = if exponent == 0 { fraction } else { fraction | (1 << 52) };
    if significand == 0 {
        return Some(a.cmp(&0));
    }
    if (a < 0) != negative {
        return Some(if negative { Greater } else { Less });
    }
    let magnitude = u128::from(a.unsigned_abs());
    let shift = exponent.max(1) - 1075;
    let order = if shift >= 0 {
        if shift >= 64 {
            Less
        } else {
            magnitude.cmp(&(u128::from(significand) << shift))
        }
    } else if -shift >= 64 {
        if magnitude == 0 {
            Less
        } else {
            Greater
        }
    } else {
        (magnitude << (-shift)).cmp(&u128::from(significand))
    };
    Some(if negative { order.reverse() } else { order })
}

#[test]
fn cross_numeric_order_uses_exact_value_then_representation() {
    let integers = [
        i64::MIN,
        i64::MIN + 1,
        -(1 << 53) - 1,
        -1024,
        -1,
        0,
        1,
        1024,
        1 << 53,
        (1 << 53) + 1,
        i64::MAX - 1,
        i64::MAX,
    ];
    let floats = [
        f64::NEG_INFINITY,
        -(2.0f64).powi(63),
        -1024.0,
        -1.5,
        -1.0,
        -f64::from_bits(1),
        -0.0,
        0.0,
        f64::from_bits(1),
        0.5,
        1.0,
        1024.0,
        (2.0f64).powi(53),
        (2.0f64).powi(63),
        f64::INFINITY,
        f64::NAN,
    ];
    let verify = |a: i64, b: f64| {
        let expected = numeric_reference(a, b).map(|o| o.then(Less));
        let (left, right) = (Value::Integer(a), Value::Float(b));
        assert_ne!(left, right);
        assert_eq!(left.partial_cmp(&right), expected, "{a} vs {b:?}");
        assert_eq!(right.partial_cmp(&left), expected.map(Ordering::reverse));
    };
    for a in integers {
        for b in floats {
            verify(a, b);
        }
    }
    // Deterministic whole-bit-pattern coverage, including high exponents and subnormals.
    let mut state = 0xd1b5_4a32_d192_ed03u64;
    for _ in 0..16_384 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let a = state as i64;
        verify(a, f64::from_bits(state.rotate_left(31)));
        verify(a, a as f64);
    }
}

#[test]
fn owned_and_borrowed_traits_obey_partial_order_laws() {
    let values = [
        Value::Null,
        Value::Boolean(false),
        Value::Boolean(true),
        Value::Integer(i64::MIN),
        Value::Integer(-1),
        Value::Integer(0),
        Value::Integer(1),
        Value::Integer(i64::MAX),
        Value::Float(f64::NEG_INFINITY),
        Value::Float(-1.0),
        Value::Float(-0.0),
        Value::Float(0.0),
        Value::Float(0.5),
        Value::Float(1.0),
        Value::Float(f64::INFINITY),
        Value::Float(f64::NAN),
        Value::Text("alpha".into()),
        Value::Text("beta".into()),
        Value::Blob(vec![1, 2]),
        Value::Blob(vec![1, 3]),
        Value::Vector(vec![]),
        Value::Vector(vec![0.0, f32::INFINITY]),
        Value::Vector(vec![-0.0, f32::INFINITY]),
        Value::Vector(vec![1.0]),
        Value::Vector(vec![f32::NAN]),
        Value::Decimal(Decimal::parse_literal("1.0").unwrap()),
        Value::Decimal(Decimal::parse_literal("1.00").unwrap()),
        Value::Decimal(Decimal::parse_literal("2.0").unwrap()),
        Value::Date(SqlDate::parse("2026-12-24").unwrap()),
        Value::Date(SqlDate::parse("2026-12-25").unwrap()),
        Value::Time(SqlTime::parse("00:00:00").unwrap()),
        Value::Time(SqlTime::parse("23:59:59").unwrap()),
        Value::Timestamp(SqlTimestamp::parse("2026-12-24T00:00:00").unwrap()),
        Value::Timestamp(SqlTimestamp::parse("2026-12-25T00:00:00").unwrap()),
        Value::TimestampTz(SqlTimestampTz::parse("2026-12-25T00:00:00Z").unwrap()),
        Value::TimestampTz(SqlTimestampTz::parse("2026-12-24T19:00:00-05:00").unwrap()),
        Value::Interval(SqlInterval { months: 1, days: 0, micros: 0 }),
        Value::Interval(SqlInterval { months: 0, days: 30, micros: 0 }),
        Value::Uuid([0; 16]),
        Value::Uuid([1; 16]),
        Value::Json(serde_json::json!({"a":[1, {"b":true}]})),
        Value::Json(serde_json::json!({"a":[1, {"b":true}]})),
        Value::Json(serde_json::json!({"a":[1, {"b":false}]})),
    ];
    for a in &values {
        for b in &values {
            let order = a.partial_cmp(b);
            assert_eq!(order == Some(Equal), a == b, "{a:?} vs {b:?}");
            assert_eq!(ValueView::from_value(a) == ValueView::from_value(b), a == b);
            assert_eq!(order, b.partial_cmp(a).map(Ordering::reverse));
            assert_eq!(a < b, order == Some(Less));
            assert_eq!(a <= b, matches!(order, Some(Less | Equal)));
            for c in &values {
                if a <= b && b <= c {
                    assert!(a <= c);
                }
                if a < b && b < c {
                    assert!(a < c);
                }
            }
        }
    }
    assert_eq!(values[20].partial_cmp(&values[20]), Some(Equal));
    assert_eq!(values[21].partial_cmp(&values[22]), Some(Equal));
    assert_eq!(values[21].partial_cmp(&values[23]), None);
    assert_eq!(values[24].partial_cmp(&values[24]), None);
}

#[test]
fn comparisons_and_views_do_not_allocate() {
    let a = Value::Vector(vec![0.0; 4096]);
    let b = Value::Vector(vec![-0.0; 4096]);
    let i = Value::Integer(1024);
    let f = Value::Float(1024.0);
    let ja = Value::Json(serde_json::json!({"nested": [1, {"x": true}]}));
    let jb = ja.clone();
    let (result, counts) = thread_alloc::measure(|| {
        let (a, b, i, f, ja, jb) = black_box((&a, &b, &i, &f, &ja, &jb));
        (
            a.partial_cmp(b),
            i.partial_cmp(f),
            ValueView::from_value(a) == ValueView::from_value(b),
            ja.partial_cmp(jb),
            ValueView::from_value(ja) == ValueView::from_value(jb),
        )
    });
    assert_eq!(result, (Some(Equal), Some(Less), true, Some(Equal), true));
    assert_eq!(counts, (0, 0));
}

#[test]
fn graph_lookup_distinguishes_numeric_storage_types() {
    let mut graph = InMemoryGraphStore::new();
    let i = graph
        .add_node(GraphData::new("sample".into()).with_property("n".into(), Value::Integer(1024)))
        .unwrap();
    let f = graph
        .add_node(GraphData::new("sample".into()).with_property("n".into(), Value::Float(1024.0)))
        .unwrap();
    assert_eq!(graph.find_nodes_by_property("n", &Value::Integer(1024)).unwrap(), vec![i]);
    assert_eq!(graph.find_nodes_by_property("n", &Value::Float(1024.0)).unwrap(), vec![f]);
}

#[test]
fn public_sql_integer_predicates_still_select_expected_rows() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY, n INTEGER)").unwrap();
    db.execute("INSERT INTO samples VALUES (1,1024),(2,1025)").unwrap();
    let QueryResult::Data(rows) = db
        .execute_with_params("SELECT id FROM samples WHERE n = ?", &[Value::Integer(1024)])
        .unwrap()
    else {
        panic!("expected data");
    };
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0].values, [Value::Integer(1)]);
    let rows = db.query_all("SELECT id FROM samples WHERE n != 1024").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].values, [Value::Integer(2)]);
}

#[test]
fn public_relational_operators_coerce_numeric_values_and_preserve_null() {
    let dir = tempfile::tempdir().unwrap();
    let mut conns = [
        Connection::open_in_memory().unwrap(),
        Connection::open_sql_transactional(dir.path()).unwrap(),
    ];
    let sql = "SELECT $1 = $2 AS eq, $1 != $2 AS ne, $1 < $2 AS lt, $1 <= $2 AS le, $1 > $2 AS gt, $1 >= $2 AS ge";
    for db in &mut conns {
        for (a, b) in
            [(1024, 1024.0), (i64::MIN, -(2.0f64).powi(63)), (i64::MAX, (2.0f64).powi(63))]
        {
            let expected = numeric_reference(a, b).unwrap();
            for (lhs, rhs, ord) in [
                (Value::Integer(a), Value::Float(b), expected),
                (Value::Float(b), Value::Integer(a), expected.reverse()),
            ] {
                let QueryResult::Data(rows) = db.execute_with_params(sql, &[lhs, rhs]).unwrap()
                else {
                    panic!("expected data");
                };
                assert_eq!(
                    rows.rows[0].values,
                    [ord.is_eq(), ord.is_ne(), ord.is_lt(), ord.is_le(), ord.is_gt(), ord.is_ge()]
                        .map(Value::Boolean)
                );
            }
        }
        let QueryResult::Data(rows) =
            db.execute_with_params(sql, &[Value::Integer(1024), Value::Null]).unwrap()
        else {
            panic!("expected data");
        };
        assert_eq!(rows.rows[0].values, vec![Value::Null; 6]);
    }
}
