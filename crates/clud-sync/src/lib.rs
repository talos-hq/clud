//! Deadline-aware synchronization for clud.

use std::ops::{Deref, DerefMut};
use std::sync::{
    mpsc, Condvar, LockResult, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard,
    RwLockWriteGuard, TryLockError, TryLockResult, WaitTimeoutResult,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

mod watchdog;

/// Absolute monotonic deadline that can be shared across blocking operations.
#[derive(Debug, Clone, Copy)]
pub struct Deadline(Instant);

impl Deadline {
    pub fn after(budget: Duration) -> Self {
        Self(Instant::now() + budget)
    }

    pub fn remaining(self) -> Duration {
        self.0.saturating_duration_since(Instant::now())
    }
}

/// The operation did not finish before its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("operation timed out")]
pub struct TimedOut;

/// Wait until the predicate clears, including across spurious wakeups.
/// The caller decides how to recover the protected state from poisoning
/// before calling this function. If another holder poisons it while we wait,
/// keep waiting on the recovered state, as with the original clud waits.
pub fn wait_until<'a, T>(
    cv: &Condvar,
    held: Held<MutexGuard<'a, T>>,
    deadline: Deadline,
    mut pending: impl FnMut(&T) -> bool,
) -> Result<MutexGuard<'a, T>, TimedOut> {
    // Condvar releases the mutex while it waits, so this interval does not
    // count as holding the lock.
    let Held {
        guard,
        _ticket: ticket,
    } = held;
    drop(ticket);
    let (guard, result) = cv
        .wait_timeout_while(guard, deadline.remaining(), |value| pending(value))
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if result.timed_out() {
        Err(TimedOut)
    } else {
        Ok(guard)
    }
}

/// Wait for one notification or the deadline. Callers must recheck their
/// condition because the wakeup can be spurious.
#[track_caller]
pub fn wait_for_change<'a, T>(
    cv: &Condvar,
    held: Held<MutexGuard<'a, T>>,
    wait_deadline: Deadline,
    hold_budget: Duration,
) -> (Held<MutexGuard<'a, T>>, WaitTimeoutResult) {
    let Held {
        guard,
        _ticket: ticket,
    } = held;
    drop(ticket);
    let (guard, result) = cv
        .wait_timeout(guard, wait_deadline.remaining())
        .unwrap_or_else(PoisonError::into_inner);
    let held = Held {
        guard,
        _ticket: watchdog::Ticket::new(
            Deadline::after(hold_budget),
            std::panic::Location::caller(),
        ),
    };
    (held, result)
}

/// Receive by an absolute deadline, distinguishing disconnection from timeout.
pub fn recv<T>(
    receiver: &mpsc::Receiver<T>,
    deadline: Deadline,
) -> Result<T, mpsc::RecvTimeoutError> {
    receiver.recv_timeout(deadline.remaining())
}

/// A timed-out join returns ownership of the unfinished worker.
pub struct JoinTimedOut<T> {
    pub handle: JoinHandle<T>,
}

impl<T> std::fmt::Debug for JoinTimedOut<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("JoinTimedOut").field("handle", &self.handle).finish()
    }
}

/// Join a worker by a deadline. Return its handle on timeout so the owner
/// can cancel or continue tracking the worker.
pub fn join<T>(
    handle: JoinHandle<T>,
    deadline: Deadline,
) -> Result<thread::Result<T>, JoinTimedOut<T>> {
    const POLL_INTERVAL: Duration = Duration::from_millis(2);
    while !handle.is_finished() {
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(JoinTimedOut { handle });
        }
        thread::sleep(remaining.min(POLL_INTERVAL));
    }
    Ok(handle.join())
}

/// A guard with a watchdog registration. The registration is dropped after
/// the guard releases the lock.
pub struct Held<G> {
    guard: G,
    _ticket: watchdog::Ticket,
}

