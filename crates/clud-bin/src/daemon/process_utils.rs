use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, Signal, System};

use crate::process_identity::{ProcessIdentity, VerifiedKillableProcess};

/// Minimal sysinfo refresh: just the parent-PID graph, no CPU/memory/cmdline.
/// `System::new_all()` enumerates every process's full metadata and takes
/// **tens of seconds on Windows** (the same trap that `process_tree::kill_tree`
/// already documents). For the signal helpers and batched sweeps we only
/// need the PID graph, which the minimal refresh provides in sub-second time
/// — critical on the `clud kill --all` path where a daemon-terminate request
/// calls into these helpers multiple times per session.
fn fresh_minimal_system() -> System {
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    system
}

/// Bare-PID liveness. Prefer [`identity_is_alive`] anywhere the PID came out
/// of persisted state: this answers "is *some* process holding that number",
/// which after PID reuse is not the same question (issue #558).
pub(super) fn pid_is_alive(pid: u32) -> bool {
    ProcessIdentity::observe(pid).is_some()
}

/// Liveness of a specific process, not merely of a PID.
///
/// `false` both when the PID is gone and when it has been recycled onto an
/// unrelated process. Looks up only `identity.pid`: `ensure_daemon` runs this
/// on every call, and a full process-table refresh here made each reconnect
/// attempt read every `/proc/<pid>/stat` on the machine (#1981).
pub(super) fn identity_is_alive(identity: &ProcessIdentity) -> bool {
    identity.is_live()
}

/// A minimal-refresh `System` snapshot for batched liveness checks.
///
/// A caller reconciling many records refreshes once and reuses this across
/// every [`identity_alive_in`] call, instead of one [`identity_is_alive`]
/// lookup per record.
pub(super) fn refreshed_minimal_system() -> System {
    fresh_minimal_system()
}

/// Batched form of [`identity_is_alive`] against an already-refreshed `System`.
pub(super) fn identity_alive_in(system: &System, identity: &ProcessIdentity) -> bool {
    ProcessIdentity::observe_in(system, identity.pid)
        .is_some_and(|observed| identity.matches(&observed))
}

/// Identity-guarded [`signal_verified_tree`].
///
/// Does nothing at all if the recorded process is gone — including when a
/// different process has since inherited its PID. This is the variant every
/// caller working from a stored PID must use: signalling the wrong tree is
/// unrecoverable in a way that failing to signal is not.
pub(super) fn signal_process_tree_as(identity: &ProcessIdentity, signal: Signal) {
    let system = fresh_minimal_system();
    let Some(verified) = identity.verify_killable_in(&system) else {
        return;
    };
    signal_tree_in(&system, Pid::from_u32(verified.pid()), signal);
}

/// Signal a process tree whose root identity was verified into a
/// [`VerifiedKillableProcess`]. Re-checks the identity against the refreshed
/// snapshot before signalling.
pub(super) fn signal_verified_tree(target: VerifiedKillableProcess, signal: Signal) {
    signal_process_tree_as(&target.identity(), signal);
}

/// Identity-guarded signal to exactly one process, never its descendants.
///
/// Returns `true` only when the platform accepted the signal. `false` covers a
/// gone or recycled pid and a signal the host cannot deliver (sysinfo reports
/// `Signal::Term` as unsupported on Windows).
pub(super) fn signal_process_as(identity: &ProcessIdentity, signal: Signal) -> bool {
    let system = fresh_minimal_system();
    let Some(observed) = ProcessIdentity::observe_in(&system, identity.pid) else {
        return false;
    };
    if !identity.matches(&observed) {
        return false;
    }
    let Some(process) = system.process(Pid::from_u32(identity.pid)) else {
        return false;
    };
    process.kill_with(signal).unwrap_or(false)
}

/// Shared tail of verified signal helpers: walk the recorded tree leaves-first
/// and signal it. `system` must already be refreshed, and the caller owns the
/// live identity verification check.
fn signal_tree_in(system: &System, root: Pid, signal: Signal) {
    let mut descendants = descendant_pids(system, root);
    descendants.reverse();
    descendants.push(root);
    for pid in descendants {
        if let Some(process) = system.process(pid) {
            let _ = process.kill_with(signal);
            if matches!(signal, Signal::Kill) {
                let _ = process.kill();
            }
        }
    }
}

/// Descendants of `root`, through the start-time-gated index every clud tree
/// walk shares (`process_tree::children_index`, #1738): a stale parent PID that
/// Windows recycled onto `root` must not pull an older process into the kill.
pub(super) fn descendant_pids(system: &System, root: Pid) -> Vec<Pid> {
    crate::process_tree::descendant_pids(system, root)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read syscalls made by the calling thread, which parallel tests do not
    /// disturb. `None` off Linux, where procfs has no such counter.
    fn thread_read_syscalls() -> Option<u64> {
        std::fs::read_to_string("/proc/thread-self/io")
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("syscr: "))?
            .trim()
            .parse()
            .ok()
    }

    /// #1981: `ensure_daemon` probes the daemon through `identity_is_alive`, so
    /// it must read only the probed PID's procfs entries, never the whole table.
    #[test]
    fn identity_probe_reads_only_the_probed_pid() {
        let identity = ProcessIdentity::observe(std::process::id()).unwrap();
        let Some(before) = thread_read_syscalls() else {
            return;
        };
        assert!(identity_is_alive(&identity));
        let reads = thread_read_syscalls().unwrap() - before;
        // A handful of the probed PID's own files, each read to EOF, plus the
        // counter read itself. A full refresh reads a stat file for every
        // process and task on the host (about 5,500 in #1981).
        assert!(reads <= 32, "one liveness probe made {reads} read syscalls");
    }

    #[test]
    fn liveness_probes_find_a_live_process() {
        let identity = ProcessIdentity::observe(std::process::id()).unwrap();
        assert!(identity_is_alive(&identity));
        assert!(pid_is_alive(identity.pid));
    }

    #[test]
    fn identity_probe_rejects_a_recycled_pid() {
        let identity = ProcessIdentity::observe(std::process::id()).unwrap();
        let recycled = ProcessIdentity::new(identity.pid, identity.start_time + 1);
        assert!(!identity_is_alive(&recycled));
    }
}
