//! Bound concurrent daemon session launches, including those still starting.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::session_registry::{SessionRegistry, CAP_DISABLED};

static SESSIONS: AtomicU64 = AtomicU64::new(0);

pub(super) struct SessionAdmission;

impl SessionAdmission {
    pub(super) fn acquire() -> io::Result<Self> {
        let limit = SessionRegistry::cap_config_from_env().max;
        let mut count = SESSIONS.load(Ordering::Relaxed);
        loop {
            if limit != CAP_DISABLED && count >= limit {
                return Err(io::Error::other(format!(
                    "daemon session limit reached ({limit})"
                )));
            }
            match SESSIONS.compare_exchange_weak(
                count,
                count.saturating_add(1),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(Self),
                Err(current) => count = current,
            }
        }
    }
}

impl Drop for SessionAdmission {
    fn drop(&mut self) {
        SESSIONS.fetch_sub(1, Ordering::Relaxed);
    }
}
