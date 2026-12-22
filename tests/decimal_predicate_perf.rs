use kleio::core::common::types::Decimal;
use kleio::{Connection, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

struct Counting;
static ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static ALLOCATOR: Counting = Counting;
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ENABLED.load(Relaxed) {
            ALLOCATIONS.fetch_add(1, Relaxed);
            BYTES.fetch_add(layout.size(), Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if ENABLED.load(Relaxed) {
            ALLOCATIONS.fetch_add(1, Relaxed);
            BYTES.fetch_add(size, Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }
}

fn measure<T>(run: impl FnOnce() -> T) -> (T, u128, usize, usize) {
    ALLOCATIONS.store(0, Relaxed);
    BYTES.store(0, Relaxed);
    ENABLED.store(true, Relaxed);
    let start = std::time::Instant::now();
    let rows = run();
    let ns = start.elapsed().as_nanos();
    ENABLED.store(false, Relaxed);
    (rows, ns, ALLOCATIONS.load(Relaxed), BYTES.load(Relaxed))
}

#[test]
#[ignore = "manual native release comparison using synthetic profile"]
fn server_predicate_v_client_filter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("BEGIN").unwrap();
    // Exactly one selected adjacent high value per 32 rows. Retain all source rows.
    for id in 0_i64..1024 {
        let literal = if id % 32 == 0 { "9999999999999999.9999" } else { "9999999999999999.9998" };
        let amount = Decimal::parse_literal(literal).unwrap();
        db.execute_with_params(
            "INSERT INTO samples VALUES (?,?)",
            &[Value::Integer(id), Value::Decimal(amount)],
        )
        .unwrap();
    }
    db.execute("COMMIT").unwrap();
    let threshold = Decimal::parse_literal("9999999999999999.99985").unwrap();
    let run = |db: &mut Connection, server: bool| {
        let query = if server {
            "SELECT id,amount FROM samples WHERE amount>9999999999999999.99985"
        } else {
            "SELECT id,amount FROM samples"
        };
        let mut ids: Vec<_> = db
            .query_all(query)
            .unwrap()
            .into_iter()
            .filter_map(|row| {
                let [Value::Integer(id), Value::Decimal(amount)] = row.values.as_slice() else {
                    panic!("unexpected row")
                };
                (server || *amount > threshold).then_some(*id)
            })
            .collect();
        ids.sort_unstable();
        ids
    };
    let expected: Vec<_> = (0_i64..1024).filter(|id| id % 32 == 0).collect();
    for server in [false, true] {
        assert_eq!(run(&mut db, server), expected);
    }
    for pair in 0..6 {
        for server in [pair % 2 == 1, pair % 2 == 0] {
            let (rows, ns, allocs, bytes) = measure(|| run(&mut db, server));
            assert_eq!(rows, expected);
            eprintln!("server={server} rows={} time_ns={ns} allocation_calls={allocs} requested_bytes={bytes}", rows.len());
        }
    }
}

#[test]
#[ignore = "manual native release comparison using synthetic profile"]
fn server_order_v_client_sort() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("BEGIN").unwrap();
    // Many duplicate values and exact signed coefficients, adversarial row
    // order; tie ordering is explicitly specified on the unique integer key.
    for id in 0_i64..1024 {
        let coefficient = i128::from((id * 37) % 61 - 30);
        let amount = Decimal::from_coefficient(coefficient, 4).unwrap();
        db.execute_with_params(
            "INSERT INTO samples VALUES (?,?)",
            &[Value::Integer(id), Value::Decimal(amount)],
        )
        .unwrap();
    }
    db.execute("COMMIT").unwrap();
    let run = |db: &mut Connection, server: bool| {
        let sql = if server {
            "SELECT id,amount FROM samples ORDER BY amount,id"
        } else {
            "SELECT id,amount FROM samples"
        };
        let mut rows = db.query_all(sql).unwrap();
        if !server {
            rows.sort_by(|a, b| {
                let [Value::Integer(ai), Value::Decimal(av)] = a.values.as_slice() else {
                    panic!("bad row")
                };
                let [Value::Integer(bi), Value::Decimal(bv)] = b.values.as_slice() else {
                    panic!("bad row")
                };
                av.cmp(bv).then_with(|| ai.cmp(bi))
            });
        }
        rows.into_iter()
            .map(|row| {
                let Value::Integer(id) = row.values[0] else { panic!("bad PK") };
                id
            })
            .collect::<Vec<_>>()
    };
    let mut expected: Vec<_> = (0_i64..1024).collect();
    expected.sort_by_key(|id| ((id * 37) % 61 - 30, *id));
    for server in [false, true] {
        assert_eq!(run(&mut db, server), expected);
    }
    for pair in 0..6 {
        for server in [pair % 2 == 1, pair % 2 == 0] {
            let (rows, ns, allocs, bytes) = measure(|| run(&mut db, server));
            assert_eq!(rows, expected);
            eprintln!("server_order={server} rows={} time_ns={ns} allocation_calls={allocs} requested_bytes={bytes}", rows.len());
        }
    }
}

#[test]
#[ignore = "manual release comparison, synthetic data and real WAL decisions"]
fn named_decimal_catalog_vs_v2_scan() {
    use kleio::core::indexing::decimal_key::DecimalIndexComparison as C;
    let dir = tempfile::tempdir().unwrap();
    let low = Decimal::parse_literal("9999999999999999.9998").unwrap();
    let high = Decimal::parse_literal("9999999999999999.9999").unwrap();
    let threshold = Decimal::parse_literal("9999999999999999.99985").unwrap();
    let expected: Vec<_> = (0_i64..256).filter(|id| id % 32 == 0).collect();
    let report = |name: &str, ns: u128, allocs: usize, bytes: usize| {
        eprintln!("catalog_metric={name} rows=256 ns={ns} allocation_calls={allocs} requested_bytes={bytes}");
    };
    for pair in 0..5 {
        let mut v2 =
            Connection::open_decimal_transactional(dir.path().join(format!("v2{pair}"))).unwrap();
        let mut v3 =
            Connection::open_indexed_decimal_transactional(dir.path().join(format!("v3{pair}")))
                .unwrap();
        for db in [&mut v2, &mut v3] {
            db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))")
                .unwrap();
            db.begin_transaction().unwrap();
            for id in 0_i64..256 {
                db.execute_with_params(
                    "INSERT INTO samples VALUES (?,?)",
                    &[Value::Integer(id), Value::Decimal(if id % 32 == 0 { high } else { low })],
                )
                .unwrap();
            }
            db.commit().unwrap();
        }
        let (result, ns, allocs, bytes) =
            measure(|| v3.create_named_decimal_index("AmountIndex", "samples", "amount", false));
        result.unwrap();
        report("create_named", ns, allocs, bytes);
        let scan = |db: &mut Connection| {
            let mut ids: Vec<_> = db
                .query_all("SELECT id FROM samples WHERE amount > 9999999999999999.99985")
                .unwrap()
                .into_iter()
                .map(|row| {
                    let Value::Integer(id) = row.values[0] else { panic!("expected integer") };
                    id
                })
                .collect();
            ids.sort_unstable();
            ids
        };
        let lookup = |db: &Connection| {
            db.with_named_decimal_index("AmountIndex", |index| index.lookup(C::Gt, Some(threshold)))
                .unwrap()
        };
        assert_eq!(scan(&mut v2), expected);
        assert_eq!(lookup(&v3), expected);
        for named in [pair % 2 == 0, pair % 2 != 0] {
            let (rows, ns, allocs, bytes) =
                if named { measure(|| lookup(&v3)) } else { measure(|| scan(&mut v2)) };
            assert_eq!(rows, expected);
            report(if named { "v3_lookup" } else { "v2_scan" }, ns, allocs, bytes);
        }
        for named in [pair % 2 == 0, pair % 2 != 0] {
            let db = if named { &mut v3 } else { &mut v2 };
            db.begin_transaction().unwrap();
            let (r, ns, allocs, bytes) = measure(|| {
                db.execute_with_params(
                    "UPDATE samples SET amount=? WHERE id=1",
                    &[Value::Decimal(high)],
                )
            });
            r.unwrap();
            report(if named { "v3_update" } else { "v2_update" }, ns, allocs, bytes);
            let (r, ns, allocs, bytes) = measure(|| db.commit());
            r.unwrap();
            report(if named { "v3_commit" } else { "v2_commit" }, ns, allocs, bytes);
        }
        let mut updated = expected.clone();
        updated.push(1);
        updated.sort_unstable();
        assert_eq!(scan(&mut v2), updated);
        assert_eq!(lookup(&v3), updated);
    }
}

