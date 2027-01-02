//! Condition waiting records observers while metadata is atomically released.
use super::{PoolInner, PoolShared, PoolableConnection};
use crate::core::common::{OxidbError, ResultExt};
use std::{
    sync::{LockResult, MutexGuard, WaitTimeoutResult},
    time::Duration,
};

#[cfg(test)]
std::thread_local! {
    pub(super) static READY_NOTIFICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<T: PoolableConnection> PoolShared<T> {
    pub(super) fn wait_timeout<'a>(
        &self,
        guard: MutexGuard<'a, PoolInner<T>>,
        timeout: Duration,
    ) -> Result<(MutexGuard<'a, PoolInner<T>>, WaitTimeoutResult), OxidbError> {
        self.wait_counted(guard, |guard| self.connection_available.wait_timeout(guard, timeout))
    }

    #[cfg(test)]
    pub(super) fn wait_timeout_while<'a>(
        &self,
        guard: MutexGuard<'a, PoolInner<T>>,
        timeout: Duration,
        condition: impl FnMut(&mut PoolInner<T>) -> bool,
    ) -> Result<(MutexGuard<'a, PoolInner<T>>, WaitTimeoutResult), OxidbError> {
        self.wait_counted(guard, |guard| {
            self.connection_available.wait_timeout_while(guard, timeout, condition)
        })
    }

    fn wait_counted<'a>(
        &self,
        mut guard: MutexGuard<'a, PoolInner<T>>,
        wait: impl FnOnce(
            MutexGuard<'a, PoolInner<T>>,
        ) -> LockResult<(MutexGuard<'a, PoolInner<T>>, WaitTimeoutResult)>,
    ) -> Result<(MutexGuard<'a, PoolInner<T>>, WaitTimeoutResult), OxidbError> {
        guard.waiters = guard
            .waiters
            .checked_add(1)
            .ok_or_else(|| OxidbError::Other("Pool waiter count overflow".into()))?;
        // The condition-variable operation returns with metadata reacquired,
        // including on poison. Restore accounting before propagating any error;
        // no logical pool state is repaired or made usable after poison.
        let mut result = wait(guard);
        let guard = match &mut result {
            Ok((guard, _)) => guard,
            Err(error) => &mut error.get_mut().0,
        };
        guard.waiters -= 1;
        result.with_static_context("Failed to wait for connection")
    }

    #[inline]
    pub(super) fn notify_ready_waiter(&self) {
        self.connection_available.notify_one();
        #[cfg(test)]
        READY_NOTIFICATIONS.with(|count| count.set(count.get() + 1));
    }
}
