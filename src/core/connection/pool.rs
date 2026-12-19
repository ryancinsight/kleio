//! Connection Pool Implementation
//!
//! This module provides a thread-safe connection pool for database connections,
//! following SOLID principles and implementing proper resource management.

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

/// Configuration for the connection pool
/// Follows CUPID's Composable principle
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Minimum number of connections to maintain
    pub min_connections: usize,
    /// Maximum number of connections allowed
    pub max_connections: usize,
    /// Maximum time a connection can be idle before being closed
    pub max_idle_time: Duration,
    /// Maximum time to wait for a connection from the pool
    pub connection_timeout: Duration,
    /// How often to check for idle connections to clean up
    pub cleanup_interval: Duration,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            min_connections: 1,
            max_connections: 10,
            max_idle_time: Duration::from_secs(300), // 5 minutes
            connection_timeout: Duration::from_secs(30),
            cleanup_interval: Duration::from_secs(60),
        }
    }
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
        let mut returned = ReturningSlot {
            inner: &pool_inner,
            available: self.connection_available.upgrade(),
            connection: None,
        };
        // On failure or unwind, dispose of the connection before releasing its slot.
        let mut connection = connection;
        if connection.reset().is_ok() && connection.is_valid() {
            connection.mark_used();
            returned.connection = Some(connection);
        }
    }
}

struct ReturningSlot<'a, T: PoolableConnection> {
    inner: &'a Mutex<PoolInner<T>>,
    available: Option<Arc<Condvar>>,
    connection: Option<T>,
}

impl<T: PoolableConnection> Drop for ReturningSlot<'_, T> {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            debug_assert!(inner.in_use > 0);
            inner.in_use = inner.in_use.saturating_sub(1);
            if let Some(connection) = self.connection.take() {
                inner.available.push_back(connection);
            }
        }
        if let Some(available) = &self.available {
            available.notify_one();
        }
    }
}

/// Internal pool state
struct PoolInner<T: PoolableConnection> {
    /// Available connections
    available: VecDeque<T>,
    /// Number of connections currently in use
    in_use: usize,
    /// Pool configuration
    config: PoolConfig,
    /// Condition variable for waiting threads (unused in current implementation)
    #[allow(dead_code)]
    condvar: Condvar,
}

impl<T: PoolableConnection> PoolInner<T> {
    const fn new(config: PoolConfig) -> Self {
        Self { available: VecDeque::new(), in_use: 0, config, condvar: Condvar::new() }
    }

    fn total_connections(&self) -> usize {
        self.available.len().saturating_add(self.in_use)
    }

    fn cleanup_idle_connections(&mut self) {
        let now = Instant::now();
        self.available.retain(|conn| {
            let idle_time = now.duration_since(conn.last_used());
            idle_time < self.config.max_idle_time && conn.is_valid()
        });

        // Ensure we maintain minimum connections
        while self.available.len() < self.config.min_connections
            && self.total_connections() < self.config.max_connections
        {
            // This would require a factory function to create new connections
            // For now, we'll just break to avoid infinite loop
            break;
        }
    }
}

/// A thread-safe connection pool
/// Follows SOLID's Single Responsibility Principle
pub struct ConnectionPool<T: PoolableConnection> {
    /// Internal pool state
    inner: Arc<Mutex<PoolInner<T>>>,
    /// Condition variable for waiting on available connections
    connection_available: Arc<Condvar>,
    /// Handle to the cleanup thread
    cleanup_handle: Option<thread::JoinHandle<()>>,
    /// Shutdown flag to stop background thread promptly
    shutdown: Arc<AtomicBool>,
}