#[test]
#[ignore = "manual release measurement of SQL versus direct named index DDL"]
fn sql_and_api_named_index_ddl_cost() {
    let dir = tempfile::tempdir().unwrap();
    let mut db =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.begin_transaction().unwrap();
    for id in 0_i64..256 {
        db.execute_with_params(
            "INSERT INTO samples VALUES (?,?)",
            &[Value::Integer(id), Value::Decimal(Decimal::parse_literal("1.0000").unwrap())],
        )
        .unwrap();
    }
    db.commit().unwrap();
    for pair in 0..5 {
        for sql in [pair % 2 == 0, pair % 2 != 0] {
            let (result, ns, allocs, bytes) = measure(|| {
                if sql {
                    db.execute("CREATE INDEX AmountIndex ON samples (amount)").map(|_| ())
                } else {
                    db.create_named_decimal_index("AmountIndex", "samples", "amount", false)
                }
            });
            result.unwrap();
            assert_eq!(
                db.with_named_decimal_index("AmountIndex", |index| Ok(index.indexed_rows()))
                    .unwrap(),
                256
            );
            eprintln!("ddl_create sql={sql} rows=256 ns={ns} allocation_calls={allocs} requested_bytes={bytes}");
            let (result, ns, allocs, bytes) = measure(|| {
                if sql {
                    db.execute("DROP INDEX AmountIndex").map(|_| ())
                } else {
                    db.drop_named_decimal_index("AmountIndex")
                }
            });
            result.unwrap();
            assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
            eprintln!("ddl_drop sql={sql} rows=256 ns={ns} allocation_calls={allocs} requested_bytes={bytes}");
        }
    }
    drop(db);
    let db = Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
}

