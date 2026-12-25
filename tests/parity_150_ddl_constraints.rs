use kleio::{Connection, OxidbError, QueryResult, Value};

fn query_rows(conn: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    match conn.query(sql).expect("query failed") {
        QueryResult::Data(ds) => ds.rows.into_iter().map(|r| r.values).collect(),
        other => panic!("expected Data result for '{sql}', got {other:?}"),
    }
}

#[test]
fn composite_pk_unique_nulls_distinct_check_3vl_and_defaults() {
    let dir_v4 = tempfile::tempdir().expect("v4 dir");
    let mut conns = [Connection::open_sql_transactional(dir_v4.path()).expect("v4")];
    for conn in &mut conns {
        conn.execute(
            "CREATE TABLE orders ( \
               tenant TEXT NOT NULL, \
               orderno INTEGER NOT NULL, \
               sku TEXT, \
               qty INTEGER DEFAULT 1 CHECK (qty > 0), \
               tag TEXT DEFAULT 'std', \
               PRIMARY KEY (tenant, orderno), \
               CONSTRAINT uqtenantsku UNIQUE (tenant, sku) \
             )",
        )
        .expect("create orders");

        conn.execute("INSERT INTO orders (tenant, orderno, sku) VALUES ('a', 1, NULL)")
            .expect("ins 1");
        // Multiple NULLs in UNIQUE are distinct per SQL standard.
        conn.execute("INSERT INTO orders (tenant, orderno, sku) VALUES ('a', 2, NULL)")
            .expect("ins 2");
        conn.execute("INSERT INTO orders (tenant, orderno, sku, qty) VALUES ('a', 3, 'x1', NULL)")
            .expect("check unknown passes");
        conn.execute("INSERT INTO orders (tenant, orderno, sku, qty) VALUES ('b', 1, 'x1', 5)")
            .expect("same orderno diff tenant");

        assert_eq!(
            query_rows(
                conn,
                "SELECT tenant, orderno, qty, tag FROM orders WHERE tenant = 'a' AND orderno = 1"
            ),
            vec![vec![
                Value::Text("a".into()),
                Value::Integer(1),
                Value::Integer(1),
                Value::Text("std".into()),
            ]]
        );

        // Composite PK violation
        assert!(matches!(
            conn.execute("INSERT INTO orders (tenant, orderno, sku) VALUES ('a', 1, 'z')"),
            Err(OxidbError::ConstraintViolation(_))
        ));
        // Multi-column UNIQUE violation
        assert!(matches!(
            conn.execute("INSERT INTO orders (tenant, orderno, sku) VALUES ('a', 4, 'x1')"),
            Err(OxidbError::ConstraintViolation(_))
        ));
        // CHECK failure (FALSE rejects)
        assert!(matches!(
            conn.execute("INSERT INTO orders (tenant, orderno, qty) VALUES ('a', 5, 0)"),
            Err(OxidbError::ConstraintViolation(_))
        ));
    }
}

#[test]
fn foreign_keys_restrict_cascade_set_null_and_drop_alter_table() {
    let dir_v4 = tempfile::tempdir().expect("v4 dir");
    let mut conns = [Connection::open_sql_transactional(dir_v4.path()).expect("v4")];
    for conn in &mut conns {
        conn.execute("CREATE TABLE parent (id INTEGER PRIMARY KEY, name TEXT)").expect("parent");
        conn.execute(
            "CREATE TABLE childcascade (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES parent(id) ON DELETE CASCADE)",
        )
        .expect("child cascade");
        conn.execute(
            "CREATE TABLE childsetnull (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES parent(id) ON DELETE SET NULL)",
        )
        .expect("child setnull");
        conn.execute(
            "CREATE TABLE childrestrict (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES parent(id) ON DELETE RESTRICT)",
        )
        .expect("child restrict");

        conn.execute("INSERT INTO parent VALUES (1, 'p1'), (2, 'p2')").expect("ins p");
        conn.execute("INSERT INTO childcascade VALUES (10, 1)").expect("ins cc");
        conn.execute("INSERT INTO childsetnull VALUES (20, 1)").expect("ins cs");
        conn.execute("INSERT INTO childrestrict VALUES (30, 2)").expect("ins cr");
        // NULL FK allowed (MATCH SIMPLE)
        conn.execute("INSERT INTO childrestrict VALUES (31, NULL)").expect("ins null fk");

        // Non-existent parent fails
        assert!(matches!(
            conn.execute("INSERT INTO childcascade VALUES (99, 999)"),
            Err(OxidbError::ConstraintViolation(_))
        ));

        // RESTRICT blocks delete of parent 2
        assert!(matches!(
            conn.execute("DELETE FROM parent WHERE id = 2"),
            Err(OxidbError::ConstraintViolation(_))
        ));

        // Deleting parent 1 cascades childcascade and sets childsetnull.pid = NULL
        conn.execute("DELETE FROM parent WHERE id = 1").expect("del p1");
        assert_eq!(query_rows(conn, "SELECT id FROM childcascade"), Vec::<Vec<Value>>::new());
        assert_eq!(
            query_rows(conn, "SELECT id, pid FROM childsetnull"),
            vec![vec![Value::Integer(20), Value::Null]]
        );

        // DROP TABLE RESTRICT fails while childrestrict references parent
        assert!(matches!(
            conn.execute("DROP TABLE parent RESTRICT"),
            Err(OxidbError::ConstraintViolation(_))
        ));
        conn.execute("DROP TABLE childrestrict").expect("drop childrestrict");
        conn.execute("DROP TABLE IF EXISTS nonexistent").expect("drop if exists");

        // ALTER TABLE ADD COLUMN (with DEFAULT), RENAME COLUMN, ADD/DROP CONSTRAINT, RENAME TO
        conn.execute("ALTER TABLE parent ADD COLUMN status TEXT DEFAULT 'active'")
            .expect("add col");
        assert_eq!(
            query_rows(conn, "SELECT id, status FROM parent"),
            vec![vec![Value::Integer(2), Value::Text("active".into())]]
        );
        conn.execute("ALTER TABLE parent RENAME COLUMN name TO title").expect("rename col");
        conn.execute("ALTER TABLE parent ADD CONSTRAINT chktitle CHECK (LENGTH(title) > 0)")
            .expect("add check");
        assert!(matches!(
            conn.execute("INSERT INTO parent VALUES (3, '', 'active')"),
            Err(OxidbError::ConstraintViolation(_))
        ));
        conn.execute("ALTER TABLE parent DROP CONSTRAINT chktitle").expect("drop check");
        conn.execute("ALTER TABLE parent RENAME TO renamedparent").expect("rename table");
        assert_eq!(
            query_rows(conn, "SELECT id, title FROM renamedparent"),
            vec![vec![Value::Integer(2), Value::Text("p2".into())]]
        );
        conn.execute("DROP TABLE renamedparent CASCADE").expect("drop cascade");
    }
}
