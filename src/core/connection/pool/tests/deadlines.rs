use super::*;

#[test]
fn resumed_wait_rechecks_budget_before_reserving_a_notified_connection() {
    let pool = test_pool_without_cleanup();
    let timeout = Duration::from_secs(5);
    pool.inner.lock().unwrap().config.connection_timeout = timeout;
    pool.add_connection(MockConnection::new()).unwrap();
    let mut held = pool.get_connection().unwrap();
    let id = held.as_ref().unwrap().connection_id();
    let expired = AtomicBool::new(false);
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let mut first = true;
            pool.checkout_with_elapsed(Instant::now(), || {
                if first {
                    first = false;
                    // The first no-ready budget observation holds metadata.
                    waiting_tx.send(()).unwrap();
                }
                if expired.load(Ordering::Acquire) {
                    timeout
                } else {
                    Duration::ZERO
                }
            })
        });
        waiting_rx.recv_timeout(timeout).unwrap();
        // The waiting caller released metadata into the condition wait.
        // Keep its lease available, then expire its logical clock before
        // allowing the notified caller to reacquire metadata.
        let mut guard = pool.inner.lock().unwrap();
        assert_eq!((guard.in_use, guard.waiters), (1, 1));
        // Model an already validated return, synchronizing the ready publication,
        // notification and clock boundary under the same metadata guard.
        guard.available.push_back(held.connection.take().unwrap());
        guard.in_use -= 1;
        pool.inner.connection_available.notify_one();
        expired.store(true, Ordering::Release);
        drop(guard);
        drop(held);
        assert!(matches!(waiter.join().unwrap(),
            Err(OxidbError::Other(message)) if message == "Timeout waiting for connection"));
    });
    let stats = pool.stats().unwrap();
    assert_eq!((stats.available, stats.in_use, stats.total), (1, 0, 1));
    assert_eq!(pool.inner.lock().unwrap().waiters, 0);
    let next = pool.get_connection().unwrap();
    assert_eq!(next.as_ref().unwrap().connection_id(), id);
}

#[test]
fn resumed_invalid_retry_rechecks_budget_when_metadata_is_reacquired() {
    let pool = test_pool_without_cleanup();
    let timeout = Duration::from_secs(5);
    pool.inner.lock().unwrap().config.connection_timeout = timeout;
    let invalid = MockConnection::new();
    invalid.invalidate();
    seed_ready(&pool, invalid);
    let replacement = MockConnection::new();
    let id = replacement.connection_id();
    let (retry_tx, retry_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let owner = &pool;
        let waiter = scope.spawn(move || {
            let mut checks = 0;
            owner.checkout_with_elapsed(Instant::now(), || {
                checks += 1;
                match checks {
                    1 => Duration::ZERO,
                    2 => {
                        // The candidate and reservation are gone, but the
                        // pre-reacquisition observation is still within budget.
                        retry_tx.send(()).unwrap();
                        resume_rx.recv_timeout(timeout).unwrap();
                        Duration::ZERO
                    }
                    _ => timeout,
                }
            })
        });
        retry_rx.recv_timeout(timeout).unwrap();
        let mut guard = pool.inner.lock().unwrap();
        assert_eq!((guard.available.len(), guard.in_use), (0, 0));
        guard.available.push_back(replacement);
        resume_tx.send(()).unwrap();
        drop(guard);
        assert!(matches!(waiter.join().unwrap(),
            Err(OxidbError::Other(message)) if message == "Timeout waiting for connection"));
    });
    assert_eq!(pool.stats().unwrap().available, 1);
    assert_eq!(pool.get_connection().unwrap().as_ref().unwrap().connection_id(), id);
}

