use super::*;

#[test]
fn failed_return_disposes_outside_mutex_with_slot_reserved() {
    let pool = test_pool_without_cleanup();
    let mut connection = MockConnection::new();
    connection.reset_fails = true;
    let dropped = Arc::new(AtomicBool::new(false));
    let observed = dropped.clone();
    let weak = Arc::downgrade(&pool.inner);
    connection.on_drop = Some(Box::new(move || {
        let owner = weak.upgrade().unwrap();
        let state = owner.try_lock().expect("failed reset disposal must be outside lock");
        assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
        observed.store(true, Ordering::Relaxed);
    }));
    seed_ready(&pool, connection);
    let checked = pool.get_connection().unwrap();
    drop(checked);
    assert!(dropped.load(Ordering::Relaxed));
    assert_eq!(pool.stats().unwrap().total, 0);
}

#[test]
fn failed_return_notifies_every_waiter_that_capacity_is_free() {
    let pool = test_pool_without_cleanup();
    let mut connection = MockConnection::new();
    connection.reset_fails = true;
    seed_ready(&pool, connection);
    let checked = pool.get_connection().unwrap();
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..2 {
            let started = waiting_tx.clone();
            let owner = &pool;
            scope.spawn(move || {
                let state = owner.inner.lock().unwrap();
                assert_eq!(state.in_use, 1);
                started.send(()).unwrap();
                let (state, timeout) = owner
                    .inner
                    .connection_available
                    .wait_timeout_while(state, Duration::from_secs(5), |state| {
                        state.total_connections() == 1
                    })
                    .unwrap();
                assert!(!timeout.timed_out(), "free capacity must wake every waiting observer");
                assert_eq!(state.total_connections(), 0);
            });
        }
        for _ in 0..2 {
            waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        // Each observer signals under the mutex. Reacquire it after both signals
        // so the last observer has entered the condition wait before disposal.
        drop(pool.inner.lock().unwrap());
        drop(checked);
    });
    assert_eq!(pool.stats().unwrap().total, 0);
    pool.add_connection(MockConnection::new()).unwrap();
    drop(pool.get_connection().unwrap());
}

#[test]
#[allow(clippy::panic)]
fn return_validation_mark_and_destructor_panics_release_slot_without_poisoning() {
    for phase in 0..3 {
        let pool = test_pool_without_cleanup();
        pool.add_connection(MockConnection::new()).unwrap();
        let mut checked = pool.get_connection().unwrap();
        let weak = Arc::downgrade(&pool.inner);
        let verify = move || {
            let owner = weak.upgrade().unwrap();
            let state = owner.try_lock().expect("return callback must not hold pool mutex");
            assert_eq!((state.available.len(), state.in_use, state.total_connections()), (0, 1, 1));
            drop(state);
            panic!("synthetic return panic");
        };
        let connection = checked.as_mut().unwrap();
        match phase {
            0 => connection.on_validate = Some(Box::new(verify)),
            1 => connection.on_mark = Some(Box::new(verify)),
            _ => {
                connection.reset_fails = true;
                connection.on_drop = Some(Box::new(verify));
            }
        }
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(checked))).is_err());
        let stats = pool.stats().unwrap();
        assert_eq!((stats.available, stats.in_use, stats.total), (0, 0, 0));
        pool.add_connection(MockConnection::new()).unwrap();
        drop(pool.get_connection().unwrap());
    }
}

#[test]
fn return_resets_without_holding_pool_mutex() {
    let pool = test_pool_without_cleanup();
    let inner = Arc::downgrade(&pool.inner);
    let checked = Arc::new(AtomicBool::new(false));
    let checked_during_reset = Arc::clone(&checked);
    let mut connection = MockConnection::new();
    connection.on_reset = Some(Box::new(move || {
        let inner = inner.upgrade().unwrap();
        let state = inner.try_lock().expect("reset must not hold the pool mutex");
        assert_eq!(state.total_connections(), 1);
        assert_eq!(state.in_use, 1);
        assert!(state.available.is_empty());
        checked_during_reset.store(true, Ordering::Relaxed);
    }));
    seed_ready(&pool, connection);
    drop(pool.get_connection().unwrap());
    assert!(checked.load(Ordering::Relaxed));
    let stats = pool.stats().unwrap();
    assert_eq!((stats.available, stats.in_use), (1, 0));
}

#[test]
#[allow(clippy::panic)] // Inject a failure in external reset code.
fn reset_panic_releases_the_slot_without_poisoning_the_pool() {
    let pool = test_pool_without_cleanup();
    let mut connection = MockConnection::new();
    connection.on_reset = Some(Box::new(|| panic!("simulated reset panic")));
    seed_ready(&pool, connection);
    let checked_out = pool.get_connection().unwrap();
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(checked_out))).is_err());
    assert_eq!(pool.stats().unwrap().total, 0);
    pool.add_connection(MockConnection::new()).unwrap();
    assert!(pool.get_connection().is_ok());
}

#[test]
fn shutdown_wakes_cleanup_before_its_next_interval() {
    let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let pool = ConnectionPool::<RejectFactory>::new(
            PoolConfig {
                min_connections: 0,
                cleanup_interval: Duration::from_secs(60),
                ..PoolConfig::default()
            },
            RejectFactory,
        )
        .unwrap();
        // Give the cleanup thread a chance to park before dropping the pool.
        thread::sleep(Duration::from_millis(40));
        drop(pool);
        stopped_tx.send(()).unwrap();
    });
    stopped_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("shutdown must wake the sleeping cleanup thread");
    worker.join().unwrap();
}

#[test]
fn expired_checkout_does_not_mutate_pool_or_block_immediate_grants() {
    let pool = test_pool_without_cleanup();
    pool.inner.lock().unwrap().config.connection_timeout = Duration::ZERO;
    pool.add_connection(MockConnection::new()).unwrap();
    let first = pool.get_connection().unwrap();
    assert!(matches!(
        pool.get_connection(),
        Err(OxidbError::Other(message)) if message == "Timeout waiting for connection"
    ));
    let busy = pool.stats().unwrap();
    assert_eq!((busy.available, busy.in_use), (0, 1));

    drop(first);
    assert!(pool.get_connection().is_ok());
}

#[test]
fn concurrent_checkout_can_take_returned_connection() {
    let pool = test_pool_without_cleanup();
    pool.inner.lock().unwrap().config.connection_timeout = Duration::from_secs(2);
    pool.add_connection(MockConnection::new()).unwrap();
    let first = pool.get_connection().unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            ready_tx.send(()).unwrap();
            assert!(pool.get_connection().is_ok());
        });
        ready_rx.recv().unwrap();
        drop(first);
    });
    let after = pool.stats().unwrap();
    assert_eq!((after.available, after.in_use), (1, 0));
}
