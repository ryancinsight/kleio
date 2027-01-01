use super::*;

#[test]
fn test_pool_creation() {
    let config = PoolConfig { min_connections: 0, ..PoolConfig::default() };
    let pool: ConnectionPool<RejectFactory> = ConnectionPool::new(config, RejectFactory).unwrap();
    let stats = pool.stats().unwrap();

    assert_eq!(stats.available, 0);
    assert_eq!(stats.in_use, 0);
    assert_eq!(stats.total, 0);
}

#[test]
fn manual_admission_keeps_capacity_reserved_and_publishes_only_after_reset() {
    let pool = test_pool_without_cleanup();
    pool.inner.lock().unwrap().config.connection_timeout = Duration::ZERO;
    let weak = Arc::downgrade(&pool.inner);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release = Mutex::new(release_rx);
    let mut connection = MockConnection::new();
    connection.on_reset = Some(Box::new(move || {
        let owner = weak.upgrade().unwrap();
        let state = owner.try_lock().expect("manual reset must not own metadata");
        assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
        drop(state);
        entered_tx.send(()).unwrap();
        release.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
    }));
    thread::scope(|scope| {
        let adding = scope.spawn(|| pool.add_connection(connection));
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let reserved = pool.stats().unwrap();
        let other_add = pool.add_connection(MockConnection::new()).is_err();
        let checkout = pool.get_connection().is_err();
        release_tx.send(()).unwrap();
        assert_eq!((reserved.available, reserved.in_use, reserved.total), (0, 1, 1));
        assert!(other_add && checkout);
        adding.join().unwrap().unwrap();
    });
    let checked = pool.get_connection().unwrap();
    assert_eq!(checked.as_ref().unwrap().reset_count.load(Ordering::Relaxed), 1);
    drop(checked);
    assert_eq!(pool.stats().unwrap().available, 1);
}

#[test]
#[allow(clippy::panic)]
fn failed_invalid_and_panicking_manual_admissions_leave_no_ready_entry() {
    for phase in 0..5 {
        let pool = test_pool_without_cleanup();
        let weak = Arc::downgrade(&pool.inner);
        let mut connection = MockConnection::new();
        let observed = Arc::new(AtomicBool::new(false));
        let after = observed.clone();
        connection.on_drop = Some(Box::new(move || {
            let owner = weak.upgrade().unwrap();
            let state = owner.try_lock().expect("manual disposal must not own metadata");
            assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
            after.store(true, Ordering::Relaxed);
        }));
        match phase {
            0 => connection.reset_fails = true,
            1 => connection.invalidate(),
            2 => connection.on_reset = Some(Box::new(|| panic!("reset panic"))),
            3 => connection.on_validate = Some(Box::new(|| panic!("validation panic"))),
            _ => connection.on_mark = Some(Box::new(|| panic!("mark panic"))),
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.add_connection(connection)
        }));
        let expected = [
            "synthetic reset failure",
            "Manually added connection is invalid",
            "reset panic",
            "validation panic",
            "mark panic",
        ][phase];
        if phase < 2 {
            assert!(matches!(result, Ok(Err(OxidbError::Other(message))) if message == expected));
        } else {
            assert_panic_payload(&result, expected);
        }
        assert!(observed.load(Ordering::Relaxed));
        let stats = pool.stats().unwrap();
        assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
        pool.add_connection(MockConnection::new()).unwrap();
        drop(pool.get_connection().unwrap());
    }
}

#[test]
#[allow(clippy::panic)]
fn manual_admission_reports_failed_publication_on_poisoned_metadata() {
    let pool = test_pool_without_cleanup();
    let weak = Arc::downgrade(&pool.inner);
    let mut connection = MockConnection::new();
    let observed = Arc::new(AtomicBool::new(false));
    connection.on_mark = Some(Box::new(move || {
        let owner = weak.upgrade().unwrap();
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let state = owner.lock().unwrap();
            assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
            panic!("inject metadata poison between validation and publication");
        }))
        .is_err());
    }));
    let weak = Arc::downgrade(&pool.inner);
    let dropped = observed.clone();
    connection.on_drop = Some(Box::new(move || {
        let owner = weak.upgrade().unwrap();
        match owner.try_lock() {
            Err(std::sync::TryLockError::Poisoned(error)) => {
                assert!(error.into_inner().available.is_empty());
            }
            _ => panic!("candidate disposal must observe poisoned metadata outside the lock"),
        }
        dropped.store(true, Ordering::Relaxed);
    }));
    assert!(
        pool.add_connection(connection).is_err(),
        "publication failure must not report success"
    );
    assert!(observed.load(Ordering::Relaxed));
    assert!(pool.inner.is_poisoned());
    assert!(pool.stats().is_err());
}

#[test]
fn test_add_connection() {
    let config = PoolConfig { min_connections: 0, ..PoolConfig::default() };
    let pool = ConnectionPool::new(config, RejectFactory).unwrap();
    let connection = MockConnection::new();

    pool.add_connection(connection).unwrap();
    let stats = pool.stats().unwrap();

    assert_eq!(stats.available, 1);
    assert_eq!(stats.total, 1);
}

#[test]
fn test_connection_return() {
    let config = PoolConfig { min_connections: 0, ..PoolConfig::default() };
    let pool = ConnectionPool::new(config, RejectFactory).unwrap();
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
