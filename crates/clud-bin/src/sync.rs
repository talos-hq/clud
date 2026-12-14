//! Deadline-aware synchronization shared by clud and its test binaries.

pub use clud_sync::*;

#[cfg(test)]
use std::sync::{LockResult, Mutex, MutexGuard};
#[cfg(test)]
use std::thread;
#[cfg(test)]
use std::time::Duration;

/// A one-shot rendezvous. If any participant times out, all participants
/// observe the failure. Used to coordinate test threads.
#[cfg(test)]
pub(crate) struct Rendezvous {
    remaining: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl Rendezvous {
    const FAILED: usize = usize::MAX;

    pub(crate) fn new(participants: usize) -> Self {
        assert!((1..Self::FAILED).contains(&participants));
        Self {
            remaining: std::sync::atomic::AtomicUsize::new(participants),
        }
    }

    pub(crate) fn wait(&self, deadline: Deadline) -> Result<(), TimedOut> {
        use std::sync::atomic::Ordering::SeqCst;

        let mut count = self.remaining.load(SeqCst);
        while (1..Self::FAILED).contains(&count) {
            match self
                .remaining
                .compare_exchange_weak(count, count - 1, SeqCst, SeqCst)
            {
                Ok(_) => break,
                Err(current) => count = current,
            }
        }
        loop {
            match self.remaining.load(SeqCst) {
                0 => return Ok(()),
                Self::FAILED => return Err(TimedOut),
                count => {
                    let remaining = deadline.remaining();
                    if remaining.is_zero() {
                        let _ =
                            self.remaining
                                .compare_exchange(count, Self::FAILED, SeqCst, SeqCst);
                    } else {
                        thread::sleep(remaining.min(Duration::from_millis(2)));
                    }
                }
            }
        }
    }
}

/// Most unit-test critical sections protect only fixture bookkeeping.
#[cfg(test)]
#[track_caller]
pub(crate) fn lock_for_test<T>(mutex: &Mutex<T>) -> LockResult<Held<MutexGuard<'_, T>>> {
    lock_until(mutex, Deadline::after(Duration::from_secs(5)))
        .expect("fixture lock exceeded the test deadline")
}
