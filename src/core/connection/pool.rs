//! Connection Pool Implementation
//!
//! This module provides a thread-safe connection pool for database connections,
//! following SOLID principles and implementing proper resource management.

use super::{ConnectionFactory, CreationCancellation, CreationRequest, PoolConfig};
use crate::core::common::{OxidbError, ResultExt};
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, Weak,
};
use std::thread;
use std::time::Instant;
use uuid::Uuid;

/// Trait for database connections that can be pooled
/// Follows SOLID's Interface Segregation Principle
pub trait PoolableConnection: Send + Sync {
    /// Check if the connection is still valid
    fn is_valid(&self) -> bool;

    /// Reset the connection to a clean state
    fn reset(&mut self) -> Result<(), OxidbError>;

    /// Get the connection's unique identifier
    fn connection_id(&self) -> Uuid;

    /// Get the time when this connection was last used
    fn last_used(&self) -> Instant;

    /// Mark the connection as used
    fn mark_used(&mut self);
}

/// A pooled connection wrapper
pub struct PooledConnection<T: PoolableConnection> {
    /// The actual connection
    connection: Option<T>,
    /// Reference to the pool inner state for returning the connection
    pool_inner: Weak<Mutex<PoolInner<T>>>,
    /// Reference to the condition variable for notifications
    connection_available: Weak<Condvar>,
}

impl<T: PoolableConnection> PooledConnection<T> {
    /// Create a new pooled connection
    const fn new(
        connection: T,
        pool_inner: Weak<Mutex<PoolInner<T>>>,
        connection_available: Weak<Condvar>,
    ) -> Self {
        Self { connection: Some(connection), pool_inner, connection_available }
    }

    /// Get a reference to the underlying connection
    pub const fn as_ref(&self) -> Option<&T> {
        self.connection.as_ref()
    }

    /// Get a mutable reference to the underlying connection
    pub fn as_mut(&mut self) -> Option<&mut T> {
        self.connection.as_mut()
    }
}

impl<T: PoolableConnection> Drop for PooledConnection<T> {
    fn drop(&mut self) {
        let Some(connection) = self.connection.take() else { return };
        let Some(pool_inner) = self.pool_inner.upgrade() else { return };

        // Keep the slot reserved while user code resets the connection outside the lock.
        let available = self.connection_available.upgrade();
        let returned = SlotReservation::new(&pool_inner, available.as_deref());
        // On failure or unwind, dispose of the connection before releasing its slot.
        let mut connection = connection;
        if matches!(reset_and_validate(&mut connection), Ok(true)) {
            // Drop cannot return an error. Poisoned metadata remains unusable;
            // failed publication disposes the connection outside the lock.
            let _ = returned.publish(connection);
        }
    }
}

fn closed_pool() -> OxidbError {
    OxidbError::Other("Connection pool is closed".into())
}

fn validate_and_mark<T: PoolableConnection>(connection: &mut T) -> bool {
    if !connection.is_valid() {
        return false;
    }
    connection.mark_used();
    true
}

fn reset_and_validate<T: PoolableConnection>(connection: &mut T) -> Result<bool, OxidbError> {
    connection.reset()?;
    Ok(validate_and_mark(connection))
}

// Reserve a slot until a candidate is disposed, returned ready, or transferred to checkout.
struct SlotReservation<'a, T: PoolableConnection> {
    inner: &'a Mutex<PoolInner<T>>,
    available: Option<&'a Condvar>,
    transferred: bool,
}

impl<'a, T: PoolableConnection> SlotReservation<'a, T> {
    const fn new(inner: &'a Mutex<PoolInner<T>>, available: Option<&'a Condvar>) -> Self {
        Self { inner, available, transferred: false }
    }
    fn transfer(mut self) {
        self.transferred = true;
    }

    // A success receipt is emitted only after the connection is enqueued.
    fn publish(mut self, candidate: T) -> Result<(), OxidbError> {
        // Dispose the candidate before releasing the reservation on lock error.
        let connection = candidate;
        let mut inner =
            self.inner.lock().with_static_context("Failed to publish pool connection")?;
        if inner.closed {
            return Err(closed_pool());
        }
        debug_assert!(inner.in_use > 0);
        inner.available.push_back(connection);
        inner.in_use -= 1;
        self.transferred = true;
        drop(inner);
        if let Some(available) = self.available {
            available.notify_one();
        }
        Ok(())
    }
}