#[test]
#[ignore = "manual paired release measurement of indexed and scan SQL rows"]
fn named_sql_indexed_select_vs_scan() {
    let dir = tempfile::tempdir().unwrap();
    let mut scan = Connection::open_decimal_transactional(dir.path().join("scan")).unwrap();
    let mut indexed =
        Connection::open_indexed_decimal_transactional(dir.path().join("indexed")).unwrap();
    let low = Decimal::parse_literal("9999999999999999.9998").unwrap();
    let high = Decimal::parse_literal("9999999999999999.9999").unwrap();
    for db in [&mut scan, &mut indexed] {
        db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4),memo TEXT)")
            .unwrap();
        db.begin_transaction().unwrap();
        for id in 0_i64..1024 {
            let amount = if id % 64 == 1 {
                Value::Null
            } else if id % 32 == 0 {
                Value::Decimal(high)
            } else {
                Value::Decimal(low)
            };
            db.execute_with_params(
                "INSERT INTO samples VALUES (?,?,?)",
                &[Value::Integer(id), amount, Value::Text(format!("memo-{id}"))],
            )
            .unwrap();
        }
        db.commit().unwrap();
    }
    indexed.execute("CREATE INDEX AmountIndex ON samples (amount)").unwrap();
    let check = |rows: &[kleio::Row], mode: &str| {
        let expected: Vec<_> = match mode {
            "selective" => (0_i64..1024).filter(|id| id % 32 == 0).collect(),
            "null" => (0_i64..1024).filter(|id| id % 64 == 1).collect(),
            "broad" => (0_i64..1024)
                .filter(|id| id % 64 != 1 && id % 32 != 0)
                .chain((0_i64..1024).filter(|id| id % 32 == 0))
                .collect(),
            _ => unreachable!(),
        };
        assert_eq!(rows.len(), expected.len());
        for (row, id) in rows.iter().zip(expected) {
            assert_eq!(row.values[0], Value::Integer(id));
            let expected = if id % 64 == 1 {
                None
            } else if id % 32 == 0 {
                Some(high)
            } else {
                Some(low)
            };
            match (&row.values[1], expected) {
                (Value::Decimal(actual), Some(expected)) => assert_eq!(
                    (actual.coefficient(), actual.scale()),
                    (expected.coefficient(), expected.scale())
                ),
                (Value::Null, None) => {}
                _ => panic!("unexpected measured cell"),
            }
            assert_eq!(row.values[2], Value::Text(format!("memo-{id}")));
        }
    };
    for (mode, predicate) in [
        ("selective", "amount > 9999999999999999.99985"),
        ("null", "amount IS NULL"),
        ("broad", "amount >= 9999999999999999.9998"),
    ] {
        let sql = format!(
            "SELECT id,amount,memo FROM samples WHERE {predicate} ORDER BY amount ASC,id ASC"
        );
        let run = |db: &mut Connection| db.query_all(&sql).unwrap();
        check(&run(&mut scan), mode);
        check(&run(&mut indexed), mode);
        for pair in 0..5 {
            for use_index in [pair % 2 == 0, pair % 2 != 0] {
                let (rows, ns, allocs, bytes) = if use_index {
                    measure(|| run(&mut indexed))
                } else {
                    measure(|| run(&mut scan))
                };
                check(&rows, mode);
                eprintln!("sql_read mode={mode} indexed={use_index} rows={} ns={ns} allocation_calls={allocs} requested_bytes={bytes}",rows.len());
            }
        }
    }
}

