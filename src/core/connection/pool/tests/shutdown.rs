use super::*;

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
            let (state, timeout) = pool.inner.connection_available.wait_timeout_while(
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
    let (state, timeout) = metadata
        .connection_available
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
        assert!(request.remaining().unwrap() <= Duration::from_millis(250));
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
        .inner
        .connection_available
        .wait_timeout_while(state, Duration::from_secs(5), |state| state.in_use != 0)
        .unwrap();
    assert!(!timeout.timed_out());
    assert!(state.closed);
    assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 0, 0));
}

#[test]
fn checked_out_lease_has_one_weak_shared_owner_and_disposes_after_pool_drop() {
    let pool = test_pool_without_cleanup();
    let resets = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let mut connection = MockConnection::new();
    let observed = resets.clone();
    connection.on_reset = Some(Box::new(move || {
        observed.fetch_add(1, Ordering::Relaxed);
    }));
    let observed = drops.clone();
    connection.on_drop = Some(Box::new(move || {
        observed.fetch_add(1, Ordering::Relaxed);
    }));
    seed_ready(&pool, connection);
    assert_eq!(Arc::strong_count(&pool.inner), 1);
    assert_eq!(Arc::weak_count(&pool.inner), 0);
    let lease = pool.get_connection().unwrap();
    assert_eq!(Arc::strong_count(&pool.inner), 1);
    assert_eq!(Arc::weak_count(&pool.inner), 1);
    let witness = Arc::downgrade(&pool.inner);
    assert!(Weak::ptr_eq(&lease.pool_inner, &witness));
    drop(pool);
    assert!(witness.upgrade().is_none());
    assert!(lease.as_ref().unwrap().is_valid());
    assert_eq!(drops.load(Ordering::Relaxed), 0);
    drop(lease);
    assert_eq!(resets.load(Ordering::Relaxed), 0);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}
