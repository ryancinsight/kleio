use super::*;
use crate::core::wal::{LogRecord, WalReader};
use tempfile::NamedTempFile;

#[test]
fn test_acid_manager_creation() {
    let temp_file = NamedTempFile::new().unwrap();
    let wal_writer = WalWriter::new(temp_file.path().to_path_buf(), Default::default());
    let log_manager = Arc::new(LogManager::new());

    let acid_manager = AcidTransactionManager::new(wal_writer, log_manager);

    // Should be able to create the manager
    assert!(acid_manager.active_transactions.read().unwrap().is_empty());
}

fn insert(key: u8) -> Modification {
    Modification::Insert { table: "t".into(), key: vec![key], value: vec![key] }
}

fn undone(_: &Modification) -> Result<(), OxidbError> {
    Ok(())
}

#[test]
fn abort_undoes_newest_first_under_lock_and_commit_drops_the_list() {
    let temp_file = NamedTempFile::new().unwrap();
    let wal_writer = WalWriter::new(temp_file.path().to_path_buf(), Default::default());
    let manager = AcidTransactionManager::new(wal_writer, Arc::new(LogManager::new()));

    let aborted = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    let observer = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    manager.acquire_lock(aborted, "row", LockMode::Exclusive).unwrap();
    for key in 1..=3 {
        manager.record_modification(aborted, insert(key)).unwrap();
    }
    // A failed undo keeps its modification, the older ones and the lock.
    let mut seen = Vec::new();
    let failure = manager.abort_transaction(aborted, |modification| {
        assert!(!manager.can_read(observer, "row"), "undo runs under the lock");
        seen.push(modification.clone());
        if *modification == insert(2) {
            return Err(OxidbError::Storage("undo failed".into()));
        }
        Ok(())
    });
    assert!(matches!(failure, Err(OxidbError::Storage(_))), "{failure:?}");
    assert!(!manager.can_read(observer, "row"));
    let retry = manager.abort_transaction(aborted, |modification| {
        seen.push(modification.clone());
        Ok(())
    });
    retry.unwrap();
    assert_eq!(seen, [insert(3), insert(2), insert(2), insert(1)]);
    assert!(manager.can_read(observer, "row"));
    assert!(manager.abort_transaction(aborted, undone).is_err());
    assert!(manager.record_modification(aborted, insert(4)).is_err());

    let committed = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    manager.record_modification(committed, insert(5)).unwrap();
    manager.commit_transaction(committed).unwrap();
    assert!(manager.abort_transaction(committed, undone).is_err());
}

#[test]
fn nothing_else_ends_or_extends_a_transaction_during_its_undo() {
    let temp = tempfile::tempdir().unwrap();
    let wal = WalWriter::new(temp.path().join("undo.wal"), Default::default());
    let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
    let refused = |result: Result<(), OxidbError>| {
        assert!(matches!(result, Err(OxidbError::TransactionNotFound(_))), "{result:?}");
    };
    let tx = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    for key in 1..=3 {
        manager.record_modification(tx, insert(key)).unwrap();
    }
    let mut seen = Vec::new();
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        manager.abort_transaction(tx, |modification| {
            refused(manager.commit_transaction(tx));
            refused(manager.abort_transaction(tx, undone));
            refused(manager.record_modification(tx, insert(4)));
            refused(manager.acquire_lock(tx, "late", LockMode::Shared));
            assert_ne!(*modification, insert(2), "stop here");
            seen.push(modification.clone());
            Ok(())
        })
    }));
    assert!(interrupted.is_err());
    // Half undone, it can only be aborted, from the change that was interrupted.
    refused(manager.commit_transaction(tx));
    refused(manager.record_modification(tx, insert(4)));
    let rest = manager.abort_transaction(tx, |modification| {
        seen.push(modification.clone());
        Ok(())
    });
    rest.unwrap();
    assert_eq!(seen, [insert(3), insert(2), insert(1)]);
}

#[test]
fn a_race_of_commit_and_abort_has_one_winner() {
    let temp = tempfile::tempdir().unwrap();
    let wal = WalWriter::new(temp.path().join("race.wal"), Default::default());
    let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
    for _ in 0..200 {
        let tx = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        manager.record_modification(tx, insert(1)).unwrap();
        let start = std::sync::Barrier::new(2);
        let mut reverted = 0;
        let (committed, aborted) = std::thread::scope(|scope| {
            let commit = scope.spawn(|| {
                start.wait();
                manager.commit_transaction(tx).is_ok()
            });
            start.wait();
            let abort = manager.abort_transaction(tx, |_| {
                reverted += 1;
                Ok(())
            });
            (commit.join().unwrap(), abort.is_ok())
        });
        assert_ne!(committed, aborted);
        assert_eq!(reverted, i32::from(aborted));
        assert_eq!(manager.transaction_manager.lock().unwrap().is_committed(tx), committed);
    }
}

