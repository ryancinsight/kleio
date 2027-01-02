use super::*;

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
    let id = first.as_ref().unwrap().connection_id();
    assert!(matches!(pool.get_connection(), Err(OxidbError::Other(message))
        if message == "Timeout waiting for connection"));
    drop(first);
    let recovered = pool.get_connection().unwrap();
    assert_eq!(recovered.as_ref().unwrap().connection_id(), id);
}

#[test]
fn factory_creates_first_connection_and_warm_reuse_does_not_create() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let factory = TestFactory(move |_: CreationRequest<'_>| {
        observed.fetch_add(1, Ordering::Relaxed);
        Ok(MockConnection::new())
    });
    let pool =
        ConnectionPool::new(PoolConfig { min_connections: 0, ..PoolConfig::default() }, factory)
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
    let factory =
        TestFactory(move |_: CreationRequest<'_>| match calls.fetch_add(1, Ordering::Relaxed) {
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
        });
    let config = PoolConfig { min_connections: 0, max_connections: 1, ..PoolConfig::default() };
    let pool = ConnectionPool::new(config, factory).unwrap();
    for (index, expected) in [
        "synthetic creation failure",
        "synthetic creation panic",
        "Factory returned an invalid connection",
        "synthetic mark panic",
    ]
    .into_iter()
    .enumerate()
    {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pool.get_connection()));
        if index % 2 == 1 {
            assert_panic_payload(&result, expected);
        } else {
            assert!(matches!(result, Ok(Err(OxidbError::Other(message))) if message == expected));
        }
        let stats = pool.stats().expect("factory failure must not poison pool");
        assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
    }
    drop(pool.get_connection().unwrap());
    assert_eq!(pool.stats().unwrap().available, 1);
}

#[test]
#[allow(clippy::panic)]
fn capacity_one_reserves_creation_through_late_success_error_and_panic() {
    for phase in 0..3 {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (expired_tx, expired_rx) = std::sync::mpsc::channel();
        let release = Mutex::new(release_rx);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let factory = TestFactory(move |request: CreationRequest<'_>| {
            if observed.fetch_add(1, Ordering::Relaxed) == 0 {
                entered_tx.send(()).unwrap();
                let release = release.lock().unwrap();
                // Observe A's own deadline, not another caller's OS wait result.
                // Early platform timer returns simply recheck the monotonic budget.
                loop {
                    match request.cancellation() {
                        Some(CreationCancellation::DeadlineExpired) => break,
                        Some(CreationCancellation::PoolClosed) => {
                            panic!("pool closed before release")
                        }
                        None => assert_eq!(
                            release.recv_timeout(request.remaining().unwrap()),
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                        ),
                    }
                }
                expired_tx.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(request.cancellation(), Some(CreationCancellation::DeadlineExpired));
                match phase {
                    0 => {}
                    1 => return Err(OxidbError::Other("synthetic late creation error".into())),
                    _ => panic!("synthetic late creation panic"),
                }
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
        let result = thread::scope(|scope| {
            let first = scope.spawn(|| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pool.get_connection()))
            });
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let reserved = pool.stats().expect("factory must not hold the pool lock");
            assert_eq!((reserved.available, reserved.in_use, reserved.total), (0, 1, 1));
            pool.inner.lock().unwrap().config.min_connections = 1;
            replenish_minimum(&pool.inner, &pool.control).unwrap();
            let rejected = matches!(pool.add_connection(MockConnection::new()),
                Err(OxidbError::Other(message)) if message == "Pool is at maximum capacity");
            // B starts after A and expires while A still owns its slot.
            let b_timed_out = matches!(pool.get_connection(),
                Err(OxidbError::Other(message)) if message == "Timeout waiting for connection");
            let reserved = pool.stats().unwrap();
            let attempts = calls.load(Ordering::Relaxed);
            expired_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            // The factory confirms its own expiry while still owning the slot.
            let expired = pool.stats().unwrap();
            assert_eq!((expired.available, expired.in_use, expired.total), (0, 1, 1));
            release_tx.send(()).unwrap();
            assert!(rejected);
            assert!(b_timed_out);
            assert_eq!(attempts, 1, "second factory started while capacity was reserved");
            assert_eq!((reserved.available, reserved.in_use, reserved.total), (0, 1, 1));
            first.join().unwrap()
        });
        match phase {
            0 => assert!(matches!(result, Ok(Err(OxidbError::Other(message)))
                if message == "Timeout waiting for connection")),
            1 => assert!(matches!(result, Ok(Err(OxidbError::Other(message)))
                if message == "synthetic late creation error")),
            _ => assert_panic_payload(&result, "synthetic late creation panic"),
        }
        let available = pool.stats().unwrap();
        let ready = usize::from(phase == 0);
        assert_eq!((available.available, available.in_use, available.total), (ready, 0, ready));
        drop(pool.get_connection().unwrap());
        assert_eq!(pool.stats().unwrap().total, 1);
        assert_eq!(calls.load(Ordering::Relaxed), if phase == 0 { 1 } else { 2 });
    }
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
