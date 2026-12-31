//! The observer's receipt is still published on disk. A private, bounded
//! Moirai loopback connection carries the stage/acknowledgment ordering.
use moirai_async::{AsyncReadExt, AsyncWriteExt, TcpListener, TcpStream};
use moirai_transport::process::{ManagedProcess, ProcessSpec};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;

const DEADLINE: Duration = Duration::from_secs(40);
const STAGES: [&str; 9] = [
    "before",
    "pending",
    "committed",
    "rollback_pending",
    "rollback",
    "abandon_pending",
    "growth_before",
    "growth_pending",
    "growth_committed",
];

use super::worker_process::bounded_io as bounded;

fn stage_id(name: &str) -> u8 {
    u8::try_from(STAGES.iter().position(|stage| *stage == name).unwrap()).unwrap()
}

fn finish_marker(mode: &str) -> &'static [u8] {
    match mode {
        "v1" => b"SYNTHETIC OBSERVER WRITER v1",
        "v2" => b"SYNTHETIC OBSERVER WRITER v2",
        "v3" => b"SYNTHETIC OBSERVER WRITER v3",
        "v3-growth" => b"SYNTHETIC OBSERVER WRITER v3-growth",
        _ => panic!("unknown observer mode"),
    }
}

// A v3 marker is a prefix of v3-growth. Use one exact padded frame for
// every completion, so no trailing bytes can satisfy a shorter expectation.
fn finish_frame(mode: &str) -> [u8; 40] {
    let marker = finish_marker(mode);
    let mut frame = [0; 40];
    frame[..marker.len()].copy_from_slice(marker);
    frame
}

struct Channel(TcpStream);

impl Channel {
    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        bounded(self.0.write_all(bytes), DEADLINE)
    }

    fn expect(&mut self, expected: &[u8]) -> Result<(), String> {
        self.expect_with_budget(expected, DEADLINE)
    }

    fn expect_with_budget(&mut self, expected: &[u8], budget: Duration) -> Result<(), String> {
        // Both authentication and frames are fixed size. Never allocate from
        // a peer-provided length, and a partial or wrong frame is fatal.
        let mut bytes = [0; 40];
        bounded(self.0.read_exact(&mut bytes[..expected.len()]), budget)?;
        if &bytes[..expected.len()] == expected {
            Ok(())
        } else {
            Err("observer received an unexpected frame".to_owned())
        }
    }
}

pub struct WriterChannel(Channel);

impl WriterChannel {
    pub fn connect() -> Self {
        let addr: SocketAddr = std::env::var("KLEIO_OBSERVER_LISTENER").unwrap().parse().unwrap();
        assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
        let token = uuid::Uuid::parse_str(&std::env::var("KLEIO_OBSERVER_TOKEN").unwrap()).unwrap();
        let mut channel =
            Channel(bounded(TcpStream::connect(&addr.to_string()), DEADLINE).unwrap());
        channel.send(token.as_bytes()).unwrap();
        Self(channel)
    }

    pub fn stage(&mut self, name: &str) {
        let id = stage_id(name);
        self.0.send(&[b'S', id]).unwrap();
        self.0.expect(&[b'A', id]).unwrap();
    }

    pub fn finish(&mut self, mode: &str) {
        // Check the exact completion marker over the authenticated channel
        // while inheriting diagnostic streams (no child-output pipe deadlock).
        let marker = finish_marker(mode);
        eprintln!("{}", std::str::from_utf8(marker).unwrap());
        self.0.send(&finish_frame(mode)).unwrap();
    }
}

struct ChildGuard(Option<ManagedProcess>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(worker) = self.0.as_mut() {
            if let Err(err) = worker.terminate_timeout(Duration::from_secs(5)) {
                eprintln!("observer worker cleanup not confirmed: {err}");
            }
        }
    }
}

pub struct ObserverWriter {
    child: ChildGuard,
    channel: Channel,
    mode: &'static str,
}