#[test]
fn a_failed_commit_leaves_the_transaction_to_an_abort() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("commit.wal");
    let manager = AcidTransactionManager::new(
        WalWriter::new(path.clone(), Default::default()),
        Arc::new(LogManager::new()),
    );
    let tx = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    manager.acquire_lock(tx, "row", LockMode::Exclusive).unwrap();
    manager.record_modification(tx, insert(1)).unwrap();
    std::fs::rename(&path, temp.path().join("begin.wal")).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(manager.commit_transaction(tx).is_err());
    assert!(manager.commit_transaction(tx).is_err());
    let mut seen = Vec::new();
    std::fs::remove_dir(&path).unwrap();
    let aborted = manager.abort_transaction(tx, |modification| {
        seen.push(modification.clone());
        Ok(())
    });
    aborted.unwrap();
    assert_eq!(seen, [insert(1)]);
    let next = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    manager.acquire_lock(next, "row", LockMode::Exclusive).unwrap();
    manager.commit_transaction(next).unwrap();

    // The writer still held the commit record. The abort must be the last word on it.
    let decisions: Vec<_> = WalReader::with_defaults(&path)
        .iter_records()
        .unwrap()
        .filter_map(|record| match record.unwrap() {
            LogRecord::CommitTransaction { tx_id, .. } => Some((tx_id, true)),
            LogRecord::AbortTransaction { tx_id, .. } => Some((tx_id, false)),
            _ => None,
        })
        .collect();
    let last = |id| decisions.iter().rfind(|(tx_id, _)| *tx_id == id).map(|(_, commit)| *commit);
    assert_eq!(last(tx), Some(false), "{decisions:?}");
    assert_eq!(last(next), Some(true), "{decisions:?}");
}

#[test]
fn an_unwritable_log_does_not_keep_the_locks_of_an_abort() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("abort.wal");
    let wal = WalWriter::new(path.clone(), Default::default());
    let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
    let aborted = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    manager.acquire_lock(aborted, "row", LockMode::Exclusive).unwrap();
    manager.record_modification(aborted, insert(1)).unwrap();
    // A directory in the log's place makes the next write fail.
    std::fs::rename(&path, temp.path().join("begin.wal")).unwrap();
    std::fs::create_dir(&path).unwrap();
    let mut seen = Vec::new();
    let failure = manager.abort_transaction(aborted, |modification| {
        seen.push(modification.clone());
        Ok(())
    });
    assert!(matches!(failure, Err(OxidbError::Transaction(_))), "{failure:?}");
    assert_eq!(seen, [insert(1)]);
    std::fs::remove_dir(&path).unwrap();
    let next = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    manager.acquire_lock(next, "row", LockMode::Exclusive).unwrap();
}

#[test]
fn test_begin_transaction() {
    let temp_file = NamedTempFile::new().unwrap();
    let wal_writer = WalWriter::new(temp_file.path().to_path_buf(), Default::default());
    let log_manager = Arc::new(LogManager::new());

    let acid_manager = AcidTransactionManager::new(wal_writer, log_manager);

    let tx_id = acid_manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();

    // Transaction should be active
    assert!(acid_manager.active_transactions.read().unwrap().contains_key(&tx_id));
}

#[test]
fn read_eligibility_respects_granted_lock_modes() {
    let temp = tempfile::tempdir().unwrap();
    let wal = WalWriter::new(temp.path().join("read-locks.wal"), Default::default());
    let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
    let owner = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    let levels = [
        IsolationLevel::ReadUncommitted,
        IsolationLevel::ReadCommitted,
        IsolationLevel::RepeatableRead,
        IsolationLevel::Serializable,
    ];
    let readers = levels.map(|level| manager.begin_transaction(level).unwrap());
    manager.acquire_lock(owner, "shared-row", LockMode::Shared).unwrap();
    manager.acquire_lock(owner, "exclusive-row", LockMode::Exclusive).unwrap();

    for (reader, level) in readers.into_iter().zip(levels) {
        assert!(manager.can_read(reader, "unlocked-row"), "{level:?}");
        assert!(manager.can_read(reader, "shared-row"), "{level:?}");
        manager.acquire_lock(reader, "shared-row", LockMode::Shared).unwrap();
        assert!(!manager.can_read(reader, "exclusive-row"), "{level:?}");
    }
    assert!(manager.can_read(owner, "exclusive-row"));
    assert!(!manager.can_read(TransactionId(u64::MAX), "unlocked-row"));
}

