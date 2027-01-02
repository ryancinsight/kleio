#![cfg(not(target_arch = "wasm32"))]

#[path = "support/thread_alloc.rs"]
mod thread_alloc;

use kleio::core::{
    common::OxidbError,
    connection::{
        pool::{ConnectionPool, PoolableConnection},
        ConnectionFactory, CreationRequest, PoolConfig,
    },
};
use std::{
    hint::black_box,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Instant,
};
use uuid::Uuid;

struct Connection {
    id: Uuid,
    used: Instant,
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

struct Factory(Arc<AtomicUsize>);

impl ConnectionFactory for Factory {
    type Connection = Connection;

    fn create_connection(&self, _request: CreationRequest<'_>) -> Result<Connection, OxidbError> {
        let id = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Connection { id: Uuid::from_u128(id as u128), used: Instant::now() })
    }
}

#[test]
fn cold_factory_grant_and_warm_checkout_have_no_calling_thread_allocations() {
    let calls = Arc::new(AtomicUsize::new(0));
    let pool = ConnectionPool::new(
        PoolConfig { min_connections: 0, max_connections: 1, ..PoolConfig::default() },
        Factory(calls.clone()),
    )
    .unwrap();
    // Initialize the platform mutex without populating the ready queue.
    // On macOS its first lock can allocate independently of the factory.
    let (empty, initial_metadata) = thread_alloc::measure(|| pool.stats().unwrap());
    assert_eq!(empty.total, 0);
    println!("initial metadata lock: {initial_metadata:?}");
    // Measure factory/grant with initialized metadata; the first return may
    // grow the ready queue and is deliberately outside this budget.
    let (first, cold) = thread_alloc::measure(|| black_box(pool.get_connection().unwrap()));
    assert_eq!(cold, (0, 0));
    let id = first.as_ref().unwrap().connection_id();
    drop(first);
    let (reused, warm) = thread_alloc::measure(|| {
        let mut reused = 0;
        for _ in 0..4096 {
            let connection = black_box(pool.get_connection().unwrap());
            reused += usize::from(connection.as_ref().unwrap().connection_id() == id);
            drop(connection);
        }
        reused
    });
    assert_eq!(reused, 4096);
    assert_eq!(warm, (0, 0));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    let stats = pool.stats().unwrap();
    assert_eq!((stats.available, stats.in_use, stats.total), (1, 0, 1));
}
