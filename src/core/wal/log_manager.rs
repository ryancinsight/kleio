// src/core/wal/log_manager.rs
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::core::common::types::Lsn; // Assuming Lsn is u64, or define it here/common

/// Manages the allocation of Log Sequence Numbers (LSNs).
/// LSNs are unique and monotonically increasing.
#[derive(Debug)]
pub struct LogManager {
    /// Atomic counter for generating unique Log Sequence Numbers
    lsn_counter: Arc<AtomicU64>,
    leased: bool,
    // Potentially, a handle to the WalWriter or other components if needed later.
}

impl LogManager {
    /// Creates a new `LogManager`.
    /// LSNs will start from 0.
    #[must_use]
    pub fn new() -> Self {
        Self { lsn_counter: Arc::new(AtomicU64::new(0)), leased: false }
    }

    pub(crate) fn with_next_lsn(next: Lsn) -> Self {
        Self { lsn_counter: Arc::new(AtomicU64::new(next)), leased: true }
    }

    pub(crate) fn require_write_capacity(&self) -> std::io::Result<()> {
        if self.leased && self.current_lsn() >= u64::MAX - 1 {
            return Err(std::io::Error::other(
                "Physical WAL has no remaining transaction capacity",
            ));
        }
        Ok(())
    }

    /// Reserve the last representable non-sentinel LSN for a transaction
    /// decision. Failure leaves the next LSN unchanged even on a retry.
    pub(crate) fn allocate_physical<const DECISION: bool>(&self) -> std::io::Result<Lsn> {
        if !self.leased {
            return Ok(self.next_lsn());
        }
        let limit = if DECISION { u64::MAX } else { u64::MAX - 1 };
        let mut next = self.current_lsn();
        while next < limit {
            match self.lsn_counter.compare_exchange_weak(
                next,
                next + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(id) => return Ok(id),
                Err(observed) => next = observed,
            }
        }
        Err(std::io::Error::other("Physical WAL sequence exhausted"))
    }

    /// Allocates and returns a new LSN.
    #[must_use]
    pub fn next_lsn(&self) -> Lsn {
        // For now, LSN is u64. A specific Lsn type might be introduced later.
        self.lsn_counter.fetch_add(1, Ordering::SeqCst)
    }

    /// Returns the current LSN without incrementing it.
    /// Useful for knowing what the next LSN *would be* or the last assigned one (if called after `next_lsn`).
    /// Note: another thread might have already incremented it.
    #[must_use]
    pub fn current_lsn(&self) -> Lsn {
        self.lsn_counter.load(Ordering::SeqCst)
    }
}

impl Default for LogManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_next_lsn_starts_from_zero_and_increments() {
        let log_manager = LogManager::new();
        assert_eq!(log_manager.next_lsn(), 0);
        assert_eq!(log_manager.next_lsn(), 1);
        assert_eq!(log_manager.next_lsn(), 2);
    }

    #[test]
    fn terminal_lsn_is_reserved_even_when_a_data_write_fails() {
        let manager = LogManager::with_next_lsn(u64::MAX - 2);
        assert_eq!(manager.allocate_physical::<false>().unwrap(), u64::MAX - 2);
        assert!(manager.allocate_physical::<false>().is_err());
        assert!(manager.require_write_capacity().is_err());
        assert_eq!(manager.allocate_physical::<true>().unwrap(), u64::MAX - 1);
        assert!(manager.allocate_physical::<true>().is_err());
        assert_eq!(manager.current_lsn(), u64::MAX);
    }

    #[test]
    fn test_current_lsn() {
        let log_manager = LogManager::new();
        assert_eq!(log_manager.current_lsn(), 0);
        let _ = log_manager.next_lsn();
        assert_eq!(log_manager.current_lsn(), 1);
        let _ = log_manager.next_lsn();
        assert_eq!(log_manager.current_lsn(), 2);
    }
}
