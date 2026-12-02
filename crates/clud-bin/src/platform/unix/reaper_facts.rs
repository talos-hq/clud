//! Unix producer for `crate::reaper_facts::collect_host_facts`.

use crate::reaper_facts::{FactsSnapshot, Signal};

pub fn mark_unavailable(snapshot: &mut FactsSnapshot) {
    // No Windows services session or desktop shell anywhere on Unix.
    snapshot.unavailable.insert(Signal::ServiceSession);
    snapshot.unavailable.insert(Signal::ActiveDesktopShell);
    #[cfg(not(target_os = "linux"))]
    {
        // `/proc` is the only interface here that answers these without
        // linking a platform-specific process-inspection library. On
        // non-Linux Unix the honest answer is "cannot evaluate".
        snapshot.unavailable.insert(Signal::TokenOwner);
        snapshot.unavailable.insert(Signal::ListeningEndpoint);
    }
}

pub fn fill(candidates: &[u32], snapshot: &mut FactsSnapshot) {
    mark_unavailable(snapshot);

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

    #[cfg(target_os = "linux")]
    linux::fill(candidates, snapshot);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashSet;

    use super::FactsSnapshot;

    pub(super) fn fill(candidates: &[u32], snapshot: &mut FactsSnapshot) {
        prune_non_daemon_session_leaders(candidates, snapshot);

        let own_euid = unsafe { libc::geteuid() };
        for &pid in candidates {
            if let Some(euid) = effective_uid(pid) {
                if euid != own_euid {
                    snapshot.foreign_owner.insert(pid);
                }
            }
        }

        let survivors: Vec<u32> = candidates
            .iter()
            .copied()
            .filter(|pid| !snapshot.foreign_owner.contains(pid))
            .collect();
        if survivors.is_empty() {
            return;
        }

        let listening = listening_inodes();
        if listening.is_empty() {
            return;
        }
        snapshot.listening = survivors
            .into_iter()
            .filter(|pid| owns_any_socket(*pid, &listening))
            .collect();
    }

    /// Disqualify Linux `SessionLeader` candidates that are provably not
    /// host-level detached daemons (#3063):
    ///
    /// 1. **Controlling terminal (`tty_nr != 0`)**: a PTY session leader (e.g.
    ///    `claude`, `codex`, interactive shell) calls `setsid()` + `TIOCSCTTY`,
    ///    so `getsid(pid) == pid` even though it is attached to a terminal.
    /// 2. **Abandoned private mount namespace**: `libfuse` helpers such as
    ///    `erofsfuse` call `setsid()` in `fuse_daemonize()`. When launched
    ///    inside an ephemeral `unshare -rm` mount namespace whose workload has
    ///    exited, no live process outside the sweep's candidate set shares that
    ///    namespace, so nobody on the host can reach the mount and killing the
    ///    remaining candidates lets the kernel tear the namespace down cleanly.
    ///
    /// Fails closed on unreadable `/proc` metadata so a transient permission or
    /// race error never strips protection. Any candidate disqualified here is
    /// still evaluated for `ForeignTokenOwner`, `DeclaredDaemon`, and
    /// `ListeningEndpoint`.
    fn prune_non_daemon_session_leaders(candidates: &[u32], snapshot: &mut FactsSnapshot) {
        if snapshot.session_leaders.is_empty() {
            return;
        }

        snapshot
            .session_leaders
            .retain(|&pid| !has_controlling_tty(pid));
        if snapshot.session_leaders.is_empty() {
            return;
        }

        let Some(own_mnt_ns) = read_mount_ns_path("/proc/self/ns/mnt") else {
            return;
        };
        let foreign_leaders: Vec<(u32, String)> = snapshot
            .session_leaders
            .iter()
            .copied()
            .filter_map(|pid| {
                let ns = read_mount_ns_path(&format!("/proc/{pid}/ns/mnt"))?;
                (ns != own_mnt_ns).then_some((pid, ns))
            })
            .collect();
        if foreign_leaders.is_empty() {
            return;
        }

        let target_namespaces: HashSet<&str> =
            foreign_leaders.iter().map(|(_, ns)| ns.as_str()).collect();
        let candidate_set: HashSet<u32> = candidates.iter().copied().collect();
        let Some(active_namespaces) =
            namespaces_with_external_occupants(&target_namespaces, &candidate_set)
        else {
            return;
        };

        let abandoned = abandoned_private_mount_namespace_pids(
            &own_mnt_ns,
            &foreign_leaders,
            &active_namespaces,
        );
        snapshot
            .session_leaders
            .retain(|pid| !abandoned.contains(pid));
    }

    fn has_controlling_tty(pid: u32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        parse_proc_stat_tty_nr(&stat).is_some_and(|tty_nr| tty_nr != 0)
    }

    /// Parse field 7 (`tty_nr`) from a `/proc/<pid>/stat` line.
    ///
    /// `comm` sits inside `(...)` and may contain spaces or parentheses, so we
    /// split after the *last* `')'`. After `") "`, the whitespace-delimited
    /// fields are `state`, `ppid`, `pgrp`, `session`, `tty_nr` (index 4).
    pub(super) fn parse_proc_stat_tty_nr(stat: &str) -> Option<i32> {
        let close = stat.rfind(')')?;
        stat[close + 1..].split_whitespace().nth(4)?.parse().ok()
    }

    fn read_mount_ns_path(path: &str) -> Option<String> {
        std::fs::read_link(path)
            .ok()
            .map(|target| target.to_string_lossy().into_owned())
    }

    /// Scan `/proc/[0-9]*/ns/mnt` once to find which of `target_namespaces`
    /// still contain at least one live process outside `candidate_set`.
    ///
    /// Returns `None` if `/proc` itself cannot be enumerated so callers fail
    /// closed rather than assuming every foreign namespace is abandoned.
    fn namespaces_with_external_occupants(
        target_namespaces: &HashSet<&str>,
        candidate_set: &HashSet<u32>,
    ) -> Option<HashSet<String>> {
        let entries = std::fs::read_dir("/proc").ok()?;
        let mut active = HashSet::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if candidate_set.contains(&pid) {
                continue;
            }
            let Some(ns) = read_mount_ns_path(&format!("/proc/{pid}/ns/mnt")) else {
                continue;
            };
            if target_namespaces.contains(ns.as_str()) {
                active.insert(ns);
                if active.len() == target_namespaces.len() {
                    break;
                }
            }
        }
        Some(active)
    }

    /// Pure decision helper (DD-024): return the candidate PIDs whose mount
    /// namespace differs from `own_mnt_ns` and has no live external occupant.
    pub(super) fn abandoned_private_mount_namespace_pids(
        own_mnt_ns: &str,
        candidate_namespaces: &[(u32, String)],
        active_namespaces: &HashSet<String>,
    ) -> HashSet<u32> {
        candidate_namespaces
            .iter()
            .filter(|(_, ns)| ns != own_mnt_ns && !active_namespaces.contains(ns))
            .map(|(pid, _)| *pid)
            .collect()
    }

    /// Effective uid from `/proc/<pid>/status`'s `Uid:` line, whose four
    /// fields are real / effective / saved-set / filesystem.
    fn effective_uid(pid: u32) -> Option<u32> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let line = status.lines().find(|line| line.starts_with("Uid:"))?;
        line.split_whitespace().nth(2)?.parse().ok()
    }

    /// Inodes of every listening socket on the host: TCP over both address
    /// families, plus unix-domain sockets (the POSIX analogue of a Windows
    /// named pipe, and how a language server or build cache is typically
    /// reached).
    fn listening_inodes() -> HashSet<u64> {
        let mut inodes = HashSet::new();
        for family in ["/proc/net/tcp", "/proc/net/tcp6"] {
            collect_tcp_listeners(family, &mut inodes);
        }
        collect_unix_listeners(&mut inodes);
        inodes
    }

    /// `/proc/net/tcp{,6}` columns: `sl local rem st ... uid timeout inode`.
    /// State `0A` is `TCP_LISTEN`.
    fn collect_tcp_listeners(path: &str, out: &mut HashSet<u64>) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        for line in text.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() > 9 && fields[3] == "0A" {
                if let Ok(inode) = fields[9].parse::<u64>() {
                    out.insert(inode);
                }
            }
        }
    }

    /// `/proc/net/unix` columns end with `... st inode path`. `st` is `01`
    /// for a listening (unconnected, accepting) socket.
    fn collect_unix_listeners(out: &mut HashSet<u64>) {
        let Ok(text) = std::fs::read_to_string("/proc/net/unix") else {
            return;
        };
        for line in text.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() > 6 && fields[5] == "01" {
                if let Ok(inode) = fields[6].parse::<u64>() {
                    out.insert(inode);
                }
            }
        }
    }

    /// Does `pid` hold a descriptor onto any of `listening`?
    ///
    /// Bounded by the candidate set, not the host: we read one process's
    /// `fd` directory per candidate, never the whole `/proc` tree.
    fn owns_any_socket(pid: u32, listening: &HashSet<u64>) -> bool {
        let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            return false;
        };
        for entry in entries.flatten() {
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            let Some(inode) = target
                .to_str()
                .and_then(|link| link.strip_prefix("socket:["))
                .and_then(|rest| rest.strip_suffix(']'))
                .and_then(|digits| digits.parse::<u64>().ok())
            else {
                continue;
            };
            if listening.contains(&inode) {
                return true;
            }
        }
        false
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

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_stat_tty_nr_parses_detached_pty_and_parenthesized_comm() {
        let detached = "2229476 (erofsfuse) S 2450 2229476 2229476 0 -1 4194368";
        let with_pty = "308108 (claude) S 307086 308108 308108 34817 308108 4194304";
        let nested_parens = "42 (foo (bar) baz) S 1 42 42 34826 42 0";
        assert_eq!(super::linux::parse_proc_stat_tty_nr(detached), Some(0));
        assert_eq!(super::linux::parse_proc_stat_tty_nr(with_pty), Some(34817));
        assert_eq!(
            super::linux::parse_proc_stat_tty_nr(nested_parens),
            Some(34826)
        );
        assert_eq!(super::linux::parse_proc_stat_tty_nr("malformed"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn abandoned_private_mount_namespace_disqualifies_only_unreachable_namespaces() {
        let own = "mnt:[4026531832]";
        let candidates = vec![
            (10, own.to_string()),
            (20, "mnt:[4026533447]".to_string()),
            (21, "mnt:[4026533450]".to_string()),
            (22, "mnt:[4026533450]".to_string()),
            (30, "mnt:[4026539999]".to_string()),
        ];
        // Namespace 4026539999 still has a live non-candidate occupant.
        let active = HashSet::from(["mnt:[4026539999]".to_string()]);
        let abandoned =
            super::linux::abandoned_private_mount_namespace_pids(own, &candidates, &active);

        assert!(
            !abandoned.contains(&10),
            "host mount namespace stays spared"
        );
        assert!(
            abandoned.contains(&20),
            "sole candidate in private mount namespace is abandoned"
        );
        assert!(
            abandoned.contains(&21) && abandoned.contains(&22),
            "candidates sharing an abandoned private mount namespace are all abandoned"
        );
        assert!(
            !abandoned.contains(&30),
            "private mount namespace with an external occupant stays spared"
        );
    }
}
