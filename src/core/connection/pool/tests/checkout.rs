use super::*;

#[test]
fn checkout_validation_and_mark_are_reserved_without_pool_mutex() {
    let pool = test_pool_without_cleanup();
    let verify = || {
        let weak = Arc::downgrade(&pool.inner);
        Box::new(move || {
            let owner = weak.upgrade().unwrap();
            let state = owner.try_lock().expect("checkout callback must not own the mutex");
            assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
        }) as Box<dyn Fn() + Send + Sync>
    };
    let mut connection = MockConnection::new();
    connection.on_validate = Some(verify());
    connection.on_mark = Some(verify());
    seed_ready(&pool, connection);
    drop(pool.get_connection().unwrap());
    assert_eq!(pool.stats().unwrap().available, 1);
}

#[test]
#[allow(clippy::panic)]
fn checkout_callback_panics_release_reservation_without_poisoning() {
    for validate in [true, false] {
        let pool = test_pool_without_cleanup();
        let mut connection = MockConnection::new();
        let panic_callback = Box::new(|| panic!("synthetic checkout callback panic"));
        if validate {
            connection.on_validate = Some(panic_callback);
        } else {
            connection.on_mark = Some(panic_callback);
        }
        seed_ready(&pool, connection);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pool.get_connection()))
            .is_err());
        let stats = pool.stats().expect("callback must not poison the pool");
        assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
        pool.add_connection(MockConnection::new()).unwrap();
        drop(pool.get_connection().unwrap());
        assert_eq!(pool.stats().unwrap().available, 1);
    }
}

#[test]
#[allow(clippy::panic)]
fn invalid_checkout_disposal_panic_keeps_reserved_slot_until_unwind() {
    let pool = test_pool_without_cleanup();
    let mut connection = MockConnection::new();
    connection.invalidate();
    let weak = Arc::downgrade(&pool.inner);
    connection.on_drop = Some(Box::new(move || {
        let owner = weak.upgrade().unwrap();
        let state = owner.try_lock().expect("disposal must not own pool mutex");
        assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
        drop(state);
        panic!("synthetic destructor panic");
    }));
    seed_ready(&pool, connection);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pool.get_connection())).is_err()
    );
    let stats = pool.stats().expect("destructor must not poison pool");
    assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
    pool.add_connection(MockConnection::new()).unwrap();
    drop(pool.get_connection().unwrap());
}

#[test]
fn checkout_in_progress_reserves_only_its_own_slot_and_other_checkout_proceeds() {
    let pool = test_pool_capacity(2);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release = Mutex::new(release_rx);
    let mut first = MockConnection::new();
    first.on_validate = Some(Box::new(move || {
        entered_tx.send(()).unwrap();
        release.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
    }));
    seed_ready(&pool, first);
    pool.add_connection(MockConnection::new()).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut checked = pool.get_connection().unwrap();
            checked.as_mut().unwrap().on_validate = None;
            drop(checked);
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let state = pool.inner.try_lock().expect("validation must not block unrelated metadata");
        assert_eq!((state.available.len(), state.in_use, state.total_connections()), (1, 1, 2));
        drop(state);
        assert!(pool.add_connection(MockConnection::new()).is_err());
        let other = pool.get_connection().unwrap();
        assert_eq!(pool.stats().unwrap().in_use, 2);
        release_tx.send(()).unwrap();
        drop(other);
    });
    let stats = pool.stats().unwrap();
    assert_eq!((stats.available, stats.in_use, stats.total), (2, 0, 2));
}

#[test]
fn invalid_checkout_disposal_holds_capacity_and_releases_it_after_drop() {
    let pool = test_pool_without_cleanup();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mut connection = MockConnection::new();
    connection.invalidate();
    let release = Mutex::new(release_rx);
    connection.on_drop = Some(Box::new(move || {
        entered_tx.send(()).unwrap();
        release.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
    }));
    seed_ready(&pool, connection);
    thread::scope(|scope| {
        let checking = scope.spawn(|| pool.get_connection().is_err());
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let state = pool.inner.try_lock().expect("disposal must not hold the mutex");
        assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
        drop(state);
        assert!(pool.add_connection(MockConnection::new()).is_err());
        release_tx.send(()).unwrap();
        assert!(checking.join().unwrap());
    });
    assert_eq!(pool.stats().unwrap().total, 0);
    pool.add_connection(MockConnection::new()).unwrap();
    drop(pool.get_connection().unwrap());
}

