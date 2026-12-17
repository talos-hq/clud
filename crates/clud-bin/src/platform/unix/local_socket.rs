//! Deadline-controlled Unix-domain stream I/O.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use socket2::{Domain, SockAddr, Socket, Type};

use crate::sync::Deadline;

pub struct LocalSocket {
    socket: UnixStream,
    read: Deadline,
    write: Deadline,
}

impl LocalSocket {
    pub(super) fn connect(path: &Path, deadline: Deadline) -> io::Result<Self> {
        let addr = SockAddr::unix(path)?;
        loop {
            let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            socket.connect_timeout(&addr, remaining(deadline)?)?;
            match socket.peer_addr() {
                Ok(_) => return Ok(Self::new(socket.into(), deadline)),
                // A saturated Unix accept queue can report writable without
                // completing a nonblocking connect. Retry with a fresh socket.
                Err(error) if error.kind() == io::ErrorKind::NotConnected => {
                    std::thread::park_timeout(remaining(deadline)?.min(Duration::from_millis(5)));
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) fn new(socket: UnixStream, deadline: Deadline) -> Self {
        Self {
            socket,
            read: deadline,
            write: deadline,
        }
    }

    pub(super) fn shutdown(&self) -> io::Result<()> {
        self.socket.shutdown(std::net::Shutdown::Both)
    }

    pub(super) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            socket: self.socket.try_clone()?,
            read: self.read,
            write: self.write,
        })
    }

    pub(crate) fn set_read_deadline(&mut self, deadline: Deadline) {
        self.read = deadline;
    }

    pub(crate) fn set_write_deadline(&mut self, deadline: Deadline) {
        self.write = deadline;
    }

    pub(super) fn prepare_read(&self) -> io::Result<()> {
        match self.socket.set_read_timeout(Some(remaining(self.read)?)) {
            Ok(()) => Ok(()),
            // XNU/BSD returns EINVAL from setsockopt(SO_RCVTIMEO) once the
            // socket is already shut down or disconnected.
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub(super) fn prepare_write(&self) -> io::Result<()> {
        match self.socket.set_write_timeout(Some(remaining(self.write)?)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub(super) fn poll_readable(&self, timeout: Duration) -> io::Result<bool> {
        let mut poll = libc::pollfd {
            fd: self.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: poll points to one valid descriptor for the duration of the call.
        let ready = unsafe { libc::poll(&mut poll, 1, millis) };
        if ready >= 0 {
            Ok(ready > 0)
        } else {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

impl AsRawFd for LocalSocket {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}

const MAX_SOCKET_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

fn remaining(deadline: Deadline) -> io::Result<Duration> {
    let budget = deadline.remaining();
    if budget.is_zero() {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(budget.min(MAX_SOCKET_TIMEOUT))
    }
}

pub(super) fn normalize_timeout(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::WouldBlock {
        io::Error::new(io::ErrorKind::TimedOut, error)
    } else {
        error
    }
}

impl Read for LocalSocket {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.prepare_read()?;
        self.socket.read(bytes).map_err(normalize_timeout)
    }
}

impl Write for LocalSocket {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.prepare_write()?;
        self.socket.write(bytes).map_err(normalize_timeout)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_incomplete_frame_expires_without_waiting_for_the_peer_to_close() {
        let (reader, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(b"x").unwrap();
        let mut reader = LocalSocket::new(reader, Deadline::after(Duration::from_secs(1)));
        let mut bytes = [0; 2];
        assert_eq!(reader.read(&mut bytes).unwrap(), 1);
        assert_eq!(bytes[0], b'x');
        reader.set_read_deadline(Deadline::after(Duration::from_millis(20)));
        assert_eq!(
            reader.read_exact(&mut bytes[1..]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
