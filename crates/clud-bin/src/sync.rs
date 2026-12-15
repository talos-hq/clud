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

/// Longest a single supervised wait blocks before it re-arms.
const SUPERVISE_SLICE: Duration = Duration::from_millis(500);
/// Default budget for joining a worker that is already shutting down.
pub const DEFAULT_JOIN_BUDGET: Duration = Duration::from_secs(10);

/// Join a worker during shutdown. A worker that panicked or misses
/// `DEFAULT_JOIN_BUDGET` yields `None`; the unfinished thread is detached.
pub fn join_bounded<T>(handle: JoinHandle<T>) -> Option<T> {
    match join(handle, Deadline::after(DEFAULT_JOIN_BUDGET)) {
        Ok(value) => Some(value),
        Err(JoinError::TimedOut(_)) => {
            eprintln!("[clud] worker thread missed its join deadline; detaching");
            None
        }
        Err(JoinError::Panicked(_)) => None,
    }
}

/// Receive from a long-lived worker queue. Every wait is bounded by a
/// slice; `None` means all senders are gone.
pub fn recv_idle<T>(receiver: &Receiver<T>) -> Option<T> {
    loop {
        match receiver.recv_timeout(SUPERVISE_SLICE) {
            Ok(value) => return Some(value),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// Wait for a child within an explicit deadline.
pub fn wait_process(
    process: &running_process::NativeProcess,
    deadline: Deadline,
) -> Result<i32, running_process::ProcessError> {
    process.wait(Some(deadline.remaining()))
}

/// Supervise a child that runs as long as the user's command does. Each
/// wait is bounded by a slice, so the caller never parks inside one call.
pub fn wait_process_exit(
    process: &running_process::NativeProcess,
) -> Result<i32, running_process::ProcessError> {
    loop {
        match process.wait(Some(SUPERVISE_SLICE)) {
            Err(running_process::ProcessError::Timeout) => {}
            other => return other,
        }
    }
}

/// Acquire a standard-library mutex owned by a dependency, which cannot be
/// swapped for [`Mutex`]. Waiting is a bounded `try_lock` backoff.
pub fn lock_foreign<T>(
    mutex: &std::sync::Mutex<T>,
    deadline: Deadline,
) -> Result<std::sync::MutexGuard<'_, T>, WaitError> {
    let mut pause = Duration::from_micros(50);
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(WaitError::TimedOut);
        }
        thread::sleep(pause.min(remaining));
        pause = (pause * 2).min(Duration::from_millis(5));
    }
}

/// Wait for a std child that runs as long as its caller's command. Each
/// check is a `try_wait`; the pause backs off to a few milliseconds.
pub fn wait_child_exit(child: &mut std::process::Child) -> io::Result<std::process::ExitStatus> {
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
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

/// How long a short in-memory critical section may wait for its lock.
pub const DEFAULT_LOCK_BUDGET: Duration = Duration::from_secs(30);
/// How long such a guard may be held before the watchdog reports it.
pub const DEFAULT_HOLD_BUDGET: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub struct Mutex<T>(parking_lot::Mutex<T>);

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self(parking_lot::Mutex::new(value))
    }

    pub fn into_inner(self) -> T {
        self.0.into_inner()
    }

    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }

    /// Lock with the process-wide default budget. A timeout is a deadlock
    /// bug in the caller, so most sites treat it as fatal.
    #[track_caller]
    pub fn lock_bounded(&self) -> Result<MutexGuard<'_, T>, WaitError> {
        self.lock_at(
            Deadline::after(DEFAULT_LOCK_BUDGET),
            DEFAULT_HOLD_BUDGET,
            Location::caller(),
        )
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

    #[track_caller]
    pub fn read_bounded(&self) -> Result<impl Deref<Target = T> + '_, WaitError> {
        self.read_for(Deadline::after(DEFAULT_LOCK_BUDGET), DEFAULT_HOLD_BUDGET)
    }

    #[track_caller]
    pub fn write_bounded(&self) -> Result<impl DerefMut<Target = T> + '_, WaitError> {
        self.write_for(Deadline::after(DEFAULT_LOCK_BUDGET), DEFAULT_HOLD_BUDGET)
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
        }
    }

    pub fn set_write_deadline(&mut self, deadline: Deadline) {
        self.write = deadline;
    }
}

fn io_budget(deadline: Deadline) -> io::Result<Duration> {
    let budget = deadline.remaining();
    if budget.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(budget)
}

impl Read for DeadlineTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(io_budget(self.read)?))?;
        self.stream.read(buf)
    }
}

impl Write for DeadlineTcpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream
            .set_write_timeout(Some(io_budget(self.write)?))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests;
