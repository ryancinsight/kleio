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
use std::time::{Duration, Instant};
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

impl<F: ConnectionFactory + 'static> ConnectionPool<F>
where
    F::Connection: 'static,
{
    /// Create a new connection pool with the given configuration
    ///
    /// # Errors
    /// Returns an error for invalid capacity or failed initial creation/validation,
    /// before starting maintenance. Partial initial connections are disposed.
    pub fn new(config: PoolConfig, factory: F) -> Result<Self, OxidbError> {
        config.validate()?;
        // Initialize the minimum before exposing a pool or starting its worker.
        let control = Arc::new(FactoryControl { factory, shutdown: AtomicBool::new(false) });
        let mut state = PoolInner::new(config.clone());
        state.available.try_reserve_exact(config.min_connections).map_err(|error| {
            OxidbError::Other(format!("Failed to reserve initial pool capacity: {error}"))
        })?;
        for _ in 0..config.min_connections {
            let mut connection = control
                .factory
                .create_connection(CreationRequest { shutdown: &control.shutdown, budget: None })?;
            if !validate_and_mark(&mut connection) {
                return Err(OxidbError::Other("Factory returned an invalid connection".into()));
            }
            state.available.push_back(connection);
        }
        let inner = Arc::new(Mutex::new(state));
        let connection_available = Arc::new(Condvar::new());
        let cleanup_inner = Arc::downgrade(&inner);
        let cleanup_available = Arc::downgrade(&connection_available);
        let control_weak = Arc::downgrade(&control);

        // Park until work is due. An unpark permit cannot be lost if shutdown races with parking.
        let cleanup_handle = thread::Builder::new()
            .spawn(move || {
                let interval = config.cleanup_interval.max(Duration::from_millis(5));
                let mut last_cleanup = Instant::now();
                loop {
                    if control_weak
                        .upgrade()
                        .is_none_or(|control| control.shutdown.load(Ordering::Acquire))
                    {
                        break;
                    }

                    let remaining = interval.saturating_sub(last_cleanup.elapsed());
                    if !remaining.is_zero() {
                        thread::park_timeout(remaining);
                        continue;
                    }

                    let Some(pool) = cleanup_inner.upgrade() else { break };
                    let Some(available) = cleanup_available.upgrade() else { break };
                    let Some(control) = control_weak.upgrade() else { break };
                    if control.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    cleanup_idle_connections(&pool, &available);
                    // Factory errors or panics leave the reservation accounted for
                    // and retry at the next interval rather than spinning.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        replenish_minimum(&pool, &available, &control)
                    }));
                    last_cleanup = Instant::now();
                }
            })
            .with_static_context("Failed to start pool maintenance")?;

        Ok(Self { inner, control, connection_available, cleanup_handle: Some(cleanup_handle) })
    }

    /// Get a connection from the pool
    pub fn get_connection(&self) -> Result<PooledConnection<F::Connection>, OxidbError> {
        let start_time = Instant::now();
        let mut inner = self.inner.lock().with_static_context("Failed to acquire pool lock")?;
        let timeout = inner.config.connection_timeout;

        loop {
            if inner.closed {
                return Err(closed_pool());
            }
            if let Some(candidate) = inner.reserve_ready() {
                drop(inner);
                let slot = SlotReservation::new(&self.inner, Some(&self.connection_available));
                if let Some(connection) =
                    self.grant_reserved::<false>(slot, candidate, start_time, timeout)?
                {
                    return Ok(connection);
                }
                if start_time.elapsed() >= timeout {
                    return Err(OxidbError::Other("Timeout waiting for connection".to_string()));
                }
                inner = self.inner.lock().with_static_context("Failed to acquire pool lock")?;
                continue;
            }
            let remaining = timeout.saturating_sub(start_time.elapsed());
            if remaining.is_zero() {
                return Err(OxidbError::Other("Timeout waiting for connection".to_string()));
            }
            if inner.reserve_capacity() {
                // Reserve before invoking the factory: neither another checkout
                // nor manual addition can oversubscribe while it runs.
                drop(inner);
                let slot = SlotReservation::new(&self.inner, Some(&self.connection_available));
                let request = CreationRequest {
                    shutdown: &self.control.shutdown,
                    budget: Some((start_time, timeout)),
                };
                match request.cancellation() {
                    Some(CreationCancellation::PoolClosed) => return Err(closed_pool()),
                    Some(CreationCancellation::DeadlineExpired) => {
                        return Err(OxidbError::Other("Timeout waiting for connection".into()));
                    }
                    None => {}
                }
                let connection = self.control.factory.create_connection(request)?;
                return self
                    .grant_reserved::<true>(slot, connection, start_time, timeout)?
                    .ok_or_else(|| {
                        OxidbError::Other("Factory returned an invalid connection".into())
                    });
            }

            // Reuse the returned guard when checking availability after a notification.
            let (guard, timeout_result) = self
                .connection_available
                .wait_timeout(inner, remaining)
                .with_static_context("Failed to wait for connection")?;
            if timeout_result.timed_out() {
                return Err(OxidbError::Other("Timeout waiting for connection".to_string()));
            }
            inner = guard;
        }
    }

    fn grant_reserved<const CREATED: bool>(
        &self,
        slot: SlotReservation<'_, F::Connection>,
        candidate: F::Connection,
        started: Instant,
        timeout: Duration,
    ) -> Result<Option<PooledConnection<F::Connection>>, OxidbError> {
        // Drop the candidate before releasing its reservation on failure or unwind.
        let slot = slot;
        let mut connection = candidate;
        if !validate_and_mark(&mut connection) {
            return Ok(None);
        }
        // The shutdown store is performed under the metadata lock at close.
        // A grant that observes the open flag is linearized before close.
        if self.control.shutdown.load(Ordering::Acquire) {
            return Err(closed_pool());
        }
        if self.inner.is_poisoned() {
            return Err(OxidbError::Other("Pool metadata lock is poisoned".into()));
        }
        if CREATED && started.elapsed() >= timeout {
            // Creation cannot be forcibly cancelled. Republish a valid late
            // result only after it completes, never grant it to an expired requester.
            slot.publish(connection)?;
            return Err(OxidbError::Other("Timeout waiting for connection".to_string()));
        }
        let checked_out = PooledConnection::new(
            connection,
            Arc::downgrade(&self.inner),
            Arc::downgrade(&self.connection_available),
        );
        slot.transfer();
        Ok(Some(checked_out))
    }

    /// Get pool statistics
    pub fn stats(&self) -> Result<PoolStats, OxidbError> {
        let inner = self.inner.lock().with_static_context("Failed to acquire pool lock")?;

        Ok(PoolStats {
            available: inner.available.len(),
            in_use: inner.in_use,
            total: inner.total_connections(),
            max_connections: inner.config.max_connections,
        })
    }

    /// Reset and validate a manually supplied connection before publishing it.
    /// Capacity remains reserved until callback execution and disposal finish.
    pub fn add_connection(&self, connection: F::Connection) -> Result<(), OxidbError> {
        let mut inner = self.inner.lock().with_static_context("Failed to acquire pool lock")?;
        if inner.closed {
            return Err(closed_pool());
        }
        if !inner.reserve_capacity() {
            drop(inner); // The rejected connection may run user code in Drop.
            return Err(OxidbError::Other("Pool is at maximum capacity".to_string()));
        }
        drop(inner);
        let slot = SlotReservation::new(&self.inner, Some(&self.connection_available));
        let mut connection = connection;
        if !reset_and_validate(&mut connection)? {
            return Err(OxidbError::Other("Manually added connection is invalid".into()));
        }
        slot.publish(connection)
    }
}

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

    #[test]
    fn checkout_validation_and_mark_are_reserved_without_pool_mutex() {
        let pool = test_pool_without_cleanup();
        let verify = || {
            let weak = Arc::downgrade(&pool.inner);
            Box::new(move || {
                let owner = weak.upgrade().unwrap();
                let state = owner.try_lock().expect("checkout callback must not own the mutex");
                assert_eq!(
                    (state.available.len(), state.in_use, state.total_connections()),
                    (0, 1, 1)
                );
            }) as Box<dyn Fn() + Send + Sync>
        };
        let mut connection = MockConnection::new();
        connection.on_validate = Some(verify());
        connection.on_mark = Some(verify());
        seed_ready(&pool, connection);
        drop(pool.get_connection().unwrap());
        assert_eq!(pool.stats().unwrap().available, 1);
    }

    #[test]
    #[allow(clippy::panic)]
    fn checkout_callback_panics_release_reservation_without_poisoning() {
        for validate in [true, false] {
            let pool = test_pool_without_cleanup();
            let mut connection = MockConnection::new();
            let panic_callback = Box::new(|| panic!("synthetic checkout callback panic"));
            if validate {
                connection.on_validate = Some(panic_callback);
            } else {
                connection.on_mark = Some(panic_callback);
            }
            seed_ready(&pool, connection);
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || pool.get_connection()
            ))
            .is_err());
            let stats = pool.stats().expect("callback must not poison the pool");
            assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
            pool.add_connection(MockConnection::new()).unwrap();
            drop(pool.get_connection().unwrap());
            assert_eq!(pool.stats().unwrap().available, 1);
        }
    }

    #[test]
    #[allow(clippy::panic)]
    fn invalid_checkout_disposal_panic_keeps_reserved_slot_until_unwind() {
        let pool = test_pool_without_cleanup();
        let mut connection = MockConnection::new();
        connection.invalidate();
        let weak = Arc::downgrade(&pool.inner);
        connection.on_drop = Some(Box::new(move || {
            let owner = weak.upgrade().unwrap();
            let state = owner.try_lock().expect("disposal must not own pool mutex");
            assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
            drop(state);
            panic!("synthetic destructor panic");
        }));
        seed_ready(&pool, connection);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pool.get_connection()))
            .is_err());
        let stats = pool.stats().expect("destructor must not poison pool");
        assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
        pool.add_connection(MockConnection::new()).unwrap();
        drop(pool.get_connection().unwrap());
    }

    #[test]
    fn checkout_in_progress_reserves_only_its_own_slot_and_other_checkout_proceeds() {
        let pool = test_pool_capacity(2);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = Mutex::new(release_rx);
        let mut first = MockConnection::new();
        first.on_validate = Some(Box::new(move || {
            entered_tx.send(()).unwrap();
            release.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        seed_ready(&pool, first);
        pool.add_connection(MockConnection::new()).unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut checked = pool.get_connection().unwrap();
                checked.as_mut().unwrap().on_validate = None;
                drop(checked);
            });
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let state =
                pool.inner.try_lock().expect("validation must not block unrelated metadata");
            assert_eq!((state.available.len(), state.in_use, state.total_connections()), (1, 1, 2));
            drop(state);
            assert!(pool.add_connection(MockConnection::new()).is_err());
            let other = pool.get_connection().unwrap();
            assert_eq!(pool.stats().unwrap().in_use, 2);
            release_tx.send(()).unwrap();
            drop(other);
        });
        let stats = pool.stats().unwrap();
        assert_eq!((stats.available, stats.in_use, stats.total), (2, 0, 2));
    }

    #[test]
    fn invalid_checkout_disposal_holds_capacity_and_releases_it_after_drop() {
        let pool = test_pool_without_cleanup();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut connection = MockConnection::new();
        connection.invalidate();
        let release = Mutex::new(release_rx);
        connection.on_drop = Some(Box::new(move || {
            entered_tx.send(()).unwrap();
            release.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        seed_ready(&pool, connection);
        thread::scope(|scope| {
            let checking = scope.spawn(|| pool.get_connection().is_err());
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let state = pool.inner.try_lock().expect("disposal must not hold the mutex");
            assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
            drop(state);
            assert!(pool.add_connection(MockConnection::new()).is_err());
            release_tx.send(()).unwrap();
            assert!(checking.join().unwrap());
        });
        assert_eq!(pool.stats().unwrap().total, 0);
        pool.add_connection(MockConnection::new()).unwrap();
        drop(pool.get_connection().unwrap());
    }

    #[test]
    fn expired_retry_budget_does_not_restart_after_invalid_candidate() {
        let pool = test_pool_capacity(2);
        pool.inner.lock().unwrap().config.connection_timeout = Duration::ZERO;
        let invalid = MockConnection::new();
        invalid.invalidate();
        seed_ready(&pool, invalid);
        pool.add_connection(MockConnection::new()).unwrap();
        assert!(
            matches!(pool.get_connection(), Err(OxidbError::Other(message)) if message == "Timeout waiting for connection")
        );
        let stats = pool.stats().unwrap();
        assert_eq!((stats.available, stats.in_use, stats.total), (1, 0, 1));
        drop(pool.get_connection().unwrap());
    }

    #[test]
    #[allow(clippy::panic)]
    fn cleanup_callback_panics_release_slots_and_preserve_healthy_connection() {
        let pool = test_pool_capacity(4);
        let checked = Arc::new(AtomicUsize::new(0));
        let verify = || {
            let weak = Arc::downgrade(&pool.inner);
            let observed = checked.clone();
            move || {
                let owner = weak.upgrade().unwrap();
                let state = owner.try_lock().expect("cleanup callback must not hold pool mutex");
                assert_eq!(state.in_use, 1);
                assert!(state.total_connections() <= state.config.max_connections);
                observed.fetch_add(1, Ordering::Relaxed);
            }
        };
        let mut validate_panics = MockConnection::new();
        let check = verify();
        validate_panics.on_validate = Some(Box::new(move || {
            check();
            panic!("validate panic");
        }));
        let mut timestamp_panics = MockConnection::new();
        let check = verify();
        timestamp_panics.on_last_used = Some(Box::new(move || {
            check();
            panic!("timestamp panic");
        }));
        let mut invalid = MockConnection::new();
        invalid.invalidate();
        let check = verify();
        invalid.on_drop = Some(Box::new(move || {
            check();
            panic!("drop panic");
        }));
        let mut healthy = MockConnection::new();
        let time = healthy.last_used;
        healthy.on_last_used = Some(Box::new(verify()));
        healthy.on_validate = Some(Box::new(verify()));
        for connection in [validate_panics, timestamp_panics, invalid, healthy] {
            seed_ready(&pool, connection);
        }
        cleanup_idle_connections(&pool.inner, &pool.connection_available);
        let state = pool.inner.lock().unwrap();
        assert_eq!((state.available.len(), state.in_use, state.total_connections()), (1, 0, 1));
        assert_eq!(checked.load(Ordering::Relaxed), 5);
        let ready = state.available.front().unwrap();
        assert_eq!(ready.last_used, time);
        assert_eq!(ready.reset_count.load(Ordering::Relaxed), 0);
        drop(state);
        cleanup_idle_connections(&pool.inner, &pool.connection_available);
        assert_eq!(checked.load(Ordering::Relaxed), 7);
        let stats = pool.stats().unwrap();
        assert_eq!((stats.available, stats.in_use, stats.total), (1, 0, 1));
    }

    #[test]
    fn cleanup_expired_disposal_is_outside_metadata_and_removes_only_expired() {
        let pool = test_pool_capacity(2);
        pool.inner.lock().unwrap().config.max_idle_time = Duration::from_secs(60);
        let mut expired = MockConnection::new();
        expired.last_used -= Duration::from_secs(120);
        let weak = Arc::downgrade(&pool.inner);
        let dropped = Arc::new(AtomicBool::new(false));
        let observed = dropped.clone();
        expired.on_drop = Some(Box::new(move || {
            let owner = weak.upgrade().unwrap();
            let state = owner.try_lock().expect("expired disposal must not hold pool mutex");
            assert_eq!((state.available.len(), state.in_use, state.total_connections()), (1, 1, 2));
            observed.store(true, Ordering::Relaxed);
        }));
        let healthy = MockConnection::new();
        let id = healthy.id;
        seed_ready(&pool, expired);
        seed_ready(&pool, healthy);
        cleanup_idle_connections(&pool.inner, &pool.connection_available);
        assert!(dropped.load(Ordering::Relaxed));
        let state = pool.inner.lock().unwrap();
        assert_eq!((state.available.len(), state.in_use, state.total_connections()), (1, 0, 1));
        assert_eq!(state.available.front().unwrap().id, id);
    }

    #[test]
    fn failed_return_disposes_outside_mutex_with_slot_reserved() {
        let pool = test_pool_without_cleanup();
        let mut connection = MockConnection::new();
        connection.reset_fails = true;
        let dropped = Arc::new(AtomicBool::new(false));
        let observed = dropped.clone();
        let weak = Arc::downgrade(&pool.inner);
        connection.on_drop = Some(Box::new(move || {
            let owner = weak.upgrade().unwrap();
            let state = owner.try_lock().expect("failed reset disposal must be outside lock");
            assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
            observed.store(true, Ordering::Relaxed);
        }));
        seed_ready(&pool, connection);
        let checked = pool.get_connection().unwrap();
        drop(checked);
        assert!(dropped.load(Ordering::Relaxed));
        assert_eq!(pool.stats().unwrap().total, 0);
    }

    #[test]
    fn failed_return_notifies_every_waiter_that_capacity_is_free() {
        let pool = test_pool_without_cleanup();
        let mut connection = MockConnection::new();
        connection.reset_fails = true;
        seed_ready(&pool, connection);
        let checked = pool.get_connection().unwrap();
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            for _ in 0..2 {
                let started = waiting_tx.clone();
                let owner = &pool;
                scope.spawn(move || {
                    let state = owner.inner.lock().unwrap();
                    assert_eq!(state.in_use, 1);
                    started.send(()).unwrap();
                    let (state, timeout) = owner
                        .connection_available
                        .wait_timeout_while(state, Duration::from_secs(5), |state| {
                            state.total_connections() == 1
                        })
                        .unwrap();
                    assert!(!timeout.timed_out(), "free capacity must wake every waiting observer");
                    assert_eq!(state.total_connections(), 0);
                });
            }
            for _ in 0..2 {
                waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            // Each observer signals under the mutex. Reacquire it after both signals
            // so the last observer has entered the condition wait before disposal.
            drop(pool.inner.lock().unwrap());
            drop(checked);
        });
        assert_eq!(pool.stats().unwrap().total, 0);
        pool.add_connection(MockConnection::new()).unwrap();
        drop(pool.get_connection().unwrap());
    }

    #[test]
    #[allow(clippy::panic)]
    fn return_validation_mark_and_destructor_panics_release_slot_without_poisoning() {
        for phase in 0..3 {
            let pool = test_pool_without_cleanup();
            pool.add_connection(MockConnection::new()).unwrap();
            let mut checked = pool.get_connection().unwrap();
            let weak = Arc::downgrade(&pool.inner);
            let verify = move || {
                let owner = weak.upgrade().unwrap();
                let state = owner.try_lock().expect("return callback must not hold pool mutex");
                assert_eq!(
                    (state.available.len(), state.in_use, state.total_connections()),
                    (0, 1, 1)
                );
                drop(state);
                panic!("synthetic return panic");
            };
            let connection = checked.as_mut().unwrap();
            match phase {
                0 => connection.on_validate = Some(Box::new(verify)),
                1 => connection.on_mark = Some(Box::new(verify)),
                _ => {
                    connection.reset_fails = true;
                    connection.on_drop = Some(Box::new(verify));
                }
            }
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(checked))).is_err()
            );
            let stats = pool.stats().unwrap();
            assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
            pool.add_connection(MockConnection::new()).unwrap();
            drop(pool.get_connection().unwrap());
        }
    }

    #[test]
    fn return_resets_without_holding_pool_mutex() {
        let pool = test_pool_without_cleanup();
        let inner = Arc::downgrade(&pool.inner);
        let checked = Arc::new(AtomicBool::new(false));
        let checked_during_reset = Arc::clone(&checked);
        let mut connection = MockConnection::new();
        connection.on_reset = Some(Box::new(move || {
            let inner = inner.upgrade().unwrap();
            let state = inner.try_lock().expect("reset must not hold the pool mutex");
            assert_eq!(state.total_connections(), 1);
            assert_eq!(state.in_use, 1);
            assert!(state.available.is_empty());
            checked_during_reset.store(true, Ordering::Relaxed);
        }));
        seed_ready(&pool, connection);
        drop(pool.get_connection().unwrap());
        assert!(checked.load(Ordering::Relaxed));
        let stats = pool.stats().unwrap();
        assert_eq!((stats.available, stats.in_use), (1, 0));
    }

    #[test]
    #[allow(clippy::panic)] // Inject a failure in external reset code.
    fn reset_panic_releases_the_slot_without_poisoning_the_pool() {
        let pool = test_pool_without_cleanup();
        let mut connection = MockConnection::new();
        connection.on_reset = Some(Box::new(|| panic!("simulated reset panic")));
        seed_ready(&pool, connection);
        let checked_out = pool.get_connection().unwrap();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(checked_out))).is_err()
        );
        assert_eq!(pool.stats().unwrap().total, 0);
        pool.add_connection(MockConnection::new()).unwrap();
        assert!(pool.get_connection().is_ok());
    }

    #[test]
    fn shutdown_wakes_cleanup_before_its_next_interval() {
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let pool = ConnectionPool::<RejectFactory>::new(
                PoolConfig {
                    min_connections: 0,
                    cleanup_interval: Duration::from_secs(60),
                    ..PoolConfig::default()
                },
                RejectFactory,
            )
            .unwrap();
            // Give the cleanup thread a chance to park before dropping the pool.
            thread::sleep(Duration::from_millis(40));
            drop(pool);
            stopped_tx.send(()).unwrap();
        });
        stopped_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("shutdown must wake the sleeping cleanup thread");
        worker.join().unwrap();
    }

    #[test]
    fn expired_checkout_does_not_mutate_pool_or_block_immediate_grants() {
        let pool = test_pool_without_cleanup();
        pool.inner.lock().unwrap().config.connection_timeout = Duration::ZERO;
        pool.add_connection(MockConnection::new()).unwrap();
        let first = pool.get_connection().unwrap();
        assert!(matches!(
            pool.get_connection(),
            Err(OxidbError::Other(message)) if message == "Timeout waiting for connection"
        ));
        let busy = pool.stats().unwrap();
        assert_eq!((busy.available, busy.in_use), (0, 1));

        drop(first);
        assert!(pool.get_connection().is_ok());
    }

    #[test]
    fn concurrent_checkout_can_take_returned_connection() {
        let pool = test_pool_without_cleanup();
        pool.inner.lock().unwrap().config.connection_timeout = Duration::from_secs(2);
        pool.add_connection(MockConnection::new()).unwrap();
        let first = pool.get_connection().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                ready_tx.send(()).unwrap();
                assert!(pool.get_connection().is_ok());
            });
            ready_rx.recv().unwrap();
            drop(first);
        });
        let after = pool.stats().unwrap();
        assert_eq!((after.available, after.in_use), (1, 0));
    }

    #[test]
    fn pool_rejects_invalid_capacity_at_public_constructor() {
        for config in [
            PoolConfig { min_connections: 2, max_connections: 1, ..PoolConfig::default() },
            PoolConfig { min_connections: 0, max_connections: 0, ..PoolConfig::default() },
        ] {
            assert!(matches!(
                ConnectionPool::<RejectFactory>::new(config, RejectFactory),
                Err(OxidbError::Configuration(_))
            ));
        }
        let pool = ConnectionPool::<RejectFactory>::new(
            PoolConfig {
                min_connections: 0,
                max_connections: 1,
                connection_timeout: Duration::ZERO,
                ..PoolConfig::default()
            },
            RejectFactory,
        )
        .unwrap();
        pool.add_connection(MockConnection::new()).unwrap();
        let first = pool.get_connection().unwrap();
        assert!(matches!(pool.get_connection(), Err(OxidbError::Other(_))));
        drop(first);
        assert!(pool.get_connection().is_ok());
    }

    #[test]
    fn factory_creates_first_connection_and_warm_reuse_does_not_create() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let factory = TestFactory(move |_: CreationRequest<'_>| {
            observed.fetch_add(1, Ordering::Relaxed);
            Ok(MockConnection::new())
        });
        let pool = ConnectionPool::new(
            PoolConfig { min_connections: 0, ..PoolConfig::default() },
            factory,
        )
        .unwrap();
        let first = pool.get_connection().unwrap();
        let id = first.as_ref().unwrap().connection_id();
        assert_eq!((pool.stats().unwrap().total, pool.stats().unwrap().in_use), (1, 1));
        drop(first);
        let second = pool.get_connection().unwrap();
        assert_eq!(second.as_ref().unwrap().connection_id(), id);
        drop(second);
        assert_eq!(pool.stats().unwrap().available, 1);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[allow(clippy::panic)]
    fn failed_invalid_and_panicking_factories_do_not_lose_reserved_capacity() {
        let calls = AtomicUsize::new(0);
        let factory = TestFactory(move |_: CreationRequest<'_>| {
            match calls.fetch_add(1, Ordering::Relaxed) {
                0 => Err(OxidbError::Other("synthetic creation failure".into())),
                1 => panic!("synthetic creation panic"),
                2 => {
                    let connection = MockConnection::new();
                    connection.invalidate();
                    Ok(connection)
                }
                3 => {
                    let mut connection = MockConnection::new();
                    connection.on_mark = Some(Box::new(|| panic!("synthetic mark panic")));
                    Ok(connection)
                }
                _ => Ok(MockConnection::new()),
            }
        });
        let config = PoolConfig { min_connections: 0, max_connections: 1, ..PoolConfig::default() };
        let pool = ConnectionPool::new(config, factory).unwrap();
        for (index, panics) in [false, true, false, true].into_iter().enumerate() {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pool.get_connection()));
            if panics {
                assert!(result.is_err(), "attempt {index} must unwind");
            } else {
                assert!(matches!(result, Ok(Err(_))), "attempt {index} must fail");
            }
            let stats = pool.stats().expect("factory failure must not poison pool");
            assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
        }
        drop(pool.get_connection().unwrap());
        assert_eq!(pool.stats().unwrap().available, 1);
    }

    #[test]
    fn capacity_one_reserves_creation_until_late_result_is_republished() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = Mutex::new(release_rx);
        let calls = AtomicUsize::new(0);
        let factory = TestFactory(move |_: CreationRequest<'_>| {
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                entered_tx.send(()).unwrap();
                release.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(MockConnection::new())
        });
        let pool = ConnectionPool::new(
            PoolConfig {
                min_connections: 0,
                max_connections: 1,
                connection_timeout: Duration::from_millis(100),
                ..PoolConfig::default()
            },
            factory,
        )
        .unwrap();
        thread::scope(|scope| {
            let first = scope.spawn(|| {
                matches!(pool.get_connection(), Err(OxidbError::Other(message))
                    if message == "Timeout waiting for connection")
            });
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let reserved = pool.stats().expect("factory must not hold the pool lock");
            assert_eq!((reserved.available, reserved.in_use, reserved.total), (0, 1, 1));
            pool.inner.lock().unwrap().config.min_connections = 1;
            replenish_minimum(&pool.inner, &pool.connection_available, &pool.control).unwrap();
            assert!(pool.add_connection(MockConnection::new()).is_err());
            // B starts after A and exhausts the same budget while A remains parked.
            // A must therefore be expired when its valid result is released.
            let b_timed_out = matches!(pool.get_connection(), Err(OxidbError::Other(message))
                if message == "Timeout waiting for connection");
            let reserved = pool.stats().unwrap();
            release_tx.send(()).unwrap();
            assert!(b_timed_out);
            assert_eq!((reserved.available, reserved.in_use, reserved.total), (0, 1, 1));
            assert!(first.join().unwrap(), "expired requester received a late grant");
        });
        let available = pool.stats().unwrap();
        assert_eq!((available.available, available.in_use, available.total), (1, 0, 1));
        drop(pool.get_connection().unwrap());
        assert_eq!(pool.stats().unwrap().total, 1);
    }

    #[test]
    #[allow(clippy::panic)]
    fn zero_wait_does_not_invoke_factory_when_no_connection_is_ready() {
        let factory = TestFactory(|_: CreationRequest<'_>| -> Result<MockConnection, OxidbError> {
            panic!("zero wait must not invoke factory")
        });
        let pool = ConnectionPool::new(
            PoolConfig {
                min_connections: 0,
                max_connections: 1,
                connection_timeout: Duration::ZERO,
                ..PoolConfig::default()
            },
            factory,
        )
        .unwrap();
        assert!(matches!(
            pool.get_connection(),
            Err(OxidbError::Other(message)) if message == "Timeout waiting for connection"
        ));
        pool.add_connection(MockConnection::new()).unwrap();
        drop(pool.get_connection().unwrap());
    }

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
