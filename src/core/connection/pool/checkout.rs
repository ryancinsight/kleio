//! Construction, checkout and manual admission with reserved capacity.

use super::{
    cleanup_idle_connections, closed_pool, replenish_minimum, reset_and_validate,
    validate_and_mark, ConnectionFactory, ConnectionPool, CreationCancellation, CreationRequest,
    FactoryControl, PoolConfig, PoolInner, PoolStats, PooledConnection, SlotReservation,
};
use crate::core::common::{OxidbError, ResultExt};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, MutexGuard,
};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(test)]
std::thread_local! {
    pub(super) static TIMEOUT_HANDOFFS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
        let started = Instant::now();
        self.checkout_with_elapsed(started, || started.elapsed())
    }

    // Monomorphized elapsed-time observation permits deterministic boundary tests.
    pub(super) fn checkout_with_elapsed(
        &self,
        start_time: Instant,
        mut elapsed: impl FnMut() -> Duration,
    ) -> Result<PooledConnection<F::Connection>, OxidbError> {
        let mut inner = self.inner.lock().with_static_context("Failed to acquire pool lock")?;
        let timeout = inner.config.connection_timeout;
        let mut resumed = false;

        loop {
            if inner.closed {
                return Err(closed_pool());
            }
            // A first immediately ready checkout is legal even with zero budget.
            // For positive deadlines, include initial metadata lock acquisition.
            // After waiting or retrying, always check the clock under this guard.
            let remaining = if !resumed && timeout.is_zero() {
                Duration::ZERO
            } else {
                let remaining = timeout.saturating_sub(elapsed());
                if remaining.is_zero() {
                    return Err(if resumed {
                        self.timeout_handoff(inner)
                    } else {
                        OxidbError::Other("Timeout waiting for connection".into())
                    });
                }
                remaining
            };
            if let Some(candidate) = inner.reserve_ready() {
                drop(inner);
                let slot = SlotReservation::new(&self.inner, Some(&self.connection_available));
                if let Some(connection) =
                    self.grant_reserved::<false>(slot, candidate, start_time, timeout)?
                {
                    return Ok(connection);
                }
                if elapsed() >= timeout {
                    return Err(OxidbError::Other("Timeout waiting for connection".to_string()));
                }
                inner = self.inner.lock().with_static_context("Failed to acquire pool lock")?;
                resumed = true;
                continue;
            }
            if remaining.is_zero() {
                return Err(OxidbError::Other("Timeout waiting for connection".into()));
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
                return Err(self.timeout_handoff(guard));
            }
            inner = guard;
            resumed = true;
        }
    }

    // A selected waiter can expire before reacquiring metadata. Pass an
    // unconsumed notification on rather than strand another live observer.
    fn timeout_handoff(&self, inner: MutexGuard<'_, PoolInner<F::Connection>>) -> OxidbError {
        if inner.closed {
            return closed_pool();
        }
        let free_capacity = inner.total_connections() < inner.config.max_connections;
        let ready = !inner.available.is_empty();
        drop(inner);
        if free_capacity || ready {
            self.notify_timeout_waiter();
        }
        OxidbError::Other("Timeout waiting for connection".into())
    }

    // Keep the test-only witness coupled to the single handoff call site.
    #[inline]
    fn notify_timeout_waiter(&self) {
        self.connection_available.notify_one();
        #[cfg(test)]
        TIMEOUT_HANDOFFS.with(|count| count.set(count.get() + 1));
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
