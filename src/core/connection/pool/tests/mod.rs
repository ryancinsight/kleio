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

// Distinguish the injected callback panic from an unrelated assertion failure.
fn assert_panic_payload<T>(result: &std::thread::Result<T>, expected: &str) {
    assert_eq!(
        result.as_ref().err().and_then(|payload| payload.downcast_ref::<&str>()).copied(),
        Some(expected)
    );
}

mod checkout;
mod deadlines;
mod factory;
mod maintenance;
mod manual;
mod returning;
mod shutdown;
