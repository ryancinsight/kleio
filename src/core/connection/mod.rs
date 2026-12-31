// src/core/connection/mod.rs
//! Connection management module implementing SOLID, CUPID, GRASP, DRY, YAGNI, and ACID principles
//!
//! This module provides connection pooling and management capabilities for the database.
//! It ensures efficient resource utilization and follows established design patterns.

pub mod pool; // New connection pool implementation

use crate::core::common::OxidbError;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Represents a unique connection identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(u64);

impl ConnectionId {
    const fn new(id: u64) -> Self {
        Self(id)
    }

    #[must_use]
    pub const fn as_u64(&self) -> u64 {
        self.0
    }
}

/// Connection state tracking
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Active,
    Idle,
    Closed,
    Error(String),
}

/// Database connection metadata
#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    pub id: ConnectionId,
    pub created_at: Instant,
    pub last_used: Instant,
    pub state: ConnectionState,
    pub transaction_count: u64,
    pub query_count: u64,
}

impl ConnectionInfo {
    #[allow(dead_code)]
    fn new(id: ConnectionId) -> Self {
        let now = Instant::now();
        Self {
            id,
            created_at: now,
            last_used: now,
            state: ConnectionState::Idle,
            transaction_count: 0,
            query_count: 0,
        }
    }

    #[allow(dead_code)]
    fn mark_used(&mut self) {
        self.last_used = Instant::now();
        self.query_count = self.query_count.saturating_add(1);
    }

    #[allow(dead_code)]
    fn start_transaction(&mut self) {
        self.transaction_count = self.transaction_count.saturating_add(1);
        self.state = ConnectionState::Active;
    }

    #[allow(dead_code)]
    fn end_transaction(&mut self) {
        self.state = ConnectionState::Idle;
    }

    #[allow(dead_code)]
    fn is_expired(&self, max_idle_time: Duration) -> bool {
        self.last_used.elapsed() > max_idle_time
    }
}

/// Reason a cooperative creation request must stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreationCancellation {
    PoolClosed,
    DeadlineExpired,
}

/// Borrowed, cooperative factory request. No task or cancellation token is
/// allocated per checkout. Synchronous factories must poll this request or
/// translate its remaining budget into their own bounded I/O operations.
#[derive(Clone, Copy)]
pub struct CreationRequest<'a> {
    shutdown: &'a AtomicBool,
    budget: Option<(Instant, Duration)>,
}

impl CreationRequest<'_> {
    /// Whether the owning pool has been closed.
    #[must_use]
    pub fn shutdown_requested(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Remaining logical checkout budget; initialization and maintenance have
    /// no caller deadline. A saturated zero is expired, not unlimited.
    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        self.budget.map(|(started, timeout)| timeout.saturating_sub(started.elapsed()))
    }

    /// Cancellation cause from one observation. Shutdown takes precedence
    /// if observed; a deadline result always requires actual budget exhaustion.
    #[must_use]
    pub fn cancellation(&self) -> Option<CreationCancellation> {
        if self.shutdown_requested() {
            Some(CreationCancellation::PoolClosed)
        } else if self.remaining().is_some_and(|remaining| remaining.is_zero()) {
            Some(CreationCancellation::DeadlineExpired)
        } else {
            None
        }
    }

    /// Whether the owning pool closed or this logical request expired.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancellation().is_some()
    }
}

/// Creates a clean, unpooled database connection. The pool owns validation,
/// leasing, reset and capacity accounting; factories execute outside its metadata lock.
pub trait ConnectionFactory: Send + Sync {
    type Connection: pool::PoolableConnection;

    fn create_connection(
        &self,
        request: CreationRequest<'_>,
    ) -> Result<Self::Connection, OxidbError>;
}

/// Statistics for connection pool monitoring
#[derive(Debug, Clone, Default)]
pub struct PoolStatistics {
    pub total_connections: usize,
    pub active_connections: usize,
    pub idle_connections: usize,
    pub total_requests: u64,
    pub successful_acquisitions: u64,
    pub failed_acquisitions: u64,
    pub timeouts: u64,
    pub connections_created: u64,
    pub connections_destroyed: u64,
}