#[test]
fn expiration_hands_a_ready_notification_to_the_other_live_waiter() {
    let pool = test_pool_without_cleanup();
    let timeout = Duration::from_secs(2);
    pool.inner.lock().unwrap().config.connection_timeout = timeout;
    pool.add_connection(MockConnection::new()).unwrap();
    let mut held = pool.get_connection().unwrap();
    let id = held.as_ref().unwrap().connection_id();
    let expired = AtomicBool::new(false);
    let published = AtomicBool::new(false);
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let mut waiters = Vec::new();
        for _ in 0..2 {
            let waiting = waiting_tx.clone();
            let owner = &pool;
            let selected = &expired;
            let ready = &published;
            waiters.push(scope.spawn(move || {
                let mut first = true;
                let result = owner.checkout_with_elapsed(Instant::now(), || {
                    if first {
                        first = false;
                        waiting.send(()).unwrap();
                        Duration::ZERO
                    } else if ready.load(Ordering::Acquire)
                        && !selected.swap(true, Ordering::AcqRel)
                    {
                        // Whichever waiter is selected first has expired.
                        timeout
                    } else {
                        Duration::ZERO
                    }
                });
                let notifications =
                    super::super::checkout::TIMEOUT_HANDOFFS.with(|count| count.get());
                (result, notifications)
            }));
        }
        for _ in 0..2 {
            waiting_rx.recv_timeout(timeout).unwrap();
        }
        // Both signaled under metadata. A permissible prepublication spurious
        // wake must not consume the synthetic deadline. Publish ready state and
        // mark its clock boundary together under the same guard.
        let mut guard = pool.inner.lock().unwrap();
        assert_eq!((guard.in_use, guard.waiters), (1, 2));
        guard.available.push_back(held.connection.take().unwrap());
        guard.in_use -= 1;
        published.store(true, Ordering::Release);
        pool.inner.connection_available.notify_one();
        drop(guard);
        drop(held);
        let mut timed_out = 0;
        let mut checked_out = 0;
        for waiter in waiters {
            let (result, notifications) = waiter.join().unwrap();
            match result {
                Ok(lease) => {
                    assert_eq!(lease.as_ref().unwrap().connection_id(), id);
                    assert_eq!(notifications, 0);
                    checked_out += 1;
                }
                Err(OxidbError::Other(message)) => {
                    assert_eq!(message, "Timeout waiting for connection");
                    assert_eq!(
                        notifications, 1,
                        "expired observer must hand off the ready notification"
                    );
                    timed_out += 1;
                }
                Err(error) => {
                    assert!(matches!(error, OxidbError::Other(_)), "unexpected checkout error")
                }
            }
        }
        assert_eq!((timed_out, checked_out), (1, 1));
    });
    assert_eq!(pool.stats().unwrap().available, 1);
    assert_eq!(pool.inner.lock().unwrap().waiters, 0);
}

#[test]
fn initial_positive_budget_expiry_does_not_reserve_ready_but_zero_allows_it() {
    let pool = test_pool_without_cleanup();
    let timeout = Duration::from_secs(2);
    pool.inner.lock().unwrap().config.connection_timeout = timeout;
    pool.add_connection(MockConnection::new()).unwrap();
    assert!(matches!(pool.checkout_with_elapsed(Instant::now(), || timeout),
        Err(OxidbError::Other(message)) if message == "Timeout waiting for connection"));
    assert_eq!(pool.stats().unwrap().available, 1);
    pool.inner.lock().unwrap().config.connection_timeout = Duration::ZERO;
    let lease = pool.checkout_with_elapsed(Instant::now(), || timeout).unwrap();
    assert!(lease.as_ref().unwrap().is_valid());
}

#[test]
fn ready_deadline_comparison_preserves_nanoseconds_and_full_duration_range() {
    let pool = test_pool_without_cleanup();
    let id = MockConnection::new();
    let expected = id.connection_id();
    seed_ready(&pool, id);
    pool.inner.lock().unwrap().config.connection_timeout = Duration::MAX;
    let lease = pool
        .checkout_with_elapsed(Instant::now(), || Duration::MAX - Duration::from_nanos(1))
        .unwrap();
    assert_eq!(lease.as_ref().unwrap().connection_id(), expected);
    drop(lease);
    assert!(matches!(pool.checkout_with_elapsed(Instant::now(), || Duration::MAX),
        Err(OxidbError::Other(message)) if message == "Timeout waiting for connection"));
    pool.inner.lock().unwrap().config.connection_timeout = Duration::from_nanos(1);
    assert!(matches!(pool.checkout_with_elapsed(Instant::now(), || Duration::MAX),
        Err(OxidbError::Other(message)) if message == "Timeout waiting for connection"));
    let stats = pool.stats().unwrap();
    assert_eq!((stats.available, stats.in_use, stats.total), (1, 0, 1));
    let lease = pool.checkout_with_elapsed(Instant::now(), || Duration::ZERO).unwrap();
    assert_eq!(lease.as_ref().unwrap().connection_id(), expected);
}
