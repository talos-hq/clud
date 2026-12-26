//! Bound concurrent daemon session launches, including those still starting.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::session_registry::{CapConfig, CAP_DISABLED};

static SESSIONS: AtomicU64 = AtomicU64::new(0);

pub(super) struct SessionAdmission;

impl SessionAdmission {
    /// `no_max_instances` admits a `--no-max-instances` launch past the cap.
    /// It still takes a slot, so later capped launches count it (#3474).
    pub(super) fn acquire(no_max_instances: bool) -> io::Result<Self> {
        reserve(&SESSIONS, CapConfig::for_launch(no_max_instances).max)?;
        Ok(Self)
    }
}

fn reserve(sessions: &AtomicU64, limit: u64) -> io::Result<()> {
    let mut count = sessions.load(Ordering::Relaxed);
    loop {
        if limit != CAP_DISABLED && count >= limit {
            return Err(io::Error::other(format!(
                "daemon session limit reached ({limit}); pass --no-max-instances to launch anyway"
            )));
        }
        match sessions.compare_exchange_weak(
            count,
            count.saturating_add(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(()),
            Err(current) => count = current,
        }
    }
}

impl Drop for SessionAdmission {
    fn drop(&mut self) {
        SESSIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_max_instances_is_admitted_at_the_limit_and_still_counted_3474() {
        let sessions = AtomicU64::new(1);
        assert!(reserve(&sessions, 1).is_err());
        assert_eq!(sessions.load(Ordering::Relaxed), 1);

        reserve(&sessions, CapConfig::for_launch(true).max).expect("uncapped launch");
        assert_eq!(sessions.load(Ordering::Relaxed), 2);
        assert!(reserve(&sessions, 2).is_err());
    }
}