/// Validated connection-pool settings shared by builders and the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolConfig {
    /// Initial connection count and maintenance target for total connections.
    /// Invalid connections are always discarded, even below this target.
    pub min_connections: usize,
    /// Maximum ready, checked-out and reserved connections combined.
    pub max_connections: usize,
    /// Maximum time spent waiting/retrying for a ready connection; zero permits
    /// immediate ready checkout without waiting or creating a connection.
    /// Factory callbacks receive a cooperative budget; a late result is not granted.
    pub connection_timeout: Duration,
    /// Idle expiry, except valid connections retained at the minimum floor.
    pub max_idle_time: Duration,
    /// How often to check for expired idle connections, clamped to at least five milliseconds.
    pub cleanup_interval: Duration,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl PoolConfig {
    const DEFAULT: Self = Self {
        min_connections: 1,
        max_connections: 10,
        connection_timeout: Duration::from_secs(30),
        max_idle_time: Duration::from_secs(300),
        cleanup_interval: Duration::from_secs(60),
    };

    /// Creates a builder with the same defaults as the running pool.
    #[must_use]
    pub const fn builder() -> PoolConfigBuilder {
        PoolConfigBuilder(Self::DEFAULT)
    }

    /// Validates capacity before the pool starts background maintenance.
    ///
    /// # Errors
    /// Returns `OxidbError::Configuration` for a zero maximum or a minimum above it.
    pub fn validate(&self) -> Result<(), OxidbError> {
        if self.max_connections == 0 {
            return Err(OxidbError::Configuration(
                "max_connections must be greater than 0".to_string(),
            ));
        }
        if self.min_connections > self.max_connections {
            return Err(OxidbError::Configuration(
                "min_connections cannot be greater than max_connections".to_string(),
            ));
        }
        Ok(())
    }

    /// Creates a configuration for high-throughput scenarios.
    #[must_use]
    pub const fn for_high_throughput() -> Self {
        Self {
            min_connections: 20,
            max_connections: 200,
            connection_timeout: Duration::from_secs(10),
            max_idle_time: Duration::from_secs(120),
            cleanup_interval: Duration::from_secs(30),
        }
    }

    /// Creates a configuration for low-resource scenarios.
    #[must_use]
    pub const fn for_low_resource() -> Self {
        Self {
            min_connections: 2,
            max_connections: 10,
            connection_timeout: Duration::from_secs(60),
            max_idle_time: Duration::from_secs(600),
            cleanup_interval: Duration::from_secs(120),
        }
    }
}

/// Builder for the connection pool's authoritative configuration.
#[derive(Debug)]
pub struct PoolConfigBuilder(PoolConfig);

impl PoolConfigBuilder {
    #[must_use]
    pub const fn min_connections(mut self, min: usize) -> Self {
        self.0.min_connections = min;
        self
    }

    #[must_use]
    pub const fn max_connections(mut self, max: usize) -> Self {
        self.0.max_connections = max;
        self
    }

    #[must_use]
    pub const fn connection_timeout(mut self, timeout: Duration) -> Self {
        self.0.connection_timeout = timeout;
        self
    }

    #[must_use]
    pub const fn max_idle_time(mut self, idle_time: Duration) -> Self {
        self.0.max_idle_time = idle_time;
        self
    }

    #[must_use]
    pub const fn cleanup_interval(mut self, interval: Duration) -> Self {
        self.0.cleanup_interval = interval;
        self
    }

    /// Builds and validates the configuration.
    ///
    /// # Errors
    /// Returns `OxidbError::Configuration` if capacity is invalid.
    pub fn build(self) -> Result<PoolConfig, OxidbError> {
        self.0.validate()?;
        Ok(self.0)
    }
}

/// Connection ID generator (Single Responsibility Principle)
#[derive(Debug)]
pub struct ConnectionIdGenerator {
    counter: AtomicU64,
}

