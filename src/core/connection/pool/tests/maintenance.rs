use super::*;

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
                    0 => return Err(OxidbError::Other("synthetic initialization error".into())),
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
            assert_panic_payload(&result, "synthetic initialization panic");
        } else {
            let expected = if phase == 0 {
                "synthetic initialization error"
            } else {
                "Factory returned an invalid connection"
            };
            assert!(matches!(result, Ok(Err(OxidbError::Other(message))) if message == expected));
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
    let factory =
        TestFactory(move |_: CreationRequest<'_>| match calls.fetch_add(1, Ordering::Relaxed) {
            0 => Err(OxidbError::Other("synthetic maintenance creation failure".into())),
            1 => panic!("synthetic maintenance creation panic"),
            2 => {
                let connection = MockConnection::new();
                connection.invalidate();
                Ok(connection)
            }
            _ => Ok(MockConnection::new()),
        });
    let pool = ConnectionPool::new(
        PoolConfig { min_connections: 0, max_connections: 1, ..PoolConfig::default() },
        factory,
    )
    .unwrap();
    pool.inner.lock().unwrap().config.min_connections = 1;
    for (phase, expected) in [
        "synthetic maintenance creation failure",
        "synthetic maintenance creation panic",
        "Factory returned an invalid connection",
    ]
    .into_iter()
    .enumerate()
    {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            replenish_minimum(&pool.inner, &pool.connection_available, &pool.control)
        }));
        if phase == 1 {
            assert_panic_payload(&result, expected);
        } else {
            assert!(matches!(result, Ok(Err(OxidbError::Other(message))) if message == expected));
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
