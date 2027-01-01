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
    /// One weak owner for the metadata and its matching condition variable.
    pool_inner: Weak<PoolShared<T>>,
}

impl<T: PoolableConnection> PooledConnection<T> {
    /// Create a new pooled connection
    const fn new(connection: T, pool_inner: Weak<PoolShared<T>>) -> Self {
        Self { connection: Some(connection), pool_inner }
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
        let returned = SlotReservation::new(&pool_inner);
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
    inner: &'a PoolShared<T>,
    transferred: bool,
}

impl<'a, T: PoolableConnection> SlotReservation<'a, T> {
    const fn new(inner: &'a PoolShared<T>) -> Self {
        Self { inner, transferred: false }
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
        let waiting = inner.waiters != 0;
        drop(inner);
        // A new waiter acquiring metadata after publication observes the
        // ready connection itself. Only an already registered waiter needs a wake.
        if waiting {
            self.inner.notify_ready_waiter();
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
        // Free capacity changes the predicate for every waiter.
        self.inner.connection_available.notify_all();
    }
}

/// Internal pool state
struct PoolInner<T: PoolableConnection> {
    /// Available connections
    available: VecDeque<T>,
    /// Checked-out connections and candidates reserved for validation/reset/disposal
    in_use: usize,
    /// Observers registered before releasing metadata into the condition wait.
    waiters: usize,
    /// Pool configuration
    config: PoolConfig,
    /// Terminal logical state, protected with the queue and reservation counts.
    closed: bool,
}

impl<T: PoolableConnection> PoolInner<T> {
    const fn new(config: PoolConfig) -> Self {
        Self { available: VecDeque::new(), in_use: 0, waiters: 0, config, closed: false }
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

// The condition variable and its metadata have one shared Arc ownership
// allocation and lifetime. Leases return through a single weak upgrade, and
// a detached maintenance callback keeps the matching condition variable alive as needed.
struct PoolShared<T: PoolableConnection> {
    metadata: Mutex<PoolInner<T>>,
    connection_available: Condvar,
}

impl<T: PoolableConnection> PoolShared<T> {
    fn new(inner: PoolInner<T>) -> Self {
        let shared = Self { metadata: Mutex::new(inner), connection_available: Condvar::new() };
        // Darwin's pthread-backed Condvar lazily allocates on its first wait
        // or notification. Initialize its fixed storage before exposing the pool
        // so a later first contended checkout does not allocate.
        #[cfg(target_vendor = "apple")]
        shared.connection_available.notify_one();
        shared
    }
}

impl<T: PoolableConnection> std::ops::Deref for PoolShared<T> {
    type Target = Mutex<PoolInner<T>>;

    fn deref(&self) -> &Self::Target {
        &self.metadata
    }
}

// Inspect one ready candidate at a time so unrelated checkouts can proceed.
fn cleanup_idle_connections<T: PoolableConnection>(inner: &PoolShared<T>) {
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
            let slot = SlotReservation::new(inner);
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
    inner: &PoolShared<F::Connection>,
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
        let slot = SlotReservation::new(inner);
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
    inner: Arc<PoolShared<F::Connection>>,
    /// Statically dispatched factory and maintenance shutdown signal.
    control: Arc<FactoryControl<F>>,
    /// Handle to the cleanup thread
    cleanup_handle: Option<thread::JoinHandle<()>>,
}

mod checkout;
mod wait;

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
        self.inner.connection_available.notify_all();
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
mod tests;