impl<T: PoolableConnection> Drop for SlotReservation<'_, T> {
    fn drop(&mut self) {
        if self.transferred {
            return;
        }
        // Poisoned metadata is deliberately not made usable or modified.
        if let Ok(mut inner) = self.inner.lock() {
            debug_assert!(inner.in_use > 0);
            inner.in_use -= 1;
        }
        if let Some(available) = self.available {
            // Free capacity changes the predicate for every waiter.
            available.notify_all();
        }
    }
}

/// Internal pool state
struct PoolInner<T: PoolableConnection> {
    /// Available connections
    available: VecDeque<T>,
    /// Checked-out connections and candidates reserved for validation/reset/disposal
    in_use: usize,
    /// Pool configuration
    config: PoolConfig,
    /// Terminal logical state, protected with the queue and reservation counts.
    closed: bool,
}

impl<T: PoolableConnection> PoolInner<T> {
    const fn new(config: PoolConfig) -> Self {
        Self { available: VecDeque::new(), in_use: 0, config, closed: false }
    }

    fn total_connections(&self) -> usize {
        self.available.len().saturating_add(self.in_use)
    }

    fn reserve_capacity(&mut self) -> bool {
        if self.closed || self.total_connections() >= self.config.max_connections {
            return false;
        }
        self.in_use += 1;
        true
    }

    // Move a ready connection into an accounted reservation before unlocking.
    fn reserve_ready(&mut self) -> Option<T> {
        if self.closed {
            return None;
        }
        let connection = self.available.pop_front()?;
        self.in_use += 1;
        Some(connection)
    }
}

// Inspect one ready candidate at a time so unrelated checkouts can proceed.
fn cleanup_idle_connections<T: PoolableConnection>(
    inner: &Mutex<PoolInner<T>>,
    available: &Condvar,
) {
    let Ok(state) = inner.lock() else { return };
    let count = state.available.len();
    let max_idle = state.config.max_idle_time;
    drop(state);
    for _ in 0..count {
        let Ok(mut state) = inner.lock() else { return };
        let Some(candidate) = state.reserve_ready() else { break };
        let at_floor = state.total_connections() <= state.config.min_connections;
        drop(state);
        // Isolate caller panics so maintenance can continue with subsequent candidates.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let slot = SlotReservation::new(inner, Some(available));
            let connection = candidate;
            if (connection.last_used().elapsed() < max_idle || at_floor) && connection.is_valid() {
                let _ = slot.publish(connection);
            }
        }));
    }
}

// Share the factory with the existing maintenance thread using the same Arc
// that owns its shutdown signal. No separate factory allocation or worker.
struct FactoryControl<F> {
    factory: F,
    shutdown: AtomicBool,
}

fn replenish_minimum<F: ConnectionFactory>(
    inner: &Mutex<PoolInner<F::Connection>>,
    available: &Condvar,
    control: &FactoryControl<F>,
) -> Result<(), OxidbError> {
    let state = inner.lock().with_static_context("Failed to acquire pool lock")?;
    let deficit = state.config.min_connections.saturating_sub(state.total_connections());
    drop(state);
    // Bound attempts per maintenance pass even if connections concurrently fail.
    for _ in 0..deficit {
        if control.shutdown.load(Ordering::Acquire) {
            break;
        }
        let mut state = inner.lock().with_static_context("Failed to acquire pool lock")?;
        if state.total_connections() >= state.config.min_connections || !state.reserve_capacity() {
            break;
        }
        drop(state);
        let slot = SlotReservation::new(inner, Some(available));
        if control.shutdown.load(Ordering::Acquire) {
            break;
        }
        let mut connection = control
            .factory
            .create_connection(CreationRequest { shutdown: &control.shutdown, budget: None })?;
        if !validate_and_mark(&mut connection) {
            return Err(OxidbError::Other("Factory returned an invalid connection".into()));
        }
        if control.shutdown.load(Ordering::Acquire) {
            break;
        }
        slot.publish(connection)?;
    }
    Ok(())
}

/// A thread-safe connection pool
/// Follows SOLID's Single Responsibility Principle
pub struct ConnectionPool<F: ConnectionFactory> {
    /// Internal pool state
    inner: Arc<Mutex<PoolInner<F::Connection>>>,
    /// Statically dispatched factory and maintenance shutdown signal.
    control: Arc<FactoryControl<F>>,
    /// Condition variable for waiting on available connections
    connection_available: Arc<Condvar>,
    /// Handle to the cleanup thread
    cleanup_handle: Option<thread::JoinHandle<()>>,
}

