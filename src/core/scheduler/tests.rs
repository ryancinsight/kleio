use super::*;
use std::thread;

#[test]
fn test_scheduler_creation() {
    let scheduler = Scheduler::new();
    let stats = scheduler.get_stats().unwrap();

    assert_eq!(stats.total_tasks, 0);
    assert_eq!(stats.pending_tasks, 0);
    assert_eq!(stats.running_tasks, 0);
    assert_eq!(stats.completed_tasks, 0);
}

#[test]
fn test_task_scheduling() {
    let scheduler = Scheduler::new();

    let task_id = scheduler.schedule_task("Test Task".to_string(), Priority::Normal).unwrap();
    assert_eq!(task_id, 1);

    let stats = scheduler.get_stats().unwrap();
    assert_eq!(stats.total_tasks, 1);
    assert_eq!(stats.pending_tasks, 1);
}

#[test]
fn test_task_execution_flow() {
    let scheduler = Scheduler::new();

    let task_id = scheduler.schedule_task("Test Task".to_string(), Priority::High).unwrap();

    // Start the task
    scheduler.start_task(task_id).unwrap();
    let stats = scheduler.get_stats().unwrap();
    assert_eq!(stats.running_tasks, 1);
    assert_eq!(stats.pending_tasks, 0);

    // Complete the task
    thread::sleep(Duration::from_millis(10)); // Small delay to measure execution time
    scheduler.complete_task(task_id).unwrap();

    let stats = scheduler.get_stats().unwrap();
    assert_eq!(stats.completed_tasks, 1);
    assert_eq!(stats.running_tasks, 0);
    assert!(stats.average_execution_time > Duration::new(0, 0));
}

#[test]
fn test_task_failure() {
    let scheduler = Scheduler::new();

    let task_id = scheduler.schedule_task("Failing Task".to_string(), Priority::Low).unwrap();
    scheduler.start_task(task_id).unwrap();
    scheduler.fail_task(task_id, "Test error".to_string()).unwrap();

    let stats = scheduler.get_stats().unwrap();
    assert_eq!(stats.failed_tasks, 1);

    let task = scheduler.get_task(task_id).unwrap().unwrap();
    if let TaskStatus::Failed(error) = task.status {
        assert_eq!(error, "Test error");
    } else {
        panic!("Task should be in failed state");
    }
}

#[test]
fn test_task_cancellation() {
    let scheduler = Scheduler::new();

    let task_id =
        scheduler.schedule_task("Cancelled Task".to_string(), Priority::Critical).unwrap();
    scheduler.cancel_task(task_id).unwrap();

    let stats = scheduler.get_stats().unwrap();
    assert_eq!(stats.cancelled_tasks, 1);
}

#[test]
fn test_priority_statistics() {
    let scheduler = Scheduler::new();

    scheduler.schedule_task("Low Priority".to_string(), Priority::Low).unwrap();
    scheduler.schedule_task("Normal Priority".to_string(), Priority::Normal).unwrap();
    scheduler.schedule_task("High Priority".to_string(), Priority::High).unwrap();
    scheduler.schedule_task("Critical Priority".to_string(), Priority::Critical).unwrap();

    let stats = scheduler.get_stats().unwrap();
    assert_eq!(stats.tasks_by_priority.get(&Priority::Low), Some(&1));
    assert_eq!(stats.tasks_by_priority.get(&Priority::Normal), Some(&1));
    assert_eq!(stats.tasks_by_priority.get(&Priority::High), Some(&1));
    assert_eq!(stats.tasks_by_priority.get(&Priority::Critical), Some(&1));
}

#[test]
fn test_comprehensive_statistics() {
    let scheduler = Scheduler::new();

    // Create various tasks
    let task1 = scheduler.schedule_task("Task 1".to_string(), Priority::High).unwrap();
    let task2 = scheduler.schedule_task("Task 2".to_string(), Priority::Normal).unwrap();
    let task3 = scheduler.schedule_task("Task 3".to_string(), Priority::Low).unwrap();

    // Execute first task
    scheduler.start_task(task1).unwrap();
    thread::sleep(Duration::from_millis(5));
    scheduler.complete_task(task1).unwrap();

    // Fail second task
    scheduler.start_task(task2).unwrap();
    scheduler.fail_task(task2, "Simulated failure".to_string()).unwrap();

    // Leave third task pending
    let _task3 = task3; // Acknowledge the variable is intentionally unused in this test

    let stats = scheduler.get_stats().unwrap();

    assert_eq!(stats.total_tasks, 3);
    assert_eq!(stats.pending_tasks, 1);
    assert_eq!(stats.running_tasks, 0);
    assert_eq!(stats.completed_tasks, 1);
    assert_eq!(stats.failed_tasks, 1);
    assert_eq!(stats.cancelled_tasks, 0);

    assert!(stats.uptime > Duration::new(0, 0));
    assert!(stats.last_task_completed.is_some());
    assert!(stats.average_execution_time > Duration::new(0, 0));
}

#[test]
fn test_cleanup_aged_tasks() {
    let scheduler = Scheduler::new();

    let task_id = scheduler.schedule_task("Old Task".to_string(), Priority::Normal).unwrap();
    scheduler.start_task(task_id).unwrap();
    scheduler.complete_task(task_id).unwrap();

    // Try to cleanup tasks older than 1 second (should not remove anything yet)
    let removed = scheduler.cleanup_old_tasks(Duration::from_secs(1)).unwrap();
    assert_eq!(removed, 0);

    // Try to cleanup tasks older than 0 milliseconds (should remove the completed task)
    let removed = scheduler.cleanup_old_tasks(Duration::from_millis(0)).unwrap();
    assert_eq!(removed, 1);

    let stats = scheduler.get_stats().unwrap();
    assert_eq!(stats.total_tasks, 0);
}
