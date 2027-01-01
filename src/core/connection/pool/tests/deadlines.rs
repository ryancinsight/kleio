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
        assert_eq!(guard.in_use, 1);
        // Model an already validated return, synchronizing the ready publication,
        // notification and clock boundary under the same metadata guard.
        guard.available.push_back(held.connection.take().unwrap());
        guard.in_use -= 1;
        pool.connection_available.notify_one();
        expired.store(true, Ordering::Release);
        drop(guard);
        drop(held);
        assert!(matches!(waiter.join().unwrap(),
            Err(OxidbError::Other(message)) if message == "Timeout waiting for connection"));
    });
    let stats = pool.stats().unwrap();
    assert_eq!((stats.available, stats.in_use, stats.total), (1, 0, 1));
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
            let mut first = true;
            owner.checkout_with_elapsed(Instant::now(), || {
                if first {
                    first = false;
                    // The candidate and reservation are gone, but the
                    // pre-reacquisition observation is still within budget.
                    retry_tx.send(()).unwrap();
                    resume_rx.recv_timeout(timeout).unwrap();
                    Duration::ZERO
                } else {
                    timeout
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
