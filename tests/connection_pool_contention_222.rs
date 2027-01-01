#![cfg(not(target_arch = "wasm32"))]

#[path = "fixtures/pool222/candidate.rs"]
mod adapter;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

use kleio::core::{common::OxidbError, connection::pool::PoolableConnection};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Barrier,
    },
    thread,
    time::Instant,
};
use uuid::Uuid;

const WORKERS: usize = 4;
const PER_WORKER: usize = 4096;
const SAMPLES: usize = 8;

struct Connection {
    id: Uuid,
    used: Instant,
}
impl Connection {
    fn new(id: u128) -> Self {
        Self { id: Uuid::from_u128(id), used: Instant::now() }
    }
}
impl PoolableConnection for Connection {
    fn is_valid(&self) -> bool {
        true
    }
    fn reset(&mut self) -> Result<(), OxidbError> {
        Ok(())
    }
    fn connection_id(&self) -> Uuid {
        self.id
    }
    fn last_used(&self) -> Instant {
        self.used
    }
    fn mark_used(&mut self) {
        self.used = Instant::now();
    }
}

// Both roles use one identical workload. The optional rendezvous forces two
// leases to coexist during setup, leaving the other workers waiting for slots.
fn cycle(pool: &adapter::Pool, active: &AtomicUsize, rendezvous: Option<&Barrier>) {
    let lease = pool.get_connection().unwrap();
    let id = lease.as_ref().unwrap().connection_id().as_u128();
    assert!(id == 1 || id == 2, "unexpected lease identity");
    let bit = 1usize << (id - 1);
    assert_eq!(active.fetch_or(bit, Ordering::AcqRel) & bit, 0, "duplicate active lease");
    if let Some(pair) = rendezvous {
        pair.wait();
        assert_eq!(active.load(Ordering::Acquire) & bit, bit);
    }
    // Clear immediately before return; the next owner can acquire on publication.
    assert_eq!(active.fetch_and(!bit, Ordering::AcqRel) & bit, bit);
    drop(lease);
}

#[test]
#[ignore = "release-only paired measurement; explicit hosted qualification"]
fn warm_four_worker_two_slot_contention() {
    for sample in 0..SAMPLES {
        let pool = adapter::make();
        let active = AtomicUsize::new(0);
        let pair = Barrier::new(2);
        let ready = Barrier::new(WORKERS + 1);
        let start = Barrier::new(WORKERS + 1);
        let (ns, workers) = thread::scope(|scope| {
            let workers: Vec<_> = (0..WORKERS)
                .map(|_| {
                    scope.spawn(|| {
                        cycle(&pool, &active, Some(&pair));
                        // Warm thread-local accounting and the actual shared pool.
                        for _ in 0..64 {
                            cycle(&pool, &active, None);
                        }
                        ready.wait();
                        start.wait();
                        let (_, attempts) = thread_alloc::measure(|| {
                            for _ in 0..PER_WORKER {
                                cycle(&pool, &active, None);
                            }
                        });
                        attempts
                    })
                })
                .collect();
            ready.wait();
            let started = Instant::now();
            start.wait();
            let mut attempts = [(0usize, 0usize); WORKERS];
            for (index, worker) in workers.into_iter().enumerate() {
                attempts[index] = worker.join().unwrap();
            }
            (started.elapsed().as_nanos(), attempts)
        });
        let stats = pool.stats().unwrap();
        assert_eq!(
            (stats.available, stats.in_use, stats.total, stats.max_connections),
            (2, 0, 2, 2)
        );
        assert_eq!(active.load(Ordering::Acquire), 0);
        let allocations = workers.iter().try_fold(0usize, |n, (c, _)| n.checked_add(*c)).unwrap();
        let bytes = workers.iter().try_fold(0usize, |n, (_, b)| n.checked_add(*b)).unwrap();
        eprintln!(
            "pool222 sample={sample} workers={WORKERS} slots=2 ops={} ns={ns} calls={allocations} bytes={bytes} w0={}:{} w1={}:{} w2={}:{} w3={}:{}",
            WORKERS * PER_WORKER, workers[0].0, workers[0].1, workers[1].0, workers[1].1,
            workers[2].0, workers[2].1, workers[3].0, workers[3].1,
        );
    }
}
