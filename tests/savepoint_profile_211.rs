//! Native release characterization. Keep counting allocators out of the latency binary.
#![cfg(not(target_arch = "wasm32"))]
use kleio::core::common::traits::DataSerializer;
use kleio::core::storage::engine::wal::{WalEntry, WalWriter};
use kleio::{Connection, Value};
use std::hint::black_box;
use std::io::Write;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex, RwLock,
};
use std::time::{Duration, Instant};

fn median(times: &mut [u128]) -> u128 {
    let mid = times.len() / 2;
    *times.select_nth_unstable(mid).1
}

fn stage(mut f: impl FnMut()) -> u128 {
    let mut rounds = [0; 11];
    for t in &mut rounds {
        let start = Instant::now();
        for _ in 0..2048 {
            f();
        }
        *t = start.elapsed().as_nanos() / 2048;
    }
    median(&mut rounds[1..])
}

// Independent microbenchmarks. Timings are not additive. In particular, these
// uncontended locks do not measure application-level contention or reader waits.
fn stages() {
    let dir = tempfile::tempdir().unwrap();
    let lsn = AtomicU64::new(0);
    let store = RwLock::new(());
    let handle = Mutex::new(());
    let locks = stage(|| {
        black_box(lsn.fetch_add(1, Ordering::SeqCst));
        let _store = store.write().unwrap();
        let _handle = handle.lock().unwrap();
    });
    let mut entry =
        WalEntry::Put { lsn: 0, transaction_id: 1, key: vec![2; 15], value: vec![3; 48] };
    let mut frame = Vec::with_capacity(100);
    let encode = stage(|| {
        frame.clear();
        WalEntry::serialize(black_box(&entry), &mut frame).unwrap();
        black_box(&frame);
    });
    assert_eq!(frame.len(), 100);
    let mut raw =
        std::fs::OpenOptions::new().create(true).append(true).open(dir.path().join("raw")).unwrap();
    let append = stage(|| raw.write_all(black_box(&frame)).unwrap());
    let writer = WalWriter::new(&dir.path().join("rows.db"));
    let wal = stage(|| {
        if let WalEntry::Put { ref mut lsn, .. } = entry {
            *lsn += 1;
        }
        writer.log_entry(black_box(&entry)).unwrap();
    });
    eprintln!("stages locks_ns={locks} encode_ns={encode} append_ns={append} wal_ns={wal}");
}

fn window(delta: usize, duration: Duration) {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE cost (id INTEGER PRIMARY KEY, v INTEGER)").unwrap();
    db.execute("INSERT INTO cost VALUES (1,0)").unwrap();
    let mut create = Vec::new();
    let mut undo = Vec::new();
    let mut start = Instant::now();
    for n in 0_usize.. {
        // Keep transaction history bounded, including in the empty case.
        if n % 16 == 0 {
            db.begin_transaction().unwrap();
        }
        let then = Instant::now();
        db.execute("SAVEPOINT measure").unwrap();
        let marker = then.elapsed().as_nanos();
        for _ in 0..delta {
            db.execute("UPDATE cost SET v=1 WHERE id=1").unwrap();
        }
        let then = Instant::now();
        db.execute("ROLLBACK TO measure").unwrap();
        let elapsed = then.elapsed().as_nanos();
        db.execute("RELEASE measure").unwrap();
        let row = db.query_first("SELECT v FROM cost WHERE id=1").unwrap().unwrap();
        assert_eq!(row.values, [Value::Integer(0)]);
        if n >= 2 {
            create.push(marker);
            undo.push(elapsed);
        }
        let done = n >= 2 && start.elapsed() >= duration;
        if n % 16 == 15 || done {
            db.rollback().unwrap();
        }
        if n == 1 {
            start = Instant::now();
        }
        if done {
            break;
        }
    }
    let ns = start.elapsed().as_nanos();
    assert!(undo.len() >= 3, "insufficient samples for delta {delta}");
    eprintln!(
        "window delta={delta} samples={} elapsed_ns={ns} create_ns={} undo_ns={}",
        undo.len(),
        median(&mut create),
        median(&mut undo)
    );
}

#[test]
#[ignore = "run in paired release comparison"]
fn rollback_profile() {
    stages();
    let mut deltas = [0, 1, 64, 256, 512];
    if std::env::var_os("KLEIO_REVERSE").is_some() {
        deltas.reverse();
    }
    for delta in deltas {
        window(delta, Duration::from_millis(500));
    }
}