#[test]
#[ignore = "manual same-runner selectivity curve, exact synthetic ordered rows"]
fn named_sql_selectivity_curve() {
    let dir = tempfile::tempdir().unwrap();
    let mut scan = Connection::open_decimal_transactional(dir.path().join("scan")).unwrap();
    let mut indexed =
        Connection::open_indexed_decimal_transactional(dir.path().join("indexed")).unwrap();
    for db in [&mut scan, &mut indexed] {
        db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4),memo TEXT)")
            .unwrap();
        db.begin_transaction().unwrap();
        for id in 0_i64..1024 {
            let amount = if id % 64 == 1 {
                Value::Null
            } else {
                Value::Decimal(Decimal::from_coefficient(i128::from(id) * 10_000, 4).unwrap())
            };
            db.execute_with_params(
                "INSERT INTO samples VALUES (?,?,?)",
                &[Value::Integer(id), amount, Value::Text(format!("memo-{id}"))],
            )
            .unwrap();
        }
        db.commit().unwrap();
    }
    indexed.execute("CREATE INDEX AmountIndex ON samples (amount)").unwrap();
    for threshold in [32_i64, 128, 256, 512, 768, 896, 1024] {
        let sql=format!("SELECT id,amount,memo FROM samples WHERE amount < {threshold} ORDER BY amount ASC,id ASC");
        let expected: Vec<_> = (0..threshold).filter(|id| id % 64 != 1).collect();
        let check = |rows: &[kleio::Row]| {
            assert_eq!(rows.len(), expected.len());
            for (row, &id) in rows.iter().zip(&expected) {
                assert_eq!(row.values[0], Value::Integer(id));
                let Value::Decimal(amount) = row.values[1] else { panic!("expected decimal") };
                assert_eq!((amount.coefficient(), amount.scale()), (i128::from(id) * 10_000, 4));
                assert_eq!(row.values[2], Value::Text(format!("memo-{id}")));
            }
        };
        let run = |db: &mut Connection| db.query_all(&sql).unwrap();
        check(&run(&mut scan));
        check(&run(&mut indexed));
        for pair in 0..5 {
            for with_catalog in [pair % 2 == 0, pair % 2 != 0] {
                let (rows, ns, allocs, bytes) = if with_catalog {
                    measure(|| run(&mut indexed))
                } else {
                    measure(|| run(&mut scan))
                };
                check(&rows);
                eprintln!("selectivity threshold={threshold} catalog={with_catalog} rows={} ns={ns} allocation_calls={allocs} requested_bytes={bytes}",rows.len());
            }
        }
    }
}

