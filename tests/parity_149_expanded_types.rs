//! Parity integration tests for Issue #149: expanded transactional data types
//! (`BOOLEAN`, `DOUBLE PRECISION`, `BYTEA`/`BLOB`, `DATE`, `TIME`, `TIMESTAMP`,
//! `TIMESTAMPTZ`, `INTERVAL`, `UUID`, `JSON`/`JSONB`, strict `VARCHAR(n)`,
//! bare `DECIMAL`/`NUMERIC`, exact `Decimal` arithmetic/aggregates) and strict
//! legacy runtime type enforcement.

use kleio::core::common::types::{
    Decimal, SqlDate, SqlInterval, SqlTime, SqlTimestamp, SqlTimestampTz,
};
use kleio::core::execution::operators::aggregate::{AggregateOperator, AggregateSpec};
use kleio::core::execution::{ExecutionOperator, Tuple};
use kleio::core::query::sql::ast::AggregateFunction;
use kleio::core::types::DataType;
use kleio::{Connection, OxidbError, QueryResult, Value};

struct StaticRows(Vec<Tuple>);
impl ExecutionOperator for StaticRows {
    fn execute(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = Result<Tuple, OxidbError>> + Send + Sync>, OxidbError> {
        Ok(Box::new(self.0.clone().into_iter().map(Ok)))
    }
}

fn round_trip_expanded_types(db: &mut Connection, label: &str) {
    db.execute(
        "CREATE TABLE typed (\
            id INTEGER PRIMARY KEY, \
            flag BOOLEAN, \
            ratio DOUBLE PRECISION, \
            raw BYTEA, \
            code VARCHAR(4), \
            amt NUMERIC, \
            d DATE, \
            t TIME, \
            ts TIMESTAMP, \
            tstz TIMESTAMPTZ, \
            iv INTERVAL, \
            uid UUID, \
            doc JSON, \
            docb JSONB\
        )",
    )
    .expect("create typed table");

    db.execute(
        "INSERT INTO typed VALUES (\
            1, true, 3.25, '\\\\xdeadbeef', 'éééé', 12345.6789, \
            '2024-02-29', '14:30:15.5', '2026-06-01T09:00:00', \
            '2026-06-01T11:00:00+02:00', '1 year 2 months 3 days', \
            '550e8400-e29b-41d4-a716-446655440000', \
            '{\"a\":1,\"b\":\"ok\"}', '{\"x\":[1,2]}'\
        )",
    )
    .expect("insert valid typed row");

    let QueryResult::Data(data) = db.query("SELECT * FROM typed WHERE id = 1").expect("select")
    else {
        panic!("expected rows for {label}");
    };
    assert_eq!(data.rows.len(), 1);
    let r = &data.rows[0].values;
    assert_eq!(r[0], Value::Integer(1), "{label}: id");
    assert_eq!(r[1], Value::Boolean(true), "{label}: bool");
    assert_eq!(r[2], Value::Float(3.25), "{label}: double");
    assert_eq!(r[3], Value::Blob(vec![0xde, 0xad, 0xbe, 0xef]), "{label}: bytea");
    assert_eq!(r[4], Value::Text("éééé".into()), "{label}: varchar(4) UTF-8 chars");
    assert_eq!(
        r[5],
        Value::Decimal(Decimal::parse_literal("12345.6789").expect("dec")),
        "{label}: numeric"
    );
    assert_eq!(r[6], Value::Date(SqlDate::parse("2024-02-29").expect("date")), "{label}: date");
    assert_eq!(r[7], Value::Time(SqlTime::parse("14:30:15.5").expect("time")), "{label}: time");
    assert_eq!(
        r[8],
        Value::Timestamp(SqlTimestamp::parse("2026-06-01T09:00:00").expect("ts")),
        "{label}: ts"
    );
    // +02:00 normalized to UTC equals 09:00:00Z!
    assert_eq!(
        r[9],
        Value::TimestampTz(SqlTimestampTz::parse("2026-06-01T09:00:00Z").expect("tstz")),
        "{label}: tstz UTC normalization"
    );
    assert_eq!(
        r[10],
        Value::Interval(SqlInterval::parse("14 months 3 days").expect("iv")),
        "{label}: interval"
    );
    let expected_uuid =
        *uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").expect("uuid").as_bytes();
    assert_eq!(r[11], Value::Uuid(expected_uuid), "{label}: uuid");
    assert_eq!(r[12], Value::Json(serde_json::json!({"a": 1, "b": "ok"})), "{label}: json");
    assert_eq!(r[13], Value::Json(serde_json::json!({"x": [1, 2]})), "{label}: jsonb");

    // Reject invalid values for every strict type.
    for bad_sql in [
        "INSERT INTO typed VALUES (2, 'notbool', 1.0, '\\\\xaa', 'a', 1, '2024-01-01', '00:00:00', '2024-01-01T00:00:00', '2024-01-01T00:00:00Z', '1 day', '550e8400-e29b-41d4-a716-446655440000', '{}', '{}')",
        "INSERT INTO typed VALUES (2, true, 1.0, '\\\\xzz', 'a', 1, '2024-01-01', '00:00:00', '2024-01-01T00:00:00', '2024-01-01T00:00:00Z', '1 day', '550e8400-e29b-41d4-a716-446655440000', '{}', '{}')",
        "INSERT INTO typed VALUES (2, true, 1.0, '\\\\xaa', 'abcde', 1, '2024-01-01', '00:00:00', '2024-01-01T00:00:00', '2024-01-01T00:00:00Z', '1 day', '550e8400-e29b-41d4-a716-446655440000', '{}', '{}')",
        "INSERT INTO typed VALUES (2, true, 1.0, '\\\\xaa', 'a', 1, '2025-02-29', '00:00:00', '2024-01-01T00:00:00', '2024-01-01T00:00:00Z', '1 day', '550e8400-e29b-41d4-a716-446655440000', '{}', '{}')",
        "INSERT INTO typed VALUES (2, true, 1.0, '\\\\xaa', 'a', 1, '2024-01-01', '25:00:00', '2024-01-01T00:00:00', '2024-01-01T00:00:00Z', '1 day', '550e8400-e29b-41d4-a716-446655440000', '{}', '{}')",
        "INSERT INTO typed VALUES (2, true, 1.0, '\\\\xaa', 'a', 1, '2024-01-01', '00:00:00', '2024-01-01T00:00:00', '2024-01-01T00:00:00Z', '1 day', 'not-a-uuid', '{}', '{}')",
        "INSERT INTO typed VALUES (2, true, 1.0, '\\\\xaa', 'a', 1, '2024-01-01', '00:00:00', '2024-01-01T00:00:00', '2024-01-01T00:00:00Z', '1 day', '550e8400-e29b-41d4-a716-446655440000', '{bad json}', '{}')",
    ] {
        assert!(
            matches!(db.execute(bad_sql), Err(OxidbError::ConstraintViolation(_))),
            "{label}: expected ConstraintViolation for {bad_sql}"
        );
    }

    // Strict VARCHAR(4) enforcement on UPDATE too.
    assert!(matches!(
        db.execute("UPDATE typed SET code = '12345' WHERE id = 1"),
        Err(OxidbError::ConstraintViolation(_))
    ));
}

#[test]
fn expanded_types_survive_checkpoint_and_reopen_in_v4_and_legacy() {
    let dir = tempfile::tempdir().expect("tempdir");

    let v4_path = dir.path().join("v4");
    let mut v4 = Connection::open_sql_transactional(&v4_path).expect("open v4");
    round_trip_expanded_types(&mut v4, "v4");
    v4.checkpoint().expect("checkpoint v4");
    drop(v4);
    let mut v4_reopen = Connection::open_sql_transactional(&v4_path).expect("reopen v4");
    let QueryResult::Data(reopened) =
        v4_reopen.query("SELECT id, code, amt, d FROM typed WHERE id = 1").expect("reopen query")
    else {
        panic!("expected v4 rows after reopen");
    };
    assert_eq!(reopened.rows[0].values[1], Value::Text("éééé".into()));
    assert_eq!(
        reopened.rows[0].values[2],
        Value::Decimal(Decimal::parse_literal("12345.6789").expect("dec"))
    );
    assert_eq!(reopened.rows[0].values[3], Value::Date(SqlDate::parse("2024-02-29").expect("d")));

    let legacy_path = dir.path().join("legacy").join("test.db");
    std::fs::create_dir_all(legacy_path.parent().expect("parent")).expect("mkdir");
    let mut legacy = Connection::open(&legacy_path).expect("open legacy");
    round_trip_expanded_types(&mut legacy, "legacy");
}

#[test]
fn decimal_exact_avg_and_arithmetic_and_legacy_type_enforcement() {
    let d1 = Decimal::parse_literal("10.00").expect("d1");
    let d2 = Decimal::parse_literal("20.00").expect("d2");
    let d3 = Decimal::parse_literal("30.00").expect("d3");
    let mut agg = AggregateOperator::new(
        Box::new(StaticRows(vec![
            vec![DataType::Decimal(d1)],
            vec![DataType::Decimal(d2)],
            vec![DataType::Decimal(d3)],
            vec![DataType::Null],
        ])),
        vec![
            AggregateSpec { function: AggregateFunction::Sum, column_index: Some(0), alias: None },
            AggregateSpec { function: AggregateFunction::Avg, column_index: Some(0), alias: None },
            AggregateSpec { function: AggregateFunction::Min, column_index: Some(0), alias: None },
            AggregateSpec { function: AggregateFunction::Max, column_index: Some(0), alias: None },
        ],
        vec![],
    );
    let out: Vec<Tuple> = agg.execute().expect("exec").collect::<Result<_, _>>().expect("collect");
    assert_eq!(out[0][0], DataType::Decimal(Decimal::parse_literal("60.00").expect("sum")));
    assert_eq!(out[0][1], DataType::Decimal(Decimal::parse_literal("20.000000").expect("avg")));
    assert_eq!(out[0][2], DataType::Decimal(d1));
    assert_eq!(out[0][3], DataType::Decimal(d3));

    // Legacy enforces runtime column types on INSERT and UPDATE (rejects string into int).
    let mut db = Connection::open_in_memory().expect("mem");
    db.execute("CREATE TABLE strict_leg (id INTEGER PRIMARY KEY, count INTEGER, flag BOOLEAN)")
        .expect("create");
    assert!(matches!(
        db.execute("INSERT INTO strict_leg VALUES (1, 'oops', true)"),
        Err(OxidbError::ConstraintViolation(_))
    ));
    db.execute("INSERT INTO strict_leg VALUES (1, 10, false)").expect("valid insert");
    assert!(matches!(
        db.execute("UPDATE strict_leg SET flag = 123 WHERE id = 1"),
        Err(OxidbError::ConstraintViolation(_))
    ));
}
