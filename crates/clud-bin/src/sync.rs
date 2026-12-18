//! Deadline-based synchronization and blocking socket I/O.
//!
//! The lock guards register holder diagnostics as in zccache-core's
//! blocking_sync. Acquisition deadlines and hold warning budgets are
//! independent. A holder warning leaves the guard and its data intact.

mod watchdog;

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use event_listener::{Event, Listener};

/// A monotonic budget shared across all steps of an operation.
#[derive(Clone, Copy, Debug)]
pub struct Deadline(Instant);

impl Deadline {
    /// Start a budget now.
    pub fn after(budget: Duration) -> Self {
        let now = Instant::now();
        Self(
            now.checked_add(budget)
                .expect("deadline exceeds Instant range"),
        )
    }

    /// Reuse an absolute deadline already established by the caller.
    pub(crate) const fn at(instant: Instant) -> Self {
        Self(instant)
    }

    /// Time left in this budget. Zero means it has elapsed.
    pub fn remaining(self) -> Duration {
        self.0.saturating_duration_since(Instant::now())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitError {
    TimedOut,
}

impl std::fmt::Display for WaitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("synchronization deadline expired")
    }
}

impl std::error::Error for WaitError {}

/// Receive a value, distinguishing deadline expiry from disconnection.
pub fn recv<T>(receiver: &Receiver<T>, deadline: Deadline) -> Result<T, RecvTimeoutError> {
    receiver.recv_timeout(deadline.remaining())
}

#[derive(Debug)]
pub enum JoinError<T> {
    /// The caller retains the unfinished thread for cancellation or retry.
    TimedOut(JoinHandle<T>),
    Panicked(Box<dyn std::any::Any + Send>),
}

/// Join a thread once it has finished, with the same ownership behavior as
/// zccache-core's join_for on timeout.
pub fn join<T>(handle: JoinHandle<T>, deadline: Deadline) -> Result<T, JoinError<T>> {
    loop {
        if handle.is_finished() {
            return handle.join().map_err(JoinError::Panicked);
        }
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(JoinError::TimedOut(handle));
        }
        thread::park_timeout(Duration::from_millis(1).min(remaining));
    }
}

/// A notification paired with a predicate protected by a boundary mutex.
#[derive(Debug, Default)]
pub struct Condvar(Event);

impl Condvar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wake every registered waiter. Change the predicate under its lock
    /// before notifying.
    pub fn notify_all(&self) {
        self.0.notify(usize::MAX);
    }
}

/// Wait for a notification, releasing the data lock in the meantime.
/// Reacquisition shares the original deadline. Callers recheck the predicate
/// under the returned guard and reuse the same deadline for another wait.
pub fn wait_until<'a, T>(
    cv: &Condvar,
    guard: MutexGuard<'a, T>,
    deadline: Deadline,
) -> Result<MutexGuard<'a, T>, WaitError> {
    let listener = cv.0.listen();
    let (mutex, hold_for, site) = (guard.mutex, guard.hold_for, guard.site);
    drop(guard);
    listener
        .wait_deadline(deadline.0)
        .ok_or(WaitError::TimedOut)?;
    mutex.lock_at(deadline, hold_for, site)
}

#[derive(Debug, Default)]
pub struct Mutex<T>(parking_lot::Mutex<T>);

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self(parking_lot::Mutex::new(value))
    }

    pub fn into_inner(self) -> T {
        self.0.into_inner()
    }

    #[track_caller]
    pub fn lock_for(
        &self,
        deadline: Deadline,
        hold_for: Duration,
    ) -> Result<MutexGuard<'_, T>, WaitError> {
        self.lock_at(deadline, hold_for, Location::caller())
    }

    fn lock_at(
        &self,
        deadline: Deadline,
        hold_for: Duration,
        site: &'static Location<'static>,
    ) -> Result<MutexGuard<'_, T>, WaitError> {
        let inner = self
            .0
            .try_lock_until(deadline.0)
            .ok_or(WaitError::TimedOut)?;
        Ok(MutexGuard {
            inner,
            _ticket: watchdog::Ticket::holding(site, hold_for),
            mutex: self,
            hold_for,
            site,
        })
    }
}

/// Field order releases the underlying lock before removing its ticket.
#[derive(Debug)]
pub struct MutexGuard<'a, T> {
    inner: parking_lot::MutexGuard<'a, T>,
    _ticket: watchdog::Ticket,
    mutex: &'a Mutex<T>,
    hold_for: Duration,
    site: &'static Location<'static>,
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

#[derive(Debug, Default)]
pub struct RwLock<T>(parking_lot::RwLock<T>);

impl<T> RwLock<T> {
    pub const fn new(value: T) -> Self {
        Self(parking_lot::RwLock::new(value))
    }

    /// Copy crash metadata when its lock is immediately available. A panic can
    /// originate in the watchdog itself, so do not register another holder
    /// from the panic hook.
    pub(crate) fn try_snapshot_in_panic(&self) -> Option<T>
    where
        T: Clone,
    {
        self.0.try_read().map(|guard| guard.clone())
    }

