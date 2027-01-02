use super::*;

// This library-test binary forbids unsafe code. Use the same Mnemosyne
// allocator provider as the integration-test harness without importing its
// integration-only raw realloc self-test.
#[cfg(target_vendor = "apple")]
#[global_allocator]
static ALLOCATOR: mnemosyne::counting::AttemptAllocator<std::alloc::System> =
    mnemosyne::counting::AttemptAllocator::new(std::alloc::System);

#[cfg(target_vendor = "apple")]
#[test]
fn first_actual_condition_wait_uses_constructor_owned_storage() {
    let pool = test_pool_without_cleanup();
    pool.add_connection(MockConnection::new()).unwrap();
    let held = pool.get_connection().unwrap();
    let id = held.as_ref().unwrap().connection_id();
    let announced = AtomicBool::new(false);
    let timeout = Duration::from_secs(5);
    thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let started = Instant::now();
            mnemosyne::counting::measure_attempts(|| {
                pool.checkout_with_elapsed(started, || {
                    // The observation runs under metadata, before entering
                    // the first wait. A release flag avoids allocating a channel.
                    announced.store(true, Ordering::Release);
                    started.elapsed()
                })
            })
        });
        let start = Instant::now();
        while !announced.load(Ordering::Acquire) {
            assert!(start.elapsed() < timeout, "waiter did not reach metadata");
            thread::yield_now();
        }
        {
            // The waiter held this guard when it announced. Reacquiring it
            // with the slot still held establishes a real registered wait;
            // uncontended execution cannot accidentally satisfy the budget.
            let state = pool.inner.lock().unwrap();
            assert_eq!((state.available.len(), state.in_use, state.waiters), (0, 1, 1));
        }
        drop(held);
        let (result, measured) = waiter.join().unwrap();
        let lease = result.unwrap();
        assert_eq!(lease.as_ref().unwrap().connection_id(), id);
        let measured = measured.expect("allocation request total overflowed usize");
        assert_eq!(
            (measured.operations(), measured.requested_bytes),
            (0, 0),
            "first condition wait allocated after construction"
        );
        drop(lease);
    });
    let state = pool.inner.lock().unwrap();
    assert_eq!((state.available.len(), state.in_use, state.waiters), (1, 0, 0));
}

fn notifications() -> usize {
    super::super::wait::READY_NOTIFICATIONS.with(|count| count.get())
}

#[test]
fn uncontended_ready_returns_never_notify_the_condition_variable() {
    let pool = test_pool_without_cleanup();
    let before = notifications();
    pool.add_connection(MockConnection::new()).unwrap();
    let id = pool.get_connection().unwrap().as_ref().unwrap().connection_id();
    for _ in 0..8 {
        let lease = pool.get_connection().unwrap();
        assert_eq!(lease.as_ref().unwrap().connection_id(), id);
        drop(lease);
        assert_eq!(notifications(), before);
    }
    let state = pool.inner.lock().unwrap();
    assert_eq!((state.available.len(), state.in_use, state.waiters), (1, 0, 0));
}

#[test]
fn registered_waiter_receives_exactly_one_ready_return_notification() {
    let pool = test_pool_without_cleanup();
    let timeout = Duration::from_secs(5);
    pool.inner.lock().unwrap().config.connection_timeout = timeout;
    pool.add_connection(MockConnection::new()).unwrap();
    let held = pool.get_connection().unwrap();
    let id = held.as_ref().unwrap().connection_id();
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let started = Instant::now();
            let mut first = true;
            pool.checkout_with_elapsed(started, || {
                if first {
                    first = false;
                    waiting_tx.send(()).unwrap();
                }
                started.elapsed()
            })
        });
        waiting_rx.recv_timeout(timeout).unwrap();
        // The observer announced under metadata; reacquiring proves the actual
        // condition wait began and no pending count can be lost at publication.
        let state = pool.inner.lock().unwrap();
        assert_eq!((state.available.len(), state.in_use, state.waiters), (0, 1, 1));
        drop(state);
        let before = notifications();
        drop(held);
        assert_eq!(notifications(), before + 1);
        let lease = waiter.join().unwrap().unwrap();
        assert_eq!(lease.as_ref().unwrap().connection_id(), id);
        drop(lease);
        assert_eq!(notifications(), before + 1);
    });
    let state = pool.inner.lock().unwrap();
    assert_eq!((state.available.len(), state.in_use, state.waiters), (1, 0, 0));
}

#[test]
fn counted_zero_timeout_and_overflow_preserve_waiter_accounting() {
    let pool = test_pool_without_cleanup();
    let state = pool.inner.lock().unwrap();
    let (mut state, timed) =
        pool.inner.wait_timeout_while(state, Duration::ZERO, |_| true).unwrap();
    assert!(timed.timed_out());
    assert_eq!(state.waiters, 0);
    // Synthetic unreachable counter boundary: do not permit a wrap or wait.
    state.waiters = usize::MAX;
    assert!(matches!(
        pool.inner.wait_timeout(state, Duration::ZERO),
        Err(OxidbError::Other(message)) if message == "Pool waiter count overflow"
    ));
    let mut state = pool.inner.lock().unwrap();
    assert_eq!(state.waiters, usize::MAX);
    state.waiters = 0;
}

#[test]
#[allow(clippy::panic)] // Inject a poisoned metadata guard without changing logical pool contents.
fn condition_wait_poison_decrements_count_but_does_not_recover_pool() {
    let pool = test_pool_without_cleanup();
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let state = pool.inner.lock().unwrap();
            waiting_tx.send(()).unwrap();
            matches!(
                pool.inner.wait_timeout_while(state, Duration::from_secs(5), |_| true),
                Err(OxidbError::Other(message)) if message.contains("Failed to wait for connection")
            )
        });
        waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let state = pool.inner.lock().unwrap();
            assert_eq!(state.waiters, 1);
            panic!("injected wait metadata poison");
        }));
        assert_panic_payload(&panic, "injected wait metadata poison");
        pool.inner.connection_available.notify_all();
        assert!(waiter.join().unwrap());
    });
    let Err(error) = pool.inner.lock() else { panic!("metadata unexpectedly recovered") };
    let state = error.into_inner();
    assert_eq!((state.available.len(), state.in_use, state.waiters), (0, 0, 0));
    drop(state);
    assert!(pool.stats().is_err());
}