impl<G: Deref> Deref for Held<G> {
    type Target = G::Target;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<G: DerefMut> DerefMut for Held<G> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl<G: std::fmt::Debug> std::fmt::Debug for Held<G> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.guard.fmt(f)
    }
}

/// A deadline failure contains no guard. A poisoned acquisition still
/// contains the guard, letting the caller preserve its poison policy.
pub type Acquisition<G> = Result<LockResult<Held<G>>, TimedOut>;

/// Acquire a standard mutex by a deadline, retaining its poison semantics.
#[track_caller]
pub fn lock_until<T>(mutex: &Mutex<T>, deadline: Deadline) -> Acquisition<MutexGuard<'_, T>> {
    acquire_until(deadline, || mutex.try_lock())
}

/// Acquire a shared guard by a deadline.
#[track_caller]
pub fn read_until<T>(lock: &RwLock<T>, deadline: Deadline) -> Acquisition<RwLockReadGuard<'_, T>> {
    acquire_until(deadline, || lock.try_read())
}

/// Acquire an exclusive guard by a deadline.
#[track_caller]
pub fn write_until<T>(
    lock: &RwLock<T>,
    deadline: Deadline,
) -> Acquisition<RwLockWriteGuard<'_, T>> {
    acquire_until(deadline, || lock.try_write())
}

/// Run a synchronous operation with exclusive access until the acquisition
/// deadline, recovering protected state from poison.
#[track_caller]
pub fn with_mutex_until<T, R>(
    mutex: &Mutex<T>,
    deadline: Deadline,
    operation: impl FnOnce(&mut T) -> R,
) -> Result<R, TimedOut> {
    let mut guard = lock_until(mutex, deadline)?.unwrap_or_else(PoisonError::into_inner);
    Ok(operation(&mut guard))
}

#[track_caller]
fn acquire_until<G>(
    deadline: Deadline,
    mut try_acquire: impl FnMut() -> TryLockResult<G>,
) -> Acquisition<G> {
    const MAX_BACKOFF: Duration = Duration::from_millis(2);
    let at = std::panic::Location::caller();
    let mut backoff = Duration::from_micros(50);
    loop {
        match try_acquire() {
            Ok(guard) => {
                return Ok(Ok(Held {
                    guard,
                    _ticket: watchdog::Ticket::new(deadline, at),
                }));
            }
            Err(TryLockError::Poisoned(err)) => {
                let held = Held {
                    guard: err.into_inner(),
                    _ticket: watchdog::Ticket::new(deadline, at),
                };
                return Ok(Err(PoisonError::new(held)));
            }
            Err(TryLockError::WouldBlock) => {}
        }
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(TimedOut);
        }
        thread::sleep(remaining.min(backoff));
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Wait for a child to exit without closing over its ownership. On timeout
/// the caller can terminate it or keep supervising it.
pub fn wait_child(
    child: &mut std::process::Child,
    deadline: Deadline,
) -> std::io::Result<std::process::ExitStatus> {
    const POLL_INTERVAL: Duration = Duration::from_millis(10);
    drop(child.stdin.take());
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, TimedOut));
        }
        thread::sleep(remaining.min(POLL_INTERVAL));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contended_lock_returns_timeout_and_remains_usable() {
        let lock = Mutex::new(0);
        let guard = lock.try_lock().unwrap();
        let deadline = Deadline::after(Duration::ZERO);
        assert_eq!(with_mutex_until(&lock, deadline, |_| ()), Err(TimedOut));
        drop(guard);
        assert_eq!(with_mutex_until(&lock, deadline, |value| *value), Ok(0));
    }

    #[test]
    fn join_timeout_preserves_the_worker_handle() {
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || rx.recv_timeout(Duration::from_secs(5)));
        let expired = Deadline::after(Duration::ZERO);
        let pending = join(worker, expired).expect_err("worker is still waiting for a message");
        tx.send(42).unwrap();
        let deadline = Deadline::after(Duration::from_secs(5));
        assert_eq!(
            join(pending.handle, deadline).unwrap().unwrap().unwrap(),
            42
        );
    }
}
