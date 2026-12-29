//! Calling-thread heap layout sizes, measured separately from elapsed time.
//! Peak is the maximum increase over the starting live bytes. Net can be
//! negative when replay drops keys allocated before the measured call.
#![cfg(not(target_arch = "wasm32"))]
use kleio::core::storage::engine::wal::{WalEntry, WalWriter};
use kleio::Connection;
use mnemosyne::counting::{measure_attempts, AttemptAllocator};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

#[derive(Clone, Copy, Default, Debug)]
struct Live {
    net: i64,
    peak: i64,
}
thread_local! {
    static LIVE: Cell<Option<Live>> = const { Cell::new(None) };
}
fn resized(old: usize, new: usize) {
    let _ = LIVE.try_with(|slot| {
        if let Some(mut s) = slot.get() {
            s.net = s.net.wrapping_sub(old as i64).wrapping_add(new as i64);
            s.peak = s.peak.max(s.net);
            slot.set(Some(s));
        }
    });
}
struct Meter;
// SAFETY: forward each original pointer, layout and size unmodified. The
// counters use only const-initialized, destructor-free TLS and never allocate.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            resized(0, l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            resized(0, l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        resized(l.size(), 0);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let out = unsafe { System.realloc(p, l, n) };
        if !out.is_null() {
            resized(l.size(), n);
        }
        out
    }
}
#[global_allocator]
static ALLOC: AttemptAllocator<Meter> = AttemptAllocator::new(Meter);

fn measure(f: impl FnOnce()) -> (usize, usize, i64, i64) {
    assert!(LIVE.replace(Some(Live::default())).is_none());
    let (_, requests) = measure_attempts(f);
    let s = LIVE.take().unwrap();
    let r = requests.unwrap();
    (r.operations(), r.requested_bytes, s.peak, s.net)
}

#[test]
fn measured_lifetimes() {
    let mut held = None;
    let m = measure(|| {
        held = Some(std::hint::black_box(vec![1u8; 128]));
        drop(std::hint::black_box(vec![2u8; 256]));
    });
    assert_eq!(m, (2, 384, 384, 128));
    assert_eq!(measure(|| drop(held)), (0, 0, 0, -128));
}

#[test]
fn savepoint_heap() {
    for delta in [0, 1, 64, 256, 512] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
        db.execute("CREATE TABLE cost (id INTEGER PRIMARY KEY, v INTEGER)").unwrap();
        db.execute("INSERT INTO cost VALUES (1,0)").unwrap();
        db.begin_transaction().unwrap();
        db.execute("SAVEPOINT warm").unwrap();
        db.execute("RELEASE warm").unwrap();
        let marker = measure(|| {
            db.execute("SAVEPOINT measure").unwrap();
        });
        // The comparison runs this same probe against the pre-inline control.
        // The candidate-only test in savepoint_cost_205 requires zero requests.
        assert!(matches!(marker, (0, 0, 0, 0) | (1, 7, 7, 7)));
        let (calls, bytes, peak, net) = marker;
        eprintln!("marker delta={delta} calls={calls} bytes={bytes} peak={peak} net={net}");
        for _ in 0..delta {
            db.execute("UPDATE cost SET v=1 WHERE id=1").unwrap();
        }
        let (calls, bytes, peak, net) = measure(|| {
            db.execute("ROLLBACK TO measure").unwrap();
        });
        eprintln!("heap delta={delta} calls={calls} bytes={bytes} peak={peak} net={net}");
        assert!(peak >= 0 && net <= peak && peak as usize <= bytes);
        db.execute("RELEASE measure").unwrap();
        db.rollback().unwrap();
    }
}

#[test]
fn wal_heap() {
    let dir = tempfile::tempdir().unwrap();
    let writer = WalWriter::new(&dir.path().join("warm.db"));
    for (i, size) in [0, 48, 65536].into_iter().enumerate() {
        let mut e = WalEntry::Put {
            lsn: 2 * i as u64,
            transaction_id: 1,
            key: vec![2; 15],
            value: vec![3; size],
        };
        writer.log_entry(&e).unwrap();
        if let WalEntry::Put { lsn, .. } = &mut e {
            *lsn += 1;
        }
        let (calls, bytes, peak, net) = measure(|| writer.log_entry(&e).unwrap());
        eprintln!("frame size={size} calls={calls} bytes={bytes} peak={peak} net={net}");
        assert_eq!(net, 0);
    }
}