    #[track_caller]
    pub fn read_for(
        &self,
        deadline: Deadline,
        hold_for: Duration,
    ) -> Result<impl Deref<Target = T> + '_, WaitError> {
        let guard = self
            .0
            .try_read_until(deadline.0)
            .ok_or(WaitError::TimedOut)?;
        Ok(WatchedGuard(
            guard,
            watchdog::Ticket::holding(Location::caller(), hold_for),
        ))
    }

    #[track_caller]
    pub fn write_for(
        &self,
        deadline: Deadline,
        hold_for: Duration,
    ) -> Result<impl DerefMut<Target = T> + '_, WaitError> {
        let guard = self
            .0
            .try_write_until(deadline.0)
            .ok_or(WaitError::TimedOut)?;
        Ok(WatchedGuard(
            guard,
            watchdog::Ticket::holding(Location::caller(), hold_for),
        ))
    }
}

/// Acquire a mutex exposed by a dependency whose type clud cannot replace.
#[track_caller]
pub(crate) fn lock_external_mutex<T>(
    mutex: &std::sync::Mutex<T>,
    deadline: Deadline,
    hold_for: Duration,
) -> Result<impl DerefMut<Target = T> + '_, WaitError> {
    use std::sync::TryLockError;

    let site = Location::caller();
    loop {
        let guard = match mutex.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                let remaining = deadline.remaining();
                if remaining.is_zero() {
                    return Err(WaitError::TimedOut);
                }
                thread::park_timeout(Duration::from_millis(1).min(remaining));
                continue;
            }
        };
        return Ok(WatchedGuard(
            guard,
            watchdog::Ticket::holding(site, hold_for),
        ));
    }
}

struct WatchedGuard<G>(
    G,
    #[expect(dead_code, reason = "tracks the guard through drop")] watchdog::Ticket,
);

impl<G: Deref> Deref for WatchedGuard<G> {
    type Target = G::Target;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<G: DerefMut> DerefMut for WatchedGuard<G> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// A TCP stream whose connection and individual I/O operations consume
/// absolute deadlines. Even repeated partial reads share the read budget.
pub struct DeadlineTcpStream {
    stream: TcpStream,
    read: Deadline,
    write: Deadline,
    nonblocking: bool,
}

impl DeadlineTcpStream {
    pub fn connect(addr: &SocketAddr, deadline: Deadline) -> io::Result<Self> {
        let stream = TcpStream::connect_timeout(addr, io_budget(deadline)?)?;
        Ok(Self::from_stream(stream, deadline, deadline))
    }

    pub fn from_stream(stream: TcpStream, read: Deadline, write: Deadline) -> Self {
        Self {
            stream,
            read,
            write,
            nonblocking: false,
        }
    }

    /// Clone the socket with the same deadline values. Each wrapper can
    /// subsequently set its own read and write budgets.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            read: self.read,
            write: self.write,
            nonblocking: self.nonblocking,
        })
    }

    /// Hand off to a readiness-driven caller after establishing the stream.
    /// Do this before sharing or cloning the underlying socket.
    pub(crate) fn make_nonblocking(&mut self) -> io::Result<()> {
        self.stream.set_nonblocking(true)?;
        self.nonblocking = true;
        let _ = self.stream.set_nodelay(true);
        Ok(())
    }

    pub fn set_read_deadline(&mut self, deadline: Deadline) {
        self.read = deadline;
    }

    pub fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        self.stream.shutdown(how)
    }

    pub fn set_write_deadline(&mut self, deadline: Deadline) {
        self.write = deadline;
    }
}

/// Cap individual socket timeout syscalls well below BSD/macOS `tvtohz` limits.
const MAX_SOCKET_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

fn io_budget(deadline: Deadline) -> io::Result<Duration> {
    let budget = deadline.remaining();
    if budget.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(budget.min(MAX_SOCKET_TIMEOUT))
}

impl Read for DeadlineTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.nonblocking {
            return self.stream.read(buf);
        }
        tolerate_disconnected(self.stream.set_read_timeout(Some(io_budget(self.read)?)))?;
        self.stream.read(buf).map_err(normalize_socket_timeout)
    }
}

impl Write for DeadlineTcpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.nonblocking {
            return self.stream.write(buf);
        }
        tolerate_disconnected(self.stream.set_write_timeout(Some(io_budget(self.write)?)))?;
        self.stream.write(buf).map_err(normalize_socket_timeout)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Some kernels (Darwin) refuse `SO_RCVTIMEO`/`SO_SNDTIMEO` with `EINVAL` once
/// both directions of a socket are shut down, e.g. a reader that already
/// half-closed its write side after the peer sent FIN. Such a socket can no
/// longer block, so the following read returns buffered bytes or EOF (and a
/// write fails) at once; skipping the timeout cannot create an untimed wait.
/// `io_budget` never passes a zero duration, so `InvalidInput` here can only
/// mean the disconnected-socket case.
fn tolerate_disconnected(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
        other => other,
    }
}

fn normalize_socket_timeout(error: io::Error) -> io::Error {
    // Unix reports expiration of a blocking socket timeout as WouldBlock.
    if error.kind() == io::ErrorKind::WouldBlock {
        return io::Error::new(io::ErrorKind::TimedOut, error);
    }
    error
}

#[cfg(test)]
mod tests;