#[test]
fn completing_older_transaction_keeps_current_transaction_and_its_lock() {
    let temp = tempfile::tempdir().unwrap();
    let wal = WalWriter::new(temp.path().join("by-id.wal"), Default::default());
    let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
    for commit in [true, false] {
        let older = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        let current = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        manager.acquire_lock(older, "older", LockMode::Exclusive).unwrap();
        manager.acquire_lock(current, "current", LockMode::Exclusive).unwrap();
        if commit {
            manager.commit_transaction(older).unwrap();
        } else {
            manager.abort_transaction(older, undone).unwrap();
        }
        {
            let core = manager.transaction_manager.lock().unwrap();
            assert_eq!(core.current_active_transaction_id(), Some(current));
            assert_eq!(core.is_committed(older), commit);
            assert!(!core.is_committed(current));
        }
        assert!(manager.can_read(current, "older"));
        assert!(!manager.can_read(older, "older"));
        let observer = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        assert!(!manager.can_read(observer, "current"));
        manager.abort_transaction(observer, undone).unwrap();
        manager.abort_transaction(current, undone).unwrap();
    }
}

#[test]
fn committing_out_of_order_keeps_both_ids_visible() {
    let temp = tempfile::tempdir().unwrap();
    let wal = WalWriter::new(temp.path().join("out-of-order.wal"), Default::default());
    let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
    let older = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    let newer = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    manager.commit_transaction(newer).unwrap();
    manager.commit_transaction(older).unwrap();
    let core = manager.transaction_manager.lock().unwrap();
    assert_eq!(core.current_active_transaction_id(), None);
    assert!(core.is_committed(older));
    assert!(core.is_committed(newer));
}

#[test]
fn fail_fast_conflicts_do_not_create_waiters() {
    let temp = tempfile::tempdir().unwrap();
    let wal = WalWriter::new(temp.path().join("nowait.wal"), Default::default());
    let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
    let left = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    let right = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
    manager.acquire_lock(left, "left", LockMode::Exclusive).unwrap();
    manager.acquire_lock(right, "right", LockMode::Exclusive).unwrap();

    assert!(manager.acquire_lock(left, "right", LockMode::Exclusive).is_err());
    let opposite = manager.acquire_lock(right, "left", LockMode::Exclusive);
    assert!(matches!(opposite, Err(OxidbError::LockConflict { .. })), "{opposite:?}");
    let retry = manager.acquire_lock(left, "right", LockMode::Exclusive);
    assert!(matches!(retry, Err(OxidbError::LockConflict { .. })), "{retry:?}");
    assert!(manager.can_read(left, "left"));
    assert!(manager.can_read(right, "right"));
}

#[test]
fn fail_fast_grants_cannot_outlive_commit_or_abort() {
    let temp = tempfile::tempdir().unwrap();
    let wal = WalWriter::new(temp.path().join("finish.wal"), Default::default());
    let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
    assert!(matches!(
        manager.acquire_lock(TransactionId(u64::MAX), "row", LockMode::Exclusive),
        Err(OxidbError::TransactionNotFound(_))
    ));

    for commit in [true, false] {
        let owner = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        // Concurrent calls need not acquire the mutex in either particular order.
        // The owner may win a grant, but that grant cannot survive transaction finish.
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let grant = scope.spawn(|| {
                barrier.wait();
                manager.acquire_lock(owner, "row", LockMode::Exclusive)
            });
            barrier.wait();
            let finish = if commit {
                manager.commit_transaction(owner)
            } else {
                manager.abort_transaction(owner, undone)
            };
            finish.unwrap();
            let result = grant.join().unwrap();
            assert!(
                matches!(result, Ok(()) | Err(OxidbError::TransactionNotFound(_))),
                "{result:?}"
            );
        });

        assert!(matches!(
            manager.acquire_lock(owner, "row", LockMode::Exclusive),
            Err(OxidbError::TransactionNotFound(_))
        ));
        let next = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        manager.acquire_lock(next, "row", LockMode::Exclusive).unwrap();
        manager.abort_transaction(next, undone).unwrap();
    }
}
