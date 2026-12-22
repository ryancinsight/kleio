use kleio::core::query::sql::tokenizer::{Token, Tokenizer};
use kleio::{Connection, Value};

#[test]
fn utf8_identifier_end_is_character_boundary_without_keyword_reinterpretation() {
    let cases = [
        (
            "SELECT caf\u{e9} FROM records",
            vec![
                Token::Select,
                Token::Identifier("caf\u{e9}".into()),
                Token::From,
                Token::Identifier("records".into()),
                Token::EOF,
            ],
        ),
        (
            "SeLeCt \u{540d}\u{5b57}, caf\u{e9}",
            vec![
                Token::Select,
                Token::Identifier("\u{540d}\u{5b57}".into()),
                Token::Comma,
                Token::Identifier("caf\u{e9}".into()),
                Token::EOF,
            ],
        ),
        (
            "SELECT caf\u{e9}1 FROM records WHERE name='Jos\u{e9}'",
            vec![
                Token::Select,
                Token::Identifier("caf\u{e9}1".into()),
                Token::From,
                Token::Identifier("records".into()),
                Token::Where,
                Token::Identifier("name".into()),
                Token::Operator("=".into()),
                Token::StringLiteral("Jos\u{e9}".into()),
                Token::EOF,
            ],
        ),
        ("\u{17f}elect", vec![Token::Identifier("\u{17f}elect".into()), Token::EOF]),
    ];
    let mut failed = Vec::new();
    for (sql, expected) in cases {
        match std::panic::catch_unwind(|| Tokenizer::new(sql).tokenize()) {
            Ok(Ok(actual)) if actual == expected => {}
            other => {
                println!("incorrect tokens/panic for {sql:?}: {other:?}");
                failed.push(sql);
            }
        }
    }
    assert!(failed.is_empty(), "lexical failure for {failed:?}");
}

#[test]
fn unicode_sql_identifier_rejection_is_an_error_not_panic_and_utf8_literals_roundtrip() {
    let result = std::panic::catch_unwind(|| {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
        db.execute("INSERT INTO records VALUES (1,'caf\u{e9}')").unwrap();
        assert!(db.query_all("SELECT caf\u{e9} FROM records").is_err());
        assert!(db.execute("CREATE TABLE caf\u{e9} (id INTEGER PRIMARY KEY)").is_err());
        let rows = db.query_all("SELECT name FROM records WHERE name='caf\u{e9}'").unwrap();
        assert_eq!(rows[0].values, vec![Value::Text("caf\u{e9}".into())]);
    });
    assert!(result.is_ok(), "legacy unsupported Unicode identifiers must not panic");
}
