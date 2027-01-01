//! Readiness-proven termination control for synthetic subprocess supervision.
use super::worker_process;

#[test]
#[ignore = "only invoked by the bounded worker lifecycle control"]
fn boundary_waiting_worker() {
    if let Ok(addr) = std::env::var("KLEIO_BOUNDARY_WAIT_CONTROL") {
        use moirai_async::{AsyncWriteExt, TcpStream};
        use std::io::Read;
        let addr: std::net::SocketAddr = addr.parse().unwrap();
        assert!(addr.ip().is_loopback());
        let mut stream = worker_process::bounded_io(
            TcpStream::connect(&addr.to_string()),
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        worker_process::bounded_io(stream.write_all(b"ready"), std::time::Duration::from_secs(5))
            .unwrap();
        std::io::stdin().read_exact(&mut [0]).unwrap();
    }
}

#[test]
fn boundary_supervision_terminates_a_waiting_worker() {
    use moirai_async::{AsyncReadExt, TcpListener};
    use moirai_transport::process::ProcessSpec;
    use std::time::Duration;
    let budget = Duration::from_secs(5);
    let listener = worker_process::bounded_io(TcpListener::bind("127.0.0.1:0"), budget).unwrap();
    let spec = ProcessSpec::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "boundary_controls::boundary_waiting_worker", "--nocapture"])
        .env("KLEIO_BOUNDARY_WAIT_CONTROL", listener.local_addr().unwrap().to_string())
        .piped_stdio();
    let mut worker = worker_process::spawn(spec).unwrap();
    let readiness = (|| {
        let (mut stream, peer) = worker_process::bounded_io(listener.accept(), budget)?;
        let mut ready = [0; 5];
        worker_process::bounded_io(stream.read_exact(&mut ready), budget)?;
        if !peer.ip().is_loopback() || &ready != b"ready" {
            return Err("invalid readiness witness".to_owned());
        }
        Ok(())
    })();
    if let Err(err) = readiness {
        let cleanup = worker.terminate_timeout(budget);
        panic!("waiting worker readiness failed: {err}; cleanup: {cleanup:?}");
    }
    let err =
        worker_process::wait_success(worker, "waiting", Duration::from_millis(200)).unwrap_err();
    assert!(err.contains("waiting worker timed out; termination confirmed"), "{err}");
}