mod checkout;

impl<F: ConnectionFactory> ConnectionPool<F> {
    /// Close the pool permanently, rejecting new and late grants/publications.
    /// Existing leases remain usable and are disposed instead of republished.
    /// Ready connections are disposed outside metadata; their destructors may
    /// execute synchronously. This does not wait for in-flight user callbacks.
    pub fn close(&self) -> Result<(), OxidbError> {
        let ready =
            self.inner.lock().with_static_context("Failed to close pool").map(|mut inner| {
                inner.closed = true;
                self.control.shutdown.store(true, Ordering::Release);
                std::mem::take(&mut inner.available)
            });
        // A poisoned mutex already fails closed. Still stop maintenance and
        // wake blocked callers, without trying to recover poisoned metadata.
        self.control.shutdown.store(true, Ordering::Release);
        self.connection_available.notify_all();
        if let Some(handle) = &self.cleanup_handle {
            handle.thread().unpark();
        }
        drop(ready?);
        Ok(())
    }
}

impl<F: ConnectionFactory> Drop for ConnectionPool<F> {
    fn drop(&mut self) {
        let _ = self.close();
        if let Some(handle) = self.cleanup_handle.take() {
            // A synchronous callback may ignore shutdown. Never indefinitely
            // join it from Drop; detached work owns only its reserved resources
            // and cannot republish into a closed pool.
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

/// Pool statistics
#[derive(Debug, Clone)]
pub struct PoolStats {
    /// Number of available connections
    pub available: usize,
    /// Checked-out connections and candidates reserved for validation/reset/disposal
    pub in_use: usize,
    /// Total number of connections
    pub total: usize,
    /// Maximum number of connections allowed
    pub max_connections: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    // Mock connection for testing
    struct MockConnection {
        id: Uuid,
        last_used: Instant,
        valid: AtomicBool,
        reset_count: AtomicUsize,
        on_reset: Option<Box<dyn FnOnce() + Send + Sync>>,
        reset_fails: bool,
        on_validate: Option<Box<dyn Fn() + Send + Sync>>,
        on_mark: Option<Box<dyn Fn() + Send + Sync>>,
        on_last_used: Option<Box<dyn Fn() + Send + Sync>>,
        on_drop: Option<Box<dyn FnOnce() + Send + Sync>>,
    }

    impl MockConnection {
        fn new() -> Self {
            Self {
                id: Uuid::new_v4(),
                last_used: Instant::now(),
                valid: AtomicBool::new(true),
                reset_count: AtomicUsize::new(0),
                on_reset: None,
                reset_fails: false,
                on_validate: None,
                on_mark: None,
                on_last_used: None,
                on_drop: None,
            }
        }

        #[allow(dead_code)]
        fn invalidate(&self) {
            self.valid.store(false, Ordering::SeqCst);
        }
    }

    impl PoolableConnection for MockConnection {
        fn is_valid(&self) -> bool {
            if let Some(callback) = &self.on_validate {
                callback();
            }
            self.valid.load(Ordering::SeqCst)
        }

        fn reset(&mut self) -> Result<(), OxidbError> {
            self.reset_count.fetch_add(1, Ordering::SeqCst);
            if let Some(callback) = self.on_reset.take() {
                callback();
            }
            if self.reset_fails {
                return Err(OxidbError::Other("synthetic reset failure".into()));
            }
            Ok(())
        }

        fn connection_id(&self) -> Uuid {
            self.id
        }

        fn last_used(&self) -> Instant {
            if let Some(callback) = &self.on_last_used {
                callback();
            }
            self.last_used
        }

        fn mark_used(&mut self) {
            if let Some(callback) = &self.on_mark {
                callback();
            }
            self.last_used = Instant::now();
        }
    }

    impl Drop for MockConnection {
        fn drop(&mut self) {
            if let Some(callback) = self.on_drop.take() {
                callback();
            }
        }
    }

    struct RejectFactory;

    impl ConnectionFactory for RejectFactory {
        type Connection = MockConnection;

        fn create_connection(
            &self,
            _request: CreationRequest<'_>,
        ) -> Result<MockConnection, OxidbError> {
            Err(OxidbError::Other("synthetic factory failure".into()))
        }
    }

    struct TestFactory<C>(C);

    impl<C> ConnectionFactory for TestFactory<C>
    where
        C: for<'a> Fn(CreationRequest<'a>) -> Result<MockConnection, OxidbError> + Send + Sync,
    {
        type Connection = MockConnection;

        fn create_connection(
            &self,
            request: CreationRequest<'_>,
        ) -> Result<MockConnection, OxidbError> {
            (self.0)(request)
        }
    }

    fn test_pool_without_cleanup() -> ConnectionPool<RejectFactory> {
        test_pool_capacity(1)
    }

    fn test_pool_capacity(max_connections: usize) -> ConnectionPool<RejectFactory> {
        ConnectionPool {
            inner: Arc::new(Mutex::new(PoolInner::new(PoolConfig {
                min_connections: 0,
                max_connections,
                ..PoolConfig::default()
            }))),
            control: Arc::new(FactoryControl {
                factory: RejectFactory,
                shutdown: AtomicBool::new(false),
            }),
            connection_available: Arc::new(Condvar::new()),
            cleanup_handle: None,
        }
    }

    // Model a connection that deteriorates or acquires a failing callback
    // after admission, so checkout/cleanup/return fault tests hit their intended
    // phase rather than being intercepted by manual-add validation.
    fn seed_ready(pool: &ConnectionPool<RejectFactory>, connection: MockConnection) {
        let mut state = pool.inner.lock().unwrap();
        assert!(state.total_connections() < state.config.max_connections);
        state.available.push_back(connection);
    }

    mod checkout;
    mod factory;
    mod returning;

    #[test]
    fn constructor_warms_minimum_and_checkout_reuses_the_initial_connections() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let factory = TestFactory(move |_: CreationRequest<'_>| {
            observed.fetch_add(1, Ordering::Relaxed);
            Ok(MockConnection::new())
        });
        let pool = ConnectionPool::new(
            PoolConfig { min_connections: 2, max_connections: 2, ..PoolConfig::default() },
            factory,
        )
        .unwrap();
        let stats = pool.stats().unwrap();
        assert_eq!((stats.available, stats.in_use, stats.total), (2, 0, 2));
        let first = pool.get_connection().unwrap();
        let second = pool.get_connection().unwrap();
        assert_ne!(first.as_ref().unwrap().id, second.as_ref().unwrap().id);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    #[allow(clippy::panic)]
    fn constructor_releases_partial_minimum_after_error_invalid_or_panic() {
        for phase in 0..3 {
            let calls = AtomicUsize::new(0);
            let disposed = Arc::new(AtomicUsize::new(0));
            let observed = disposed.clone();
            let factory = TestFactory(move |_: CreationRequest<'_>| {
                let index = calls.fetch_add(1, Ordering::Relaxed);
                if index == 1 {
                    match phase {
                        0 => {
                            return Err(OxidbError::Other("synthetic initialization error".into()))
                        }
                        1 => {}
                        _ => panic!("synthetic initialization panic"),
                    }
                }
                let mut connection = MockConnection::new();
                let counter = observed.clone();
                connection.on_drop = Some(Box::new(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                }));
                if index == 1 {
                    connection.invalidate();
                }
                Ok(connection)
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ConnectionPool::new(
                    PoolConfig { min_connections: 2, max_connections: 2, ..PoolConfig::default() },
                    factory,
                )
            }));
            if phase == 2 {
                assert!(result.is_err());
            } else {
                assert!(matches!(result, Ok(Err(_))));
            }
            assert_eq!(disposed.load(Ordering::Relaxed), if phase == 1 { 2 } else { 1 });
        }
    }

    #[test]
    fn cleanup_respects_live_minimum_and_replenishes_after_invalid_connection() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let factory = TestFactory(move |_: CreationRequest<'_>| {
            observed.fetch_add(1, Ordering::Relaxed);
            Ok(MockConnection::new())
        });
        let pool = ConnectionPool::new(
            PoolConfig {
                min_connections: 2,
                max_connections: 3,
                max_idle_time: Duration::from_secs(1),
                ..PoolConfig::default()
            },
            factory,
        )
        .unwrap();
        pool.add_connection(MockConnection::new()).unwrap();
        {
            let mut state = pool.inner.lock().unwrap();
            for connection in &mut state.available {
                connection.last_used -= Duration::from_secs(5);
            }
        }
        cleanup_idle_connections(&pool.inner, &pool.connection_available);
        assert_eq!(pool.stats().unwrap().total, 2);
        {
            let state = pool.inner.lock().unwrap();
            state.available.front().unwrap().invalidate();
        }
        cleanup_idle_connections(&pool.inner, &pool.connection_available);
        assert_eq!(pool.stats().unwrap().total, 1);
        replenish_minimum(&pool.inner, &pool.connection_available, &pool.control).unwrap();
        let stats = pool.stats().unwrap();
        assert_eq!((stats.available, stats.in_use, stats.total), (2, 0, 2));
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    #[allow(clippy::panic)]
    fn replenishment_retries_failure_invalid_and_panic_without_losing_capacity() {
        let calls = AtomicUsize::new(0);
        let factory = TestFactory(move |_: CreationRequest<'_>| {
            match calls.fetch_add(1, Ordering::Relaxed) {
                0 => Err(OxidbError::Other("synthetic maintenance creation failure".into())),
                1 => panic!("synthetic maintenance creation panic"),
                2 => {
                    let connection = MockConnection::new();
                    connection.invalidate();
                    Ok(connection)
                }
                _ => Ok(MockConnection::new()),
            }
        });
        let pool = ConnectionPool::new(
            PoolConfig { min_connections: 0, max_connections: 1, ..PoolConfig::default() },
            factory,
        )
        .unwrap();
        pool.inner.lock().unwrap().config.min_connections = 1;
        for panics in [false, true, false] {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                replenish_minimum(&pool.inner, &pool.connection_available, &pool.control)
            }));
            if panics {
                assert!(result.is_err());
            } else {
                assert!(matches!(result, Ok(Err(_))));
            }
            let stats = pool.stats().unwrap();
            assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
        }
        replenish_minimum(&pool.inner, &pool.connection_available, &pool.control).unwrap();
        assert_eq!(pool.stats().unwrap().available, 1);
    }

    #[test]
    fn maintenance_worker_replenishes_after_failed_return() {
        let (created_tx, created_rx) = std::sync::mpsc::channel();
        let calls = AtomicUsize::new(0);
        let factory = TestFactory(move |_: CreationRequest<'_>| {
            let connection = MockConnection::new();
            if calls.fetch_add(1, Ordering::Relaxed) > 0 {
                created_tx.send(connection.id).unwrap();
            }
            Ok(connection)
        });
        let pool = ConnectionPool::new(
            PoolConfig {
                min_connections: 1,
                max_connections: 1,
                cleanup_interval: Duration::from_millis(5),
                connection_timeout: Duration::from_secs(2),
                ..PoolConfig::default()
            },
            factory,
        )
        .unwrap();
        let first = pool.get_connection().unwrap();
        let old_id = first.as_ref().unwrap().id;
        first.as_ref().unwrap().invalidate();
        drop(first);
        let replacement_id = created_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let replacement = pool.get_connection().unwrap();
        assert_ne!(replacement_id, old_id);
        assert_eq!(replacement.as_ref().unwrap().id, replacement_id);
        assert_eq!(pool.stats().unwrap().total, 1);
    }

    #[test]
    fn close_drains_ready_outside_lock_disposes_leases_and_is_idempotent() {
        let pool = test_pool_capacity(2);
        let drops = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let weak = Arc::downgrade(&pool.inner);
            let observed = drops.clone();
            let mut connection = MockConnection::new();
            connection.on_drop = Some(Box::new(move || {
                let owner = weak.upgrade().unwrap();
                let state = owner.try_lock().expect("close disposal must not hold metadata");
                assert!(state.closed);
                assert!(state.available.is_empty());
                observed.fetch_add(1, Ordering::Relaxed);
            }));
            pool.add_connection(connection).unwrap();
        }
        let checked = pool.get_connection().unwrap();
        pool.close().unwrap();
        pool.close().unwrap();
        assert!(
            matches!(pool.get_connection(), Err(OxidbError::Other(message)) if message == "Connection pool is closed")
        );
        assert!(
            matches!(pool.add_connection(MockConnection::new()), Err(OxidbError::Other(message)) if message == "Connection pool is closed")
        );
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        let state = pool.stats().unwrap();
        assert_eq!((state.available, state.in_use, state.total), (0, 1, 1));
        assert!(checked.as_ref().unwrap().is_valid());
        drop(checked);
        assert_eq!(drops.load(Ordering::Relaxed), 2);
        assert_eq!(pool.stats().unwrap().total, 0);
    }

    #[test]
    fn close_notifies_waiting_observers_and_public_checkout_rejects() {
        let pool = test_pool_without_cleanup();
        pool.add_connection(MockConnection::new()).unwrap();
        let checked = pool.get_connection().unwrap();
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            let observer = scope.spawn(|| {
                let state = pool.inner.lock().unwrap();
                assert_eq!(state.in_use, 1);
                waiting_tx.send(()).unwrap();
                let (state, timeout) = pool.connection_available.wait_timeout_while(
                    state, Duration::from_secs(5), |state| !state.closed
                ).unwrap();
                assert!(!timeout.timed_out());
                assert!(state.closed);
                drop(state);
                assert!(matches!(pool.get_connection(), Err(OxidbError::Other(message)) if message == "Connection pool is closed"));
            });
            waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            // Reacquisition establishes that the observer released the guard to wait.
            drop(pool.inner.lock().unwrap());
            pool.close().unwrap();
            observer.join().unwrap();
        });
        drop(checked);
        assert_eq!(pool.stats().unwrap().total, 0);
    }

    #[test]
    fn close_during_foreground_creation_prevents_late_grant_and_publication() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = Mutex::new(release_rx);
        let drops = Arc::new(AtomicUsize::new(0));
        let observed = drops.clone();
        let factory = TestFactory(move |_: CreationRequest<'_>| {
            entered_tx.send(()).unwrap();
            release.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
            let mut connection = MockConnection::new();
            let counter = observed.clone();
            connection.on_drop = Some(Box::new(move || {
                counter.fetch_add(1, Ordering::Relaxed);
            }));
            Ok(connection)
        });
        let pool = ConnectionPool::new(
            PoolConfig { min_connections: 0, max_connections: 1, ..PoolConfig::default() },
            factory,
        )
        .unwrap();
        thread::scope(|scope| {
            let creating = scope.spawn(|| {
                matches!(pool.get_connection(), Err(OxidbError::Other(message)) if message == "Connection pool is closed")
            });
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            pool.close().unwrap();
            let reserved = pool.stats().unwrap();
            assert_eq!((reserved.available, reserved.in_use, reserved.total), (0, 1, 1));
            assert!(pool.get_connection().is_err());
            assert!(pool.add_connection(MockConnection::new()).is_err());
            release_tx.send(()).unwrap();
            assert!(creating.join().unwrap());
        });
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(pool.stats().unwrap().total, 0);
    }

    #[test]
    fn closing_during_maintenance_creation_does_not_join_blocked_callback() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (disposed_tx, disposed_rx) = std::sync::mpsc::channel();
        let release = Mutex::new(release_rx);
        let calls = AtomicUsize::new(0);
        let factory = TestFactory(move |_: CreationRequest<'_>| {
            let mut connection = MockConnection::new();
            if calls.fetch_add(1, Ordering::Relaxed) > 0 {
                entered_tx.send(()).unwrap();
                release.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                let disposed = disposed_tx.clone();
                connection.on_drop = Some(Box::new(move || disposed.send(()).unwrap()));
            }
            Ok(connection)
        });
        let pool = ConnectionPool::new(
            PoolConfig {
                min_connections: 1,
                max_connections: 1,
                cleanup_interval: Duration::from_millis(5),
                ..PoolConfig::default()
            },
            factory,
        )
        .unwrap();
        let first = pool.get_connection().unwrap();
        first.as_ref().unwrap().invalidate();
        drop(first);
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let metadata = pool.inner.clone();
        let available = pool.connection_available.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let ending = thread::spawn(move || {
            drop(pool);
            done_tx.send(()).unwrap();
        });
        let prompt = done_rx.recv_timeout(Duration::from_secs(1)).is_ok();
        // Always release the synthetic callback before asserting, even if Drop
        // regresses and waits for it.
        release_tx.send(()).unwrap();
        ending.join().unwrap();
        assert!(prompt, "Drop must not join a blocked factory");
        disposed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let state = metadata.lock().unwrap();
        let (state, timeout) = available
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.in_use != 0)
            .unwrap();
        assert!(!timeout.timed_out());
        assert!(state.closed);
        assert!(state.available.is_empty());
    }

    #[test]
    #[allow(clippy::panic)]
    fn checkout_rejects_grant_when_callback_poisons_metadata() {
        let pool = test_pool_without_cleanup();
        let weak = Arc::downgrade(&pool.inner);
        let mut connection = MockConnection::new();
        connection.on_mark = Some(Box::new(move || {
            let owner = weak.upgrade().unwrap();
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = owner.lock().unwrap();
                panic!("inject checkout metadata poison");
            }))
            .is_err());
        }));
        seed_ready(&pool, connection);
        assert!(
            matches!(pool.get_connection(), Err(OxidbError::Other(message)) if message == "Pool metadata lock is poisoned")
        );
        assert!(pool.stats().is_err());
    }

    #[test]
    fn cooperative_factory_observes_expired_checkout_budget() {
        let factory = TestFactory(|request: CreationRequest<'_>| {
            assert!(!request.shutdown_requested());
            assert!(request.remaining().is_some());
            let started = Instant::now();
            while !request.is_cancelled() && started.elapsed() < Duration::from_secs(3) {
                thread::park_timeout(Duration::from_millis(1));
            }
            assert!(request.is_cancelled(), "factory must observe logical checkout expiration");
            assert_eq!(request.remaining(), Some(Duration::ZERO));
            assert!(!request.shutdown_requested());
            Err(OxidbError::Other("factory cooperatively expired".into()))
        });
        let pool = ConnectionPool::new(
            PoolConfig {
                min_connections: 0,
                max_connections: 1,
                connection_timeout: Duration::from_millis(250),
                ..PoolConfig::default()
            },
            factory,
        )
        .unwrap();
        assert!(
            matches!(pool.get_connection(), Err(OxidbError::Other(message)) if message == "factory cooperatively expired")
        );
        assert_eq!(pool.stats().unwrap().total, 0);
    }

    #[test]
    fn maintenance_factory_observes_cooperative_closure_and_releases_reservation() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (cancelled_tx, cancelled_rx) = std::sync::mpsc::channel();
        let calls = AtomicUsize::new(0);
        let factory = TestFactory(move |request: CreationRequest<'_>| {
            assert_eq!(request.remaining(), None, "minimum creation has no caller budget");
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                assert!(!request.is_cancelled());
                return Ok(MockConnection::new());
            }
            entered_tx.send(()).unwrap();
            let started = Instant::now();
            while !request.is_cancelled() && started.elapsed() < Duration::from_secs(3) {
                thread::park_timeout(Duration::from_millis(1));
            }
            let cancelled = request.shutdown_requested() && request.is_cancelled();
            cancelled_tx.send(cancelled).unwrap();
            Err(OxidbError::Other("maintenance factory stopped".into()))
        });
        let pool = ConnectionPool::new(
            PoolConfig {
                min_connections: 1,
                max_connections: 1,
                cleanup_interval: Duration::from_millis(5),
                ..PoolConfig::default()
            },
            factory,
        )
        .unwrap();
        let first = pool.get_connection().unwrap();
        first.as_ref().unwrap().invalidate();
        drop(first);
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        pool.close().unwrap();
        assert!(cancelled_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        let state = pool.inner.lock().unwrap();
        let (state, timeout) = pool
            .connection_available
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.in_use != 0)
            .unwrap();
        assert!(!timeout.timed_out());
        assert!(state.closed);
        assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 0, 0));
    }

    #[test]
    fn test_pool_creation() {
        let config = PoolConfig { min_connections: 0, ..PoolConfig::default() };
        let pool: ConnectionPool<RejectFactory> =
            ConnectionPool::new(config, RejectFactory).unwrap();
        let stats = pool.stats().unwrap();

        assert_eq!(stats.available, 0);
        assert_eq!(stats.in_use, 0);
        assert_eq!(stats.total, 0);
    }

    #[test]
    fn manual_admission_keeps_capacity_reserved_and_publishes_only_after_reset() {
        let pool = test_pool_without_cleanup();
        pool.inner.lock().unwrap().config.connection_timeout = Duration::ZERO;
        let weak = Arc::downgrade(&pool.inner);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = Mutex::new(release_rx);
        let mut connection = MockConnection::new();
        connection.on_reset = Some(Box::new(move || {
            let owner = weak.upgrade().unwrap();
            let state = owner.try_lock().expect("manual reset must not own metadata");
            assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
            drop(state);
            entered_tx.send(()).unwrap();
            release.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        thread::scope(|scope| {
            let adding = scope.spawn(|| pool.add_connection(connection));
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let reserved = pool.stats().unwrap();
            let other_add = pool.add_connection(MockConnection::new()).is_err();
            let checkout = pool.get_connection().is_err();
            release_tx.send(()).unwrap();
            assert_eq!((reserved.available, reserved.in_use, reserved.total), (0, 1, 1));
            assert!(other_add && checkout);
            adding.join().unwrap().unwrap();
        });
        let checked = pool.get_connection().unwrap();
        assert_eq!(checked.as_ref().unwrap().reset_count.load(Ordering::Relaxed), 1);
        drop(checked);
        assert_eq!(pool.stats().unwrap().available, 1);
    }

    #[test]
    #[allow(clippy::panic)]
    fn failed_invalid_and_panicking_manual_admissions_leave_no_ready_entry() {
        for phase in 0..5 {
            let pool = test_pool_without_cleanup();
            let weak = Arc::downgrade(&pool.inner);
            let mut connection = MockConnection::new();
            let observed = Arc::new(AtomicBool::new(false));
            let after = observed.clone();
            connection.on_drop = Some(Box::new(move || {
                let owner = weak.upgrade().unwrap();
                let state = owner.try_lock().expect("manual disposal must not own metadata");
                assert_eq!(
                    (state.available.len(), state.in_use, state.total_connections()),
                    (0, 1, 1)
                );
                after.store(true, Ordering::Relaxed);
            }));
            match phase {
                0 => connection.reset_fails = true,
                1 => connection.invalidate(),
                2 => connection.on_reset = Some(Box::new(|| panic!("reset panic"))),
                3 => connection.on_validate = Some(Box::new(|| panic!("validation panic"))),
                _ => connection.on_mark = Some(Box::new(|| panic!("mark panic"))),
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pool.add_connection(connection)
            }));
            if phase < 2 {
                assert!(matches!(result, Ok(Err(_))));
            } else {
                assert!(result.is_err());
            }
            assert!(observed.load(Ordering::Relaxed));
            let stats = pool.stats().unwrap();
            assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
            pool.add_connection(MockConnection::new()).unwrap();
            drop(pool.get_connection().unwrap());
        }
    }

    #[test]
    #[allow(clippy::panic)]
    fn manual_admission_reports_failed_publication_on_poisoned_metadata() {
        let pool = test_pool_without_cleanup();
        let weak = Arc::downgrade(&pool.inner);
        let mut connection = MockConnection::new();
        let observed = Arc::new(AtomicBool::new(false));
        connection.on_mark = Some(Box::new(move || {
            let owner = weak.upgrade().unwrap();
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let state = owner.lock().unwrap();
                assert_eq!(
                    (state.available.len(), state.in_use, state.total_connections()),
                    (0, 1, 1)
                );
                panic!("inject metadata poison between validation and publication");
            }))
            .is_err());
        }));
        let weak = Arc::downgrade(&pool.inner);
        let dropped = observed.clone();
        connection.on_drop = Some(Box::new(move || {
            let owner = weak.upgrade().unwrap();
            match owner.try_lock() {
                Err(std::sync::TryLockError::Poisoned(error)) => {
                    assert!(error.into_inner().available.is_empty());
                }
                _ => panic!("candidate disposal must observe poisoned metadata outside the lock"),
            }
            dropped.store(true, Ordering::Relaxed);
        }));
        assert!(
            pool.add_connection(connection).is_err(),
            "publication failure must not report success"
        );
        assert!(observed.load(Ordering::Relaxed));
        assert!(pool.inner.is_poisoned());
        assert!(pool.stats().is_err());
    }

    #[test]
    fn test_add_connection() {
        let config = PoolConfig { min_connections: 0, ..PoolConfig::default() };
        let pool = ConnectionPool::new(config, RejectFactory).unwrap();
        let connection = MockConnection::new();

        pool.add_connection(connection).unwrap();
        let stats = pool.stats().unwrap();

        assert_eq!(stats.available, 1);
        assert_eq!(stats.total, 1);
    }

    #[test]
    fn test_connection_return() {
        let config = PoolConfig { min_connections: 0, ..PoolConfig::default() };
        let pool = ConnectionPool::new(config, RejectFactory).unwrap();
        let connection = MockConnection::new();
        let _reset_count_before = connection.reset_count.load(Ordering::SeqCst);

        pool.add_connection(connection).unwrap();

        {
            let _pooled_conn = pool.get_connection().unwrap();
            let stats = pool.stats().unwrap();
            assert_eq!(stats.in_use, 1);
            assert_eq!(stats.available, 0);
        } // Connection should be returned here

        let stats = pool.stats().unwrap();
        assert_eq!(stats.in_use, 0);
        assert_eq!(stats.available, 1);
    }
}