#[test]
#[ignore = "manual same-runner release mutation benchmark, synthetic leased v3"]
fn named_sql_indexed_mutation_vs_scan() {
    use kleio::QueryResult;
    let dir = tempfile::tempdir().unwrap();
    let mut db =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    let amount =
        |id: i64| Value::Decimal(Decimal::from_coefficient(i128::from(id) * 10_000, 4).unwrap());
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4),memo TEXT)")
        .unwrap();
    db.begin_transaction().unwrap();
    for id in 0_i64..256 {
        db.execute_with_params(
            "INSERT INTO samples VALUES (?,?,?)",
            &[Value::Integer(id), amount(id), Value::Text("seed".into())],
        )
        .unwrap();
    }
    db.commit().unwrap();
    db.execute("CREATE INDEX AmountIndex ON samples (amount)").unwrap();
    for threshold in [8_i64, 128, 192, 224] {
        let query = format!("UPDATE samples SET memo='changed' WHERE amount<{threshold}");
        let reset = format!("UPDATE samples SET memo='seed' WHERE amount<{threshold}");
        let expected = (0..threshold).collect::<Vec<_>>();
        for _ in 0..4 {
            let (result, ns, allocs, bytes) = measure(|| db.execute(&query).unwrap());
            assert_eq!(result, QueryResult::RowsAffected(threshold as u64));
            let rows = db.query_all("SELECT id,amount,memo FROM samples").unwrap();
            let mut changed = Vec::new();
            for row in rows {
                let id = match row.values[0] {
                    Value::Integer(id) => id,
                    _ => unreachable!(),
                };
                assert_eq!(row.values[1], amount(id));
                if row.values[2] == Value::Text("changed".into()) {
                    changed.push(id);
                } else {
                    assert_eq!(row.values[2], Value::Text("seed".into()));
                }
            }
            changed.sort_unstable();
            assert_eq!(changed, expected);
            eprintln!("mutation mode=update{threshold} rows={threshold} ns={ns} allocation_calls={allocs} requested_bytes={bytes}");
            assert_eq!(db.execute(&reset).unwrap(), QueryResult::RowsAffected(threshold as u64));
        }
    }
    for _ in 0..4 {
        let (result, ns, allocs, bytes) =
            measure(|| db.execute("DELETE FROM samples WHERE amount<8").unwrap());
        assert_eq!(result, QueryResult::RowsAffected(8));
        assert!(db.query_all("SELECT id FROM samples WHERE amount<8").unwrap().is_empty());
        assert_eq!(db.query_all("SELECT id FROM samples").unwrap().len(), 248);
        eprintln!("mutation mode=delete8 rows=8 ns={ns} allocation_calls={allocs} requested_bytes={bytes}");
        db.begin_transaction().unwrap();
        for id in 0_i64..8 {
            db.execute_with_params(
                "INSERT INTO samples VALUES (?,?,?)",
                &[Value::Integer(id), amount(id), Value::Text("seed".into())],
            )
            .unwrap();
        }
        db.commit().unwrap();
    }
    drop(db);
    let mut db =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    assert_eq!(db.query_all("SELECT id FROM samples").unwrap().len(), 256);
}

#[test]
#[ignore = "manual bounded observer allocation and latency receipt"]
fn committed_snapshot_receipt_and_observer_cost() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let mut db = Connection::open_indexed_decimal_transactional(&path).unwrap();
    let key = [0x73; 32]; // synthetic benchmark only
    db.execute("CREATE TABLE Ledger (id INTEGER PRIMARY KEY,amount DECIMAL(20,4),memo TEXT)")
        .unwrap();
    db.begin_transaction().unwrap();
    for id in 0_i64..256 {
        let amount = Decimal::from_coefficient(i128::from(id) * 10_000, 4).unwrap();
        db.execute_with_params(
            "INSERT INTO Ledger VALUES (?,?,?)",
            &[Value::Integer(id), Value::Decimal(amount), Value::Text("x".repeat(256))],
        )
        .unwrap();
    }
    db.commit().unwrap();
    db.execute("CREATE INDEX AmountIndex ON Ledger (amount)").unwrap();
    db.execute("UPDATE Ledger SET memo='updated' WHERE amount<32").unwrap();
    db.begin_transaction().unwrap();
    db.execute("DELETE FROM Ledger WHERE amount<16").unwrap();
    let wal = std::fs::metadata(path.join("rows.db.wal")).unwrap().len();
    for _ in 0..5 {
        let (receipt, ns, allocs, bytes) = measure(|| db.committed_snapshot_receipt(&key).unwrap());
        eprintln!("snapshot stage=issue wal_bytes={wal} receipt_bytes={} ns={ns} allocation_calls={allocs} requested_bytes={bytes}",receipt.len());
        let (snapshot, ns, allocs, bytes) =
            measure(|| kleio::CommittedSnapshot::open(&path, &receipt, &key).unwrap());
        let rows = &snapshot.table("Ledger").unwrap().rows;
        assert_eq!(rows.len(), 256);
        for (id, row) in (0_i64..256).zip(rows) {
            assert_eq!(row.values[0], Value::Integer(id));
            let Value::Decimal(amount) = row.values[1] else { panic!("expected Decimal") };
            assert_eq!((amount.coefficient(), amount.scale()), (i128::from(id) * 10_000, 4));
            assert_eq!(
                row.values[2],
                Value::Text(if id < 32 { "updated".into() } else { "x".repeat(256) })
            );
        }
        eprintln!("snapshot stage=observe wal_bytes={wal} rows=256 ns={ns} allocation_calls={allocs} requested_bytes={bytes}");
    }
    db.rollback().unwrap();
}
