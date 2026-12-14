//! Socket deadlines for the Codex bridge's HTTP/1.1 transport.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::sync::{Deadline, DeadlineTcpStream};

/// Each HTTP frame gets one deadline across its headers and payload. Time
/// spent waiting for an upstream frame does not consume that write deadline.
pub(super) struct BridgeSocket {
    stream: DeadlineTcpStream,
    write_budget: Duration,
}

impl BridgeSocket {
    pub(super) fn new(stream: TcpStream, write_budget: Duration) -> Self {
        let deadline = Deadline::after(write_budget);
        Self {
            stream: DeadlineTcpStream::from_stream(stream, deadline, deadline),
            write_budget,
        }
    }

    pub(super) fn set_read_deadline(&mut self, deadline: Deadline) {
        self.stream.set_read_deadline(deadline);
    }

    pub(super) fn start_write(&mut self) {
        self.stream
            .set_write_deadline(Deadline::after(self.write_budget));
    }

    pub(super) fn set_write_budget(&mut self, budget: Duration) {
        self.write_budget = budget;
        self.start_write();
    }

    pub(super) fn drain_rejected_body(&mut self, remaining: usize, shutdown: &AtomicBool) {
        crate::serve_transport::drain_rejected_body(&mut self.stream, remaining, shutdown);
    }

    pub(super) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.stream.shutdown(how)
    }
}

impl Read for BridgeSocket {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.stream.read(bytes)
    }
}

impl Write for BridgeSocket {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}