impl<T: PoolableConnection + 'static> ConnectionPool<T> {
    /// Create a new connection pool with the given configuration
    #[must_use]
    pub fn new(config: PoolConfig) -> Self {
        let inner = Arc::new(Mutex::new(PoolInner::new(config.clone())));
        let connection_available = Arc::new(Condvar::new());
        let cleanup_inner = Arc::downgrade(&inner);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_weak = Arc::downgrade(&shutdown);

        // Park until work is due. An unpark permit cannot be lost if shutdown races with parking.
        let cleanup_handle = thread::spawn(move || {
            let interval = config.cleanup_interval.max(Duration::from_millis(5));
            let mut last_cleanup = Instant::now();
            loop {
                if shutdown_weak.upgrade().is_none_or(|flag| flag.load(Ordering::Acquire)) {
                    break;
                }

                let remaining = interval.saturating_sub(last_cleanup.elapsed());
                if !remaining.is_zero() {
                    thread::park_timeout(remaining);
                    continue;
                }

                let Some(pool) = cleanup_inner.upgrade() else { break };
                if let Ok(mut inner) = pool.lock() {
                    inner.cleanup_idle_connections();
                }
                last_cleanup = Instant::now();
            }
        });

        Self { inner, connection_available, cleanup_handle: Some(cleanup_handle), shutdown }
    }

    /// Get a connection from the pool
    pub fn get_connection(&self) -> Result<PooledConnection<T>, OxidbError> {
        let start_time = Instant::now();
        let mut inner = self.inner.lock().with_static_context("Failed to acquire pool lock")?;
        let timeout = inner.config.connection_timeout;

        loop {
            // Try to get an available connection
            while let Some(mut connection) = inner.available.pop_front() {
                if connection.is_valid() {
                    connection.mark_used();
                    inner.in_use = inner.in_use.saturating_add(1);
                    // Connection is valid, return it
                    return Ok(PooledConnection::new(
                        connection,
                        Arc::downgrade(&self.inner),
                        Arc::downgrade(&self.connection_available),
                    ));
                }
                // Connection is invalid, discard it
            }

            // Check if we can create a new connection
            if inner.total_connections() < inner.config.max_connections {
                // Would need a factory function to create new connections
                return Err(OxidbError::Other("Connection factory not implemented".to_string()));
            }

            let remaining = timeout.saturating_sub(start_time.elapsed());
            if remaining.is_zero() {
                return Err(OxidbError::Other("Timeout waiting for connection".to_string()));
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

    /// Add a connection to the pool
    pub fn add_connection(&self, connection: T) -> Result<(), OxidbError> {
        let mut inner = self.inner.lock().with_static_context("Failed to acquire pool lock")?;

        if inner.total_connections() < inner.config.max_connections {
            inner.available.push_back(connection);
            self.connection_available.notify_one();
            Ok(())
        } else {
            Err(OxidbError::Other("Pool is at maximum capacity".to_string()))
        }
    }
}

impl<T: PoolableConnection> Drop for ConnectionPool<T> {
    fn drop(&mut self) {
        // Signal shutdown and join the background thread promptly
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.cleanup_handle.take() {
            handle.thread().unpark();
            // Join with a best-effort; if join panics, ignore to avoid test hangs
            let _ = handle.join();
        }
    }
}

/// Pool statistics
#[derive(Debug, Clone)]
pub struct PoolStats {
    /// Number of available connections
    pub available: usize,
    /// Number of connections currently in use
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
    }

    impl MockConnection {
        fn new() -> Self {
            Self {
                id: Uuid::new_v4(),
                last_used: Instant::now(),
                valid: AtomicBool::new(true),
                reset_count: AtomicUsize::new(0),
                on_reset: None,
            }
        }

        #[allow(dead_code)]
        fn invalidate(&self) {
            self.valid.store(false, Ordering::SeqCst);
        }
    }

    impl PoolableConnection for MockConnection {
        fn is_valid(&self) -> bool {
            self.valid.load(Ordering::SeqCst)
        }

        fn reset(&mut self) -> Result<(), OxidbError> {
            self.reset_count.fetch_add(1, Ordering::SeqCst);
            if let Some(callback) = self.on_reset.take() {
                callback();
            }
            Ok(())
        }

        fn connection_id(&self) -> Uuid {
            self.id
        }

        fn last_used(&self) -> Instant {
            self.last_used
        }

        fn mark_used(&mut self) {
            self.last_used = Instant::now();
        }
    }

    fn test_pool_without_cleanup() -> ConnectionPool<MockConnection> {
        ConnectionPool {
            inner: Arc::new(Mutex::new(PoolInner::new(PoolConfig {
                max_connections: 1,
                ..PoolConfig::default()
            }))),
            connection_available: Arc::new(Condvar::new()),
            cleanup_handle: None,
            shutdown: Arc::new(AtomicBool::new(false)),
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
        pool.add_connection(connection).unwrap();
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
        pool.add_connection(connection).unwrap();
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
            let pool = ConnectionPool::<MockConnection>::new(PoolConfig {
                cleanup_interval: Duration::from_secs(60),
                ..PoolConfig::default()
            });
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
    fn test_pool_creation() {
        let config = PoolConfig::default();
        let pool: ConnectionPool<MockConnection> = ConnectionPool::new(config);
        let stats = pool.stats().unwrap();

        assert_eq!(stats.available, 0);
        assert_eq!(stats.in_use, 0);
        assert_eq!(stats.total, 0);
    }

    #[test]
    fn test_add_connection() {
        let config = PoolConfig::default();
        let pool = ConnectionPool::new(config);
        let connection = MockConnection::new();

        pool.add_connection(connection).unwrap();
        let stats = pool.stats().unwrap();

        assert_eq!(stats.available, 1);
        assert_eq!(stats.total, 1);
    }

    #[test]
    fn test_connection_return() {
        let config = PoolConfig::default();
        let pool = ConnectionPool::new(config);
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
