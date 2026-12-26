use kleio::core::common::types::Decimal;
use kleio::{Connection, QueryResult, Value};

#[test]
fn owned_projection_preserves_public_named_and_scan_results() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_indexed_decimal_transactional(dir.path().join("v3")).unwrap();
    db.execute("CREATE TABLE Samples (id INTEGER PRIMARY KEY, amount DECIMAL(12,4), memo TEXT)")
        .unwrap();
    for id in 1_i64..=5 {
        db.execute_with_params(
            "INSERT INTO Samples VALUES (?,?,?)",
            &[
                Value::Integer(id),
                Value::Decimal(Decimal::from_coefficient(i128::from(id) * 10_000, 4).unwrap()),
                if id == 3 {
                    Value::Null
                } else {
                    Value::Text(format!("row-{id}-{}", "x".repeat(512)))
                },
            ],
        )
        .unwrap();
    }
    db.execute("CREATE INDEX AmountIndex ON Samples (amount)").unwrap();

    // Named selective and broad scan fallback. Compare against an independent
    // typed oracle without assigning an order to unordered SQL.
    for (predicate, expected) in [
        ("amount>=4.0", &[4, 5][..]),
        ("amount>=2.0", &[2, 3, 4, 5]),
        ("amount>=0", &[1, 2, 3, 4, 5]),
    ] {
        let QueryResult::Data(mut data) = db
            .query(&format!("SELECT memo,id,memo,amount,id FROM Samples WHERE {predicate}"))
            .unwrap()
        else {
            panic!("expected rows")
        };
        assert_eq!(data.columns, ["memo", "id", "memo", "amount", "id"]);
        data.rows.sort_by_key(|row| match row.values[1] {
            Value::Integer(id) => id,
            _ => panic!("expected id"),
        });
        assert_eq!(data.rows.len(), expected.len());
        for (row, &id) in data.rows.iter().zip(expected) {
            let [memo, Value::Integer(first), repeated, Value::Decimal(amount), Value::Integer(last)] =
                row.values.as_slice()
            else {
                panic!("expected typed row")
            };
            assert_eq!((*first, *last), (id, id));
            assert_eq!((amount.coefficient(), amount.scale()), (i128::from(id) * 10_000, 4));
            let expected = if id == 3 {
                Value::Null
            } else {
                Value::Text(format!("row-{id}-{}", "x".repeat(512)))
            };
            assert_eq!(memo, &expected);
            assert_eq!(repeated, &expected);
        }
    }
    let names = vec!["memo"; 65];
    for (predicate, count) in [("amount>9.0", 0), ("amount=5.0", 1)] {
        let sql = format!("SELECT {} FROM Samples WHERE {predicate}", names.join(","));
        let QueryResult::Data(data) = db.query(&sql).unwrap() else { panic!("expected rows") };
        assert_eq!(data.columns, names);
        assert_eq!(data.rows.len(), count);
        for row in data.rows {
            assert_eq!(row.values, vec![Value::Text(format!("row-5-{}", "x".repeat(512))); 65]);
        }
    }
}