impl ConnectionIdGenerator {
    #[must_use]
    pub const fn new() -> Self {
        Self { counter: AtomicU64::new(1) }
    }

    pub fn next_id(&self) -> ConnectionId {
        let id = self.counter.fetch_add(1, Ordering::SeqCst);
        ConnectionId::new(id)
    }
}

impl Default for ConnectionIdGenerator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_connection_id_generation() {
        let generator = ConnectionIdGenerator::new();
        let id1 = generator.next_id();
        let id2 = generator.next_id();

        assert_ne!(id1, id2);
        assert_eq!(id1.as_u64(), 1);
        assert_eq!(id2.as_u64(), 2);
    }

    #[test]
    fn test_connection_info_lifecycle() {
        let id = ConnectionId::new(1);
        let mut info = ConnectionInfo::new(id);

        assert_eq!(info.id, id);
        assert_eq!(info.state, ConnectionState::Idle);
        assert_eq!(info.transaction_count, 0);
        assert_eq!(info.query_count, 0);

        info.mark_used();
        assert_eq!(info.query_count, 1);

        info.start_transaction();
        assert_eq!(info.state, ConnectionState::Active);
        assert_eq!(info.transaction_count, 1);

        info.end_transaction();
        assert_eq!(info.state, ConnectionState::Idle);
    }

    #[test]
    fn test_pool_config_validation() {
        // Valid configuration
        let config = PoolConfig::builder().min_connections(5).max_connections(10).build();
        assert!(config.is_ok());

        // Invalid: min > max
        let config = PoolConfig::builder().min_connections(10).max_connections(5).build();
        assert!(config.is_err());

        // Invalid: max = 0
        let config = PoolConfig::builder().max_connections(0).build();
        assert!(config.is_err());
    }

    #[test]
    fn builder_and_pool_defaults_match_and_allow_immediate_checkout() {
        assert_eq!(PoolConfig::builder().build().unwrap(), PoolConfig::default());
        let config = PoolConfig::builder()
            .min_connections(0)
            .max_connections(1)
            .connection_timeout(Duration::ZERO)
            .cleanup_interval(Duration::from_secs(7))
            .build()
            .unwrap();
        assert_eq!(config.connection_timeout, Duration::ZERO);
        assert_eq!(config.cleanup_interval, Duration::from_secs(7));
    }

    #[test]
    fn creation_cancellation_distinguishes_shutdown_and_actual_budget_expiry() {
        let shutdown = AtomicBool::new(false);
        let started = Instant::now();
        let pending = CreationRequest {
            shutdown: &shutdown,
            budget: Some((started, Duration::from_secs(60))),
        };
        let expired =
            CreationRequest { shutdown: &shutdown, budget: Some((started, Duration::ZERO)) };
        let unbounded = CreationRequest { shutdown: &shutdown, budget: None };
        assert_eq!(pending.cancellation(), None);
        assert_eq!(unbounded.cancellation(), None);
        assert_eq!(expired.cancellation(), Some(CreationCancellation::DeadlineExpired));
        shutdown.store(true, Ordering::Release);
        for request in [pending, expired, unbounded] {
            assert_eq!(request.cancellation(), Some(CreationCancellation::PoolClosed));
        }
    }

    #[test]
    fn test_specialized_pool_configs() {
        let high_throughput = PoolConfig::for_high_throughput();
        assert_eq!(high_throughput.min_connections, 20);
        assert_eq!(high_throughput.max_connections, 200);

        let low_resource = PoolConfig::for_low_resource();
        assert_eq!(low_resource.min_connections, 2);
        assert_eq!(low_resource.max_connections, 10);
    }

    #[test]
    fn test_connection_expiration() {
        let id = ConnectionId::new(1);
        let info = ConnectionInfo::new(id);

        // Not expired immediately
        assert!(!info.is_expired(Duration::from_secs(1)));

        // Simulate time passage
        std::thread::sleep(Duration::from_millis(10));
        assert!(info.is_expired(Duration::from_millis(5)));
    }
}
