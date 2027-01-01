use super::*;

#[test]
fn test_connection_id_generation() {
    let generator = ConnectionIdGenerator::new();
    let id1 = generator.next_id();
    let id2 = generator.next_id();

    assert_ne!(id1, id2);
    assert_eq!(id1.as_u64(), 1);
    assert_eq!(id2.as_u64(), 2);
}

#[test]
fn test_connection_info_lifecycle() {
    let id = ConnectionId::new(1);
    let mut info = ConnectionInfo::new(id);

    assert_eq!(info.id, id);
    assert_eq!(info.state, ConnectionState::Idle);
    assert_eq!(info.transaction_count, 0);
    assert_eq!(info.query_count, 0);

    info.mark_used();
    assert_eq!(info.query_count, 1);

    info.start_transaction();
    assert_eq!(info.state, ConnectionState::Active);
    assert_eq!(info.transaction_count, 1);

    info.end_transaction();
    assert_eq!(info.state, ConnectionState::Idle);
}

#[test]
fn test_pool_config_validation() {
    // Valid configuration
    let config = PoolConfig::builder().min_connections(5).max_connections(10).build();
    assert!(config.is_ok());

    // Invalid: min > max
    let config = PoolConfig::builder().min_connections(10).max_connections(5).build();
    assert!(config.is_err());

    // Invalid: max = 0
    let config = PoolConfig::builder().max_connections(0).build();
    assert!(config.is_err());
}

#[test]
fn builder_and_pool_defaults_match_and_allow_immediate_checkout() {
    assert_eq!(PoolConfig::builder().build().unwrap(), PoolConfig::default());
    let config = PoolConfig::builder()
        .min_connections(0)
        .max_connections(1)
        .connection_timeout(Duration::ZERO)
        .cleanup_interval(Duration::from_secs(7))
        .build()
        .unwrap();
    assert_eq!(config.connection_timeout, Duration::ZERO);
    assert_eq!(config.cleanup_interval, Duration::from_secs(7));
}

#[test]
fn creation_cancellation_distinguishes_shutdown_and_actual_budget_expiry() {
    let shutdown = AtomicBool::new(false);
    let started = Instant::now();
    let pending =
        CreationRequest { shutdown: &shutdown, budget: Some((started, Duration::from_secs(60))) };
    let expired = CreationRequest { shutdown: &shutdown, budget: Some((started, Duration::ZERO)) };
    let unbounded = CreationRequest { shutdown: &shutdown, budget: None };
    assert_eq!(pending.cancellation(), None);
    assert_eq!(unbounded.cancellation(), None);
    assert_eq!(expired.cancellation(), Some(CreationCancellation::DeadlineExpired));
    shutdown.store(true, Ordering::Release);
    for request in [pending, expired, unbounded] {
        assert_eq!(request.cancellation(), Some(CreationCancellation::PoolClosed));
    }
}

#[test]
fn test_specialized_pool_configs() {
    let high_throughput = PoolConfig::for_high_throughput();
    assert_eq!(high_throughput.min_connections, 20);
    assert_eq!(high_throughput.max_connections, 200);

    let low_resource = PoolConfig::for_low_resource();
    assert_eq!(low_resource.min_connections, 2);
    assert_eq!(low_resource.max_connections, 10);
}

#[test]
fn test_connection_expiration() {
    let id = ConnectionId::new(1);
    let info = ConnectionInfo::new(id);

    // Not expired immediately
    assert!(!info.is_expired(Duration::from_secs(1)));

    // Simulate time passage
    std::thread::sleep(Duration::from_millis(10));
    assert!(info.is_expired(Duration::from_millis(5)));
}
