//! Advisory file locks over kernal-api `fs`, with the call shape clud used
//! from `fs4` 0.13: `try_lock_*` returns `Ok(false)` when another holder has
//! the lock, and `unlock` is explicit (dropping the `File` also releases it).
//!
//! Every lock here uses kernal-api's whole-file mode, which keeps fs4's
//! semantics on Windows (`LockFileEx` over the full range) so an older clud
//! build that still locks through fs4 is excluded during an upgrade. On Unix
//! it is the same `flock` either way.

use std::fs::File;
use std::io;
use std::time::Duration;

use crate::sync::Deadline;

/// Lock methods on [`File`]; import the trait to call them.
pub trait FileExt {
    fn lock_exclusive(&self) -> io::Result<()>;
    fn lock_exclusive_until(&self, deadline: Deadline) -> io::Result<()>;
    fn lock_shared(&self) -> io::Result<()>;
    fn try_lock_exclusive(&self) -> io::Result<bool>;
    fn try_lock_shared(&self) -> io::Result<bool>;
    fn unlock(&self) -> io::Result<()>;
}

fn contended(result: io::Result<()>) -> io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if kernal_api::fs_is_lock_conflict(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Wait for a whole-file lock. kernal-api offers whole-file mode only as
/// non-blocking or bounded calls, so retry the non-blocking form with a short
/// capped backoff until it succeeds or fails for a real reason.
fn wait_for(
    file: &File,
    attempt: fn(&File) -> io::Result<()>,
    deadline: Option<Deadline>,
) -> io::Result<()> {
    let mut pause = Duration::from_millis(1);
    loop {
        if contended(attempt(file))? {
            return Ok(());
        }
        let sleep = match deadline {
            Some(deadline) if deadline.remaining().is_zero() => {
                return Err(io::ErrorKind::TimedOut.into())
            }
            Some(deadline) => pause.min(deadline.remaining()),
            None => pause,
        };
        std::thread::sleep(sleep);
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

impl FileExt for File {
    fn lock_exclusive(&self) -> io::Result<()> {
        wait_for(self, kernal_api::fs_try_lock_exclusive_whole, None)
    }

    fn lock_exclusive_until(&self, deadline: Deadline) -> io::Result<()> {
        wait_for(
            self,
            kernal_api::fs_try_lock_exclusive_whole,
            Some(deadline),
        )
    }

    fn lock_shared(&self) -> io::Result<()> {
        wait_for(self, kernal_api::fs_try_lock_shared_whole, None)
    }

    fn try_lock_exclusive(&self) -> io::Result<bool> {
        contended(kernal_api::fs_try_lock_exclusive_whole(self))
    }

    fn try_lock_shared(&self) -> io::Result<bool> {
        contended(kernal_api::fs_try_lock_shared_whole(self))
    }

    fn unlock(&self) -> io::Result<()> {
        kernal_api::fs_unlock_whole(self)
    }
}