impl ObserverWriter {
    pub fn start(root: &Path, nonce: &str, mode: &'static str) -> Self {
        let listener = bounded(TcpListener::bind("127.0.0.1:0"), DEADLINE).unwrap();
        let address = listener.local_addr().unwrap();
        assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
        let token = uuid::Uuid::new_v4();
        let spec = ProcessSpec::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "observer_writer_worker", "--nocapture"])
            .env("KLEIO_OBSERVER_FIXTURE", root)
            .env("KLEIO_OBSERVER_NONCE", nonce)
            .env("KLEIO_OBSERVER_MODE", mode)
            .env("KLEIO_OBSERVER_LISTENER", address.to_string())
            .env("KLEIO_OBSERVER_TOKEN", token.to_string());
        let child = ChildGuard(Some(super::worker_process::spawn(spec).unwrap()));
        let (stream, peer) = bounded(listener.accept(), DEADLINE).unwrap();
        assert_eq!(peer.ip(), Ipv4Addr::LOCALHOST);
        let mut channel = Channel(stream);
        channel.expect(token.as_bytes()).unwrap();
        Self { child, channel, mode }
    }

    pub fn wait_for_stage(&mut self, name: &str) {
        self.channel.expect(&[b'S', stage_id(name)]).unwrap();
        assert!(self.child.0.as_mut().unwrap().try_wait().unwrap().is_none());
    }

    pub fn acknowledge(&mut self, name: &str) {
        self.channel.send(&[b'A', stage_id(name)]).unwrap();
    }

    pub fn wait_for_exit(mut self) {
        self.channel.expect(&finish_frame(self.mode)).unwrap();
        super::worker_process::wait_success(self.child.0.take().unwrap(), self.mode, DEADLINE)
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Channel, Channel) {
        let listener = bounded(TcpListener::bind("127.0.0.1:0"), DEADLINE).unwrap();
        let client =
            bounded(TcpStream::connect(&listener.local_addr().unwrap().to_string()), DEADLINE)
                .unwrap();
        let (server, peer) = bounded(listener.accept(), DEADLINE).unwrap();
        assert_eq!(peer.ip(), Ipv4Addr::LOCALHOST);
        (Channel(client), Channel(server))
    }

    #[test]
    fn stale_authentication_and_wrong_or_duplicate_stages_are_rejected() {
        let (mut client, mut server) = pair();
        client.send(&[1; 16]).unwrap();
        assert_eq!(server.expect(&[2; 16]).unwrap_err(), "observer received an unexpected frame");

        let (mut client, mut server) = pair();
        client.send(&[b'S', stage_id("before")]).unwrap();
        server.expect(&[b'S', stage_id("before")]).unwrap();
        server.send(&[b'A', stage_id("before")]).unwrap();
        client.expect(&[b'A', stage_id("before")]).unwrap();
        client.send(&[b'S', stage_id("before")]).unwrap();
        assert!(server.expect(&[b'S', stage_id("pending")]).is_err());

        let (mut client, mut server) = pair();
        server.send(&[b'A', stage_id("committed")]).unwrap();
        assert!(client.expect(&[b'A', stage_id("pending")]).is_err());

        let (mut client, mut server) = pair();
        client.send(&finish_frame("v2")).unwrap();
        assert!(server.expect(&finish_frame("v3")).is_err());

        let (mut client, mut server) = pair();
        client.send(&finish_frame("v3-growth")).unwrap();
        assert!(server.expect(&finish_frame("v3")).is_err());
    }

    #[test]
    fn partial_frame_disconnect_and_missing_acknowledgment_fail() {
        let (mut client, mut server) = pair();
        client.send(b"S").unwrap();
        drop(client);
        assert!(server.expect(&[b'S', stage_id("before")]).is_err());

        let (_client, mut server) = pair();
        assert_eq!(
            server
                .expect_with_budget(&[b'A', stage_id("before")], Duration::from_millis(20))
                .unwrap_err(),
            "fixture IPC deadline exceeded"
        );
    }
}