#[test]
fn expired_retry_budget_does_not_restart_after_invalid_candidate() {
    let pool = test_pool_capacity(2);
    pool.inner.lock().unwrap().config.connection_timeout = Duration::ZERO;
    let invalid = MockConnection::new();
    invalid.invalidate();
    seed_ready(&pool, invalid);
    pool.add_connection(MockConnection::new()).unwrap();
    assert!(
        matches!(pool.get_connection(), Err(OxidbError::Other(message)) if message == "Timeout waiting for connection")
    );
    let stats = pool.stats().unwrap();
    assert_eq!((stats.available, stats.in_use, stats.total), (1, 0, 1));
    drop(pool.get_connection().unwrap());
}

#[test]
#[allow(clippy::panic)]
fn cleanup_callback_panics_release_slots_and_preserve_healthy_connection() {
    let pool = test_pool_capacity(4);
    let checked = Arc::new(AtomicUsize::new(0));
    let verify = || {
        let weak = Arc::downgrade(&pool.inner);
        let observed = checked.clone();
        move || {
            let owner = weak.upgrade().unwrap();
            let state = owner.try_lock().expect("cleanup callback must not hold pool mutex");
            assert_eq!(state.in_use, 1);
            assert!(state.total_connections() <= state.config.max_connections);
            observed.fetch_add(1, Ordering::Relaxed);
        }
    };
    let mut validate_panics = MockConnection::new();
    let check = verify();
    validate_panics.on_validate = Some(Box::new(move || {
        check();
        panic!("validate panic");
    }));
    let mut timestamp_panics = MockConnection::new();
    let check = verify();
    timestamp_panics.on_last_used = Some(Box::new(move || {
        check();
        panic!("timestamp panic");
    }));
    let mut invalid = MockConnection::new();
    invalid.invalidate();
    let check = verify();
    invalid.on_drop = Some(Box::new(move || {
        check();
        panic!("drop panic");
    }));
    let mut healthy = MockConnection::new();
    let time = healthy.last_used;
    healthy.on_last_used = Some(Box::new(verify()));
    healthy.on_validate = Some(Box::new(verify()));
    for connection in [validate_panics, timestamp_panics, invalid, healthy] {
        seed_ready(&pool, connection);
    }
    cleanup_idle_connections(&pool.inner, &pool.connection_available);
    let state = pool.inner.lock().unwrap();
    assert_eq!((state.available.len(), state.in_use, state.total_connections()), (1, 0, 1));
    assert_eq!(checked.load(Ordering::Relaxed), 5);
    let ready = state.available.front().unwrap();
    assert_eq!(ready.last_used, time);
    assert_eq!(ready.reset_count.load(Ordering::Relaxed), 0);
    drop(state);
    cleanup_idle_connections(&pool.inner, &pool.connection_available);
    assert_eq!(checked.load(Ordering::Relaxed), 7);
    let stats = pool.stats().unwrap();
    assert_eq!((stats.available, stats.in_use, stats.total), (1, 0, 1));
}

#[test]
fn cleanup_expired_disposal_is_outside_metadata_and_removes_only_expired() {
    let pool = test_pool_capacity(2);
    pool.inner.lock().unwrap().config.max_idle_time = Duration::from_secs(60);
    let mut expired = MockConnection::new();
    expired.last_used -= Duration::from_secs(120);
    let weak = Arc::downgrade(&pool.inner);
    let dropped = Arc::new(AtomicBool::new(false));
    let observed = dropped.clone();
    expired.on_drop = Some(Box::new(move || {
        let owner = weak.upgrade().unwrap();
        let state = owner.try_lock().expect("expired disposal must not hold pool mutex");
        assert_eq!((state.available.len(), state.in_use, state.total_connections()), (1, 1, 2));
        observed.store(true, Ordering::Relaxed);
    }));
    let healthy = MockConnection::new();
    let id = healthy.id;
    seed_ready(&pool, expired);
    seed_ready(&pool, healthy);
    cleanup_idle_connections(&pool.inner, &pool.connection_available);
    assert!(dropped.load(Ordering::Relaxed));
    let state = pool.inner.lock().unwrap();
    assert_eq!((state.available.len(), state.in_use, state.total_connections()), (1, 0, 1));
    assert_eq!(state.available.front().unwrap().id, id);
}
