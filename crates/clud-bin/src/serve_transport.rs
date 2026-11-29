//! Upstream cancellation and bounded request draining for standalone gateways.

use std::io::{self, Read};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::http_client::{Agent, AgentBuilder, CancelToken};

/// Cancels every in-flight and later upstream request of a standalone gateway
/// on shutdown. Holds only a kernal-api cancel token, never credentials.
#[derive(Default)]
pub(crate) struct UpstreamSockets(CancelToken);

impl UpstreamSockets {
    /// End pending connects, response waits and body reads promptly; new
    /// requests fail before connecting.
    pub(crate) fn cancel(&self) {
        self.0.cancel();
    }
}

/// Restore a socket's blocking mode on success, error, or unwinding.
struct BlockingRestore<'a> {
    inner: &'a mut TcpStream,
    active: bool,
}

impl BlockingRestore<'_> {
    fn restore(&mut self) -> io::Result<()> {
        self.inner.set_nonblocking(false)?;
        self.active = false;
        Ok(())
    }
}

impl Drop for BlockingRestore<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.restore();
        }
    }
}

/// Consume a small rejected request body before closing the connection, avoiding
/// a reset that can discard the 401 response on Windows. Untrusted callers get
/// at most 250ms and 64KiB of draining; no provider request or parsing occurs.
pub(crate) fn drain_rejected_body(
    stream: &mut TcpStream,
    mut remaining: usize,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    if remaining == 0 || remaining > 64 * 1024 {
        return Ok(());
    }
    stream.set_nonblocking(true)?;
    let mut restore = BlockingRestore {
        inner: stream,
        active: true,
    };
    let deadline = Instant::now() + Duration::from_millis(250);
    let mut buffer = [0; 4096];
    while remaining > 0 && Instant::now() < deadline && !shutdown.load(Ordering::Acquire) {
        let count = remaining.min(buffer.len());
        match restore.inner.read(&mut buffer[..count]) {
            Ok(0) => break,
            Ok(count) => remaining -= count,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::park_timeout(Duration::from_millis(1));
            }
            Err(_) => break,
        }
    }
    restore.restore()
}

// Debug-only loopback seam: integration tests point an `https://` upstream at
// a plaintext loopback fixture without embedding a private test key.
#[cfg(debug_assertions)]
fn plaintext_fixture_active() -> bool {
    crate::provider_auth::test_vault_active()
        && std::env::var_os("CLUD_INTEGRATION_TESTS").is_some_and(|value| value == "1")
        && std::env::var_os("CLUD_TEST_GATEWAY_PLAINTEXT_TLS").is_some_and(|value| value == "1")
}

/// An agent whose requests shutdown cancels, with the bundled root set.
pub(crate) fn tracked_agent(builder: AgentBuilder, sockets: &Arc<UpstreamSockets>) -> Agent {
    // Provider credentials must never follow a redirect to another origin.
    let builder = builder.redirects(0).cancel_token(sockets.0.clone());
    #[cfg(debug_assertions)]
    let builder = builder.plaintext_loopback(plaintext_fixture_active());
    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::mpsc;

    #[test]
    fn rejected_request_drain_is_bounded_when_the_body_never_arrives() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server, _) = listener.accept().unwrap();
        let started = Instant::now();
        drain_rejected_body(&mut client, 100, &AtomicBool::new(false)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn cancellation_unblocks_an_upstream_read_and_rejects_late_requests() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (release, wait) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 4096];
            let _ = socket.read(&mut bytes);
            // Send a head, then stall the body until the test ends.
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nab");
            let _ = wait.recv_timeout(Duration::from_secs(20));
        });
        let sockets = Arc::new(UpstreamSockets::default());
        let agent = tracked_agent(
            AgentBuilder::new().timeout_read(Duration::from_secs(20)),
            &sockets,
        );
        let response = agent.get(&format!("http://{address}/v1")).call().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut body = Vec::new();
            done_tx
                .send(response.into_reader().read_to_end(&mut body))
                .unwrap();
        });
        std::thread::sleep(Duration::from_millis(100));
        sockets.cancel();
        let result = done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(result.is_err());
        worker.join().unwrap();
        let started = Instant::now();
        assert!(agent.get(&format!("http://{address}/v1")).call().is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        release.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn tracked_agent_requires_a_valid_tls_handshake() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (observed_tx, observed_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut bytes = [0_u8; 4096];
            let count = socket.read(&mut bytes).unwrap();
            observed_tx.send(bytes[..count].to_vec()).unwrap();
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        });
        let sockets = Arc::new(UpstreamSockets::default());
        let agent = AgentBuilder::new()
            .timeout(Duration::from_secs(3))
            .redirects(0)
            .cancel_token(sockets.0.clone())
            .build();
        let result = agent
            .get(&format!("https://localhost:{}/v1/models", address.port()))
            .set("x-api-key", "tls-secret-canary")
            .call();
        assert!(result.is_err());
        let observed = observed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(observed.first(), Some(&0x16));
        assert!(!observed
            .windows(b"tls-secret-canary".len())
            .any(|part| part == b"tls-secret-canary"));
        server.join().unwrap();
    }
}
