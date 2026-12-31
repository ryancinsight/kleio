//! Direct synthetic workers use Moirai's platform lifecycle supervisor.
use moirai_transport::process::{
    ManagedProcess, ProcessDropPolicy, ProcessSpec, ProcessSupervisor,
};
use std::time::Duration;

pub fn spawn(spec: ProcessSpec) -> Result<ManagedProcess, String> {
    ProcessSupervisor::new()
        .spawn(spec, ProcessDropPolicy::TerminateOnDrop)
        .map_err(|err| format!("spawn synthetic worker: {err}"))
}

pub fn wait_success(
    mut worker: ManagedProcess,
    mode: &str,
    timeout: Duration,
) -> Result<(), String> {
    let failure = match worker.wait_timeout(timeout) {
        Ok(Some(status)) if status.exit_status().success() => return Ok(()),
        Ok(Some(status)) => {
            return Err(format!("{mode} worker exited unsuccessfully: {}", status.exit_status()));
        }
        Ok(None) => format!("{mode} worker timed out"),
        Err(err) => format!("{mode} worker wait failed: {err}"),
    };
    // A timeout or wait error still owns the child. Report cleanup failure
    // rather than claiming the fixture was stopped on an unconfirmed exit.
    match worker.terminate_timeout(Duration::from_secs(5)) {
        Ok(status) => Err(format!("{failure}; termination confirmed: {}", status.exit_status())),
        Err(err) => Err(format!("{failure}; termination not confirmed: {err}")),
    }
}

/// Drives a bounded I/O future on the current test thread without polling sleeps.
pub fn bounded_io<T>(
    future: impl std::future::Future<Output = std::io::Result<T>>,
    budget: Duration,
) -> Result<T, String> {
    moirai_executor::block_on(moirai_async::timeout(budget, future))
        .map_err(|_| "fixture IPC deadline exceeded".to_owned())?
        .map_err(|err| format!("fixture IPC: {err}"))
}
