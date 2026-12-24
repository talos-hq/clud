//! Shared POSIX producer helpers for `crate::reaper_facts::collect_host_facts`.

use crate::reaper_facts::{FactsSnapshot, Signal};

pub(in crate::platform) fn mark_posix_unavailable(snapshot: &mut FactsSnapshot) {
    // No Windows services session or desktop shell anywhere on POSIX.
    snapshot.unavailable.insert(Signal::ServiceSession);
    snapshot.unavailable.insert(Signal::ActiveDesktopShell);
}

pub(in crate::platform) fn fill_session_leaders(candidates: &[u32], snapshot: &mut FactsSnapshot) {
    // A separate session is evidence of deliberate detachment only for
    // the process that leads it. Ordinary workers also inherit the session
    // of a PTY or wrapper whose leader can outlive their clud invocation.
    let own_session = unsafe { libc::getsid(0) };
    if own_session >= 0 {
        for &pid in candidates {
            let session = unsafe { libc::getsid(pid as libc::pid_t) };
            if session > 0 && session != own_session && session as u32 == pid {
                snapshot.session_leaders.insert(pid);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::reaper_facts::{collect_host_facts, ProcessFacts};

    /// Our own process is in our own session, so it must not be mistaken for a
    /// detached daemon — the signal has to distinguish, not blanket-spare.
    #[test]
    fn our_own_process_is_not_a_session_leader_by_this_signal() {
        let facts = collect_host_facts(&[std::process::id()], &HashSet::new(), Vec::new());
        assert_eq!(facts.is_session_leader(std::process::id()), Some(false));
    }
}
