use kleio::{Connection, Value};
#[test]
fn supported_inclusive_comparisons_tokenize_and_preserve_boundaries() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,age INTEGER NOT NULL)").unwrap();
    db.execute("INSERT INTO records VALUES (1,24),(2,25),(3,26)").unwrap();
    let mut failures = Vec::new();
    for (sql, expected) in [
        ("SELECT id FROM records WHERE age >= 25", vec![2, 3]),
        ("SELECT id FROM records WHERE age<=25", vec![1, 2]),
        ("SELECT id FROM records WHERE age != 25", vec![1, 3]),
        ("SELECT id FROM records WHERE age <> 25", vec![1, 3]),
        ("SELECT id FROM records WHERE age > 25", vec![3]),
        ("SELECT id FROM records WHERE age < 25", vec![1]),
        ("SELECT id FROM records WHERE age = 25", vec![2]),
    ] {
        match db.query_all(sql) {
            Ok(rows) => {
                let mut ids = rows
                    .into_iter()
                    .map(|row| match row.values[0] {
                        Value::Integer(id) => id,
                        _ => panic!("expected typed id"),
                    })
                    .collect::<Vec<_>>();
                ids.sort_unstable();
                assert_eq!(ids, expected);
            }
            Err(error) => {
                println!("{sql}: {error}");
                failures.push(sql);
            }
        }
    }
    for sql in [
        "SELECT id FROM records WHERE age > = 25",
        "SELECT id FROM records WHERE age < = 25",
        "SELECT id FROM records WHERE age == 25",
        "SELECT id FROM records WHERE age >= = 25",
        "SELECT id FROM records WHERE age ! = 25",
    ] {
        assert!(db.query_all(sql).is_err(), "unsupported split/operator was accepted: {sql}");
    }
    assert!(failures.is_empty(), "supported comparison spellings rejected: {failures:?}");
}

#[test]
fn tokenizer_never_combines_nonadjacent_or_unsupported_operator_spelling() {
    use kleio::core::query::sql::tokenizer::{Token, Tokenizer};
    let tokens = Tokenizer::new(">= <= != > = < = == <> >= = ! =").tokenize().unwrap();
    let expected = [">=", "<=", "!=", ">", "=", "<", "=", "=", "=", "<>", ">=", "=", "!", "="];
    let actual = tokens
        .into_iter()
        .filter_map(|token| match token {
            Token::Operator(op) => Some(op),
            Token::EOF => None,
            _ => panic!("nonoperator token"),
        })
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
}
