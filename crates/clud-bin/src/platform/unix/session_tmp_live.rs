//! Recognize protected desktop infrastructure, own ancestors, foreign
//! namespaces, and Yama `ptrace_scope` restrictions without trusting argv[0]
//! alone (#2802).
//!
//! Linux intentionally hides cwd/environ for privilege-bearing desktop
//! services, ancestor processes under `ptrace_scope >= 1`, and processes inside
//! foreign user/PID namespaces. World-readable `/proc/<pid>/status` (`Tgid`,
//! `PPid`, `NSpid`) and `/proc/<pid>/uid_map` allow classifying those without
//! ptrace privileges.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Clone, Debug)]
struct Process {
    parent: u32,
    comm: String,
    cgroup: String,
    command: Vec<String>,
}

fn read_process(pid: u32) -> Option<Process> {
    let root = std::path::PathBuf::from(format!("/proc/{pid}"));
    let status = fs::read_to_string(root.join("status")).ok()?;
    let parent = status.lines().find_map(|line| {
        line.strip_prefix("PPid:")
            .and_then(|s| s.trim().parse().ok())
    })?;
    let cgroup = fs::read_to_string(root.join("cgroup"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?
        .to_string();
    let command = fs::read(root.join("cmdline"))
        .ok()?
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| std::str::from_utf8(s).map(str::to_string))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some(Process {
        parent,
        comm: fs::read_to_string(root.join("comm"))
            .ok()?
            .trim()
            .to_string(),
        cgroup,
        command,
    })
}

/// `(real uid, effective uid, parent pid)` from `/proc/<pid>/status`.
fn read_credentials(pid: u32) -> Option<(u32, u32, u32)> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let field = |key: &str| status.lines().find_map(|line| line.strip_prefix(key));
    let mut uids = field("Uid:")?.split_whitespace().map(str::parse::<u32>);
    Some((
        uids.next()?.ok()?,
        uids.next()?.ok()?,
        field("PPid:")?.trim().parse().ok()?,
    ))
}

/// `pid` runs as root with our real uid, and climbing through only such
/// processes reaches one of ours whose cwd is readable.
fn setuid_root_child(
    pid: u32,
    me: u32,
    credentials: &impl Fn(u32) -> Option<(u32, u32, u32)>,
    readable: &impl Fn(u32) -> bool,
) -> bool {
    let elevated = |real: u32, effective: u32| me != 0 && real == me && effective == 0;
    let Some((real, effective, mut parent)) = credentials(pid) else {
        return false;
    };
    if !elevated(real, effective) {
        return false;
    }
    // sudo with a pty puts a second sudo between the command and the shell.
    for _ in 0..4 {
        if parent <= 1 {
            return false;
        }
        let Some((real, effective, next)) = credentials(parent) else {
            return false;
        };
        if real == me && effective == me {
            return readable(parent);
        }
        if !elevated(real, effective) {
            return false;
        }
        parent = next;
    }
    false
}

#[cfg(test)]
mod setuid_tests {
    use super::setuid_root_child;

    #[test]
    fn only_root_elevation_under_a_readable_parent_of_ours_is_explained() {
        // 10 shell, 11 sudo, 12 sudo monitor; 20 ssh-agent-like (not root);
        // 30 sudo under init; 40 another user's setuid process.
        let table = |pid: u32| match pid {
            10 => Some((1000, 1000, 1)),
            11 => Some((1000, 0, 10)),
            12 => Some((1000, 0, 11)),
            20 => Some((1000, 1000, 10)),
            30 => Some((1000, 0, 1)),
            40 => Some((1001, 0, 10)),
            _ => None,
        };
        let readable = |pid: u32| pid == 10;
        assert!(setuid_root_child(11, 1000, &table, &readable));
        assert!(setuid_root_child(12, 1000, &table, &readable));
        for pid in [10, 20, 30, 40, 99] {
            assert!(!setuid_root_child(pid, 1000, &table, &readable), "{pid}");
        }
        assert!(!setuid_root_child(11, 1000, &table, &|_| false));
    }
}

fn trusted_program(command: &str) -> bool {
    let path = Path::new(command);
    path.is_absolute()
        && root_controlled_path(path, &mut 40, &inspect_entry)
        && fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
}

struct PathEntry {
    controlled: bool,
    link_target: Option<std::path::PathBuf>,
}

fn inspect_entry(path: &Path) -> Option<PathEntry> {
    let meta = fs::symlink_metadata(path).ok()?;
    let controlled = meta.uid() == 0
        && (meta.file_type().is_symlink()
            || meta.mode() & 0o022 == 0
            // Sticky root-owned directories cannot have their existing
            // root-owned children replaced by another user (e.g. /nix/store).
            || (meta.is_dir() && meta.mode() & 0o1000 != 0));
    let link_target = if meta.file_type().is_symlink() {
        Some(fs::read_link(path).ok()?)
    } else {
        None
    };
    Some(PathEntry {
        controlled,
        link_target,
    })
}

fn root_controlled_path(
    path: &Path,
    remaining_links: &mut usize,
    inspect: &impl Fn(&Path) -> Option<PathEntry>,
) -> bool {
    if !path.is_absolute() {
        return false;
    }
    for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let Some(entry) = inspect(ancestor) else {
            return false;
        };
        if !entry.controlled {
            return false;
        }
        if let Some(target) = entry.link_target {
            if *remaining_links == 0 {
                return false;
            }
            *remaining_links -= 1;
            let target = if target.is_absolute() {
                target
            } else {
                let Some(parent) = ancestor.parent() else {
                    return false;
                };
                parent.join(target)
            };
            // Verify each target path before following the remainder. Final
            // canonicalization alone can hide a writable trampoline that
            // links back into a root-owned package directory.
            if !root_controlled_path(&target, remaining_links, inspect) {
                return false;
            }
        }
    }
    true
}

fn program_matches_any(process: &Process, programs: &[&str], comm: &[&str]) -> bool {
    comm.contains(&process.comm.as_str())
        && process.command.first().is_some_and(|command| {
            Path::new(command)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| programs.contains(&name))
        })
}

fn program_matches(process: &Process, program: &str, comm: &[&str]) -> bool {
    program_matches_any(process, &[program], comm)
}

fn manager(process: &Process, scope: &str, trusted: &impl Fn(&str) -> bool) -> bool {
    process.parent == 1
        && process.cgroup == format!("{scope}/init.scope")
        && program_matches(process, "systemd", &["systemd"])
        && process.command.iter().any(|arg| arg == "--user")
        && process.command.first().is_some_and(|path| trusted(path))
}

fn portal_helper(
    process: &Process,
    parent: &Process,
    scope: &str,
    uid: u32,
    read: &impl Fn(u32) -> Option<Process>,
    trusted: &impl Fn(&str) -> bool,
) -> bool {
    let options = process
        .command
        .get(2)
        .map(|options| options.split(',').collect::<Vec<_>>())
        .unwrap_or_default();
    let expected = [
        "rw",
        "nosuid",
        "nodev",
        "fsname=portal",
        "auto_unmount",
        "subtype=portal",
    ];
    process.cgroup == format!("{scope}/session.slice/xdg-document-portal.service")
        && parent.cgroup == process.cgroup
        && program_matches(process, "fusermount3", &["fusermount3"])
        && process.command.first().is_some_and(|path| trusted(path))
        && process.command.len() == 5
        && process.command[1] == "-o"
        && process
            .command
            .ends_with(&["--".to_string(), format!("/run/user/{uid}/doc")])
        && options.len() == expected.len()
        && expected.iter().all(|option| options.contains(option))
        && program_matches(
            parent,
            "xdg-document-portal",
            &["xdg-document-po", ".xdg-document-p"],
        )
        && parent.command.first().is_some_and(|path| trusted(path))
        && read(parent.parent)
            .is_some_and(|manager_process| manager(&manager_process, scope, trusted))
}

fn compositor(
    process: &Process,
    scope: &str,
    read: &impl Fn(u32) -> Option<Process>,
    trusted: &impl Fn(&str) -> bool,
) -> bool {
    let matches = process.cgroup == format!("{scope}/session.slice/plasma-kwin_wayland.service")
        && program_matches(
            process,
            "kwin_wayland",
            &["kwin_wayland", ".kwin_wayland-w"],
        )
        && process.command.first().is_some_and(|path| trusted(path));
    if !matches {
        return false;
    }
    let Some(parent) = read(process.parent) else {
        return false;
    };
    if manager(&parent, scope, trusted) {
        return true;
    }
    // NixOS starts KWin through its root-owned wrapper in the same service.
    parent.cgroup == process.cgroup
        && program_matches(
            &parent,
            "kwin_wayland_wrapper",
            &["kwin_wayland_w", ".kwin_wayland_w"],
        )
        && parent.command.first().is_some_and(|path| trusted(path))
        && read(parent.parent)
            .is_some_and(|manager_process| manager(&manager_process, scope, trusted))
}

fn screen_locker(
    process: &Process,
    parent: &Process,
    scope: &str,
    read: &impl Fn(u32) -> Option<Process>,
    trusted: &impl Fn(&str) -> bool,
) -> bool {
    process.cgroup == format!("{scope}/session.slice/plasma-kwin_wayland.service")
        && program_matches_any(
            process,
            &["kscreenlocker_greet", ".kscreenlocker_greet-wrapped"],
            &["kscreenlocker_g", "kscreenlocker_greet", ".kscreenlocker_"],
        )
        && process.command.first().is_some_and(|path| trusted(path))
        && compositor(parent, scope, read, trusted)
}

fn verified_service(
    process: &Process,
    uid: u32,
    read: &impl Fn(u32) -> Option<Process>,
    trusted: &impl Fn(&str) -> bool,
) -> bool {
    let scope = format!("/user.slice/user-{uid}.slice/user@{uid}.service");
    if !read(1).is_some_and(|init| init.comm == "systemd" && init.parent == 0) {
        return false;
    }
    if manager(process, &scope, trusted) || compositor(process, &scope, read, trusted) {
        return true;
    }
    let Some(parent) = read(process.parent) else {
        return false;
    };
    if process.comm == "(sd-pam)"
        && process.command == ["(sd-pam)"]
        && process.cgroup == format!("{scope}/init.scope")
    {
        return manager(&parent, &scope, trusted);
    }
    if portal_helper(process, &parent, &scope, uid, read, trusted)
        || screen_locker(process, &parent, &scope, read, trusted)
    {
        return true;
    }
    let policy_agent = process.cgroup
        == format!("{scope}/background.slice/plasma-polkit-agent.service")
        && program_matches(
            process,
            "polkit-kde-authentication-agent-1",
            &[
                "polkit-kde-auth",
                "polkit-kde-authentication-agent-1",
                ".polkit-kde-aut",
            ],
        );
    policy_agent
        && process.command.first().is_some_and(|path| trusted(path))
        && manager(&parent, &scope, trusted)
}

fn parse_status_u32(status: &str, key: &str) -> Option<u32> {
    status.lines().find_map(|line| {
        line.strip_prefix(key)
            .and_then(|value| value.trim().parse().ok())
    })
}

fn thread_group(status: &str) -> Option<u32> {
    parse_status_u32(status, "Tgid:")
}

fn parent_pid(status: &str) -> Option<u32> {
    parse_status_u32(status, "PPid:")
}

fn read_status_field(pid: u32, parse: fn(&str) -> Option<u32>) -> Option<u32> {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|status| parse(&status))
}

fn read_ppid(pid: u32) -> Option<u32> {
    read_status_field(pid, parent_pid)
}

fn read_tgid(pid: u32) -> Option<u32> {
    read_status_field(pid, thread_group)
}

fn collect_ancestors(self_pid: u32, read_ppid: &impl Fn(u32) -> Option<u32>) -> HashSet<u32> {
    let mut ancestors = HashSet::new();
    let mut current = self_pid;
    for _ in 0..1024 {
        let Some(parent) = read_ppid(current) else {
            break;
        };
        if parent == 0 || parent == current || !ancestors.insert(parent) {
            break;
        }
        current = parent;
    }
    ancestors
}

fn pid_or_tgid_in_ancestors(pid: u32, tgid: Option<u32>, ancestors: &HashSet<u32>) -> bool {
    ancestors.contains(&pid) || tgid.is_some_and(|leader| ancestors.contains(&leader))
}

fn parse_uid_map(raw: &str) -> Option<Vec<(u32, u32, u32)>> {
    let mut entries = Vec::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let Some(inside) = parts.next() else {
            continue;
        };
        let outside = parts.next()?;
        let length = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        entries.push((
            inside.parse().ok()?,
            outside.parse().ok()?,
            length.parse().ok()?,
        ));
    }
    Some(entries)
}

fn is_identity_uid_map(entries: &[(u32, u32, u32)]) -> bool {
    entries == [(0, 0, u32::MAX)]
}

fn foreign_uid_map(self_raw: Option<&str>, target_raw: &str) -> bool {
    let Some(target) = parse_uid_map(target_raw) else {
        return false;
    };
    match self_raw.and_then(parse_uid_map) {
        Some(self_map) if !self_map.is_empty() => target != self_map,
        _ => !target.is_empty() && !is_identity_uid_map(&target),
    }
}

fn nspid_depth(status: &str) -> Option<usize> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("NSpid:")?;
        let tokens: Vec<_> = rest.split_whitespace().collect();
        (!tokens.is_empty() && tokens.iter().all(|token| token.parse::<u32>().is_ok()))
            .then_some(tokens.len())
    })
}

fn nested_pid_namespace(self_depth: Option<usize>, target_status: &str) -> bool {
    let Some(target_depth) = nspid_depth(target_status) else {
        return false;
    };
    target_depth > self_depth.unwrap_or(1)
}

fn parse_ptrace_scope(raw: &str) -> Option<u32> {
    raw.trim().parse().ok()
}

/// Host procfs context captured once per liveness scan.
#[derive(Debug, Clone, Default)]
pub struct ScanContext {
    ancestors: HashSet<u32>,
    self_uid_map: Option<String>,
    self_nspid_depth: Option<usize>,
    ptrace_restricted: bool,
}

impl ScanContext {
    pub fn capture() -> Self {
        if !crate::platform::host::LINUX {
            return Self::default();
        }
        let ancestors = collect_ancestors(std::process::id(), &read_ppid);
        let self_uid_map = fs::read_to_string("/proc/self/uid_map").ok();
        let self_nspid_depth = fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| nspid_depth(&status));
        let ptrace_restricted = fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
            .ok()
            .and_then(|raw| parse_ptrace_scope(&raw))
            .is_some_and(|scope| scope > 0);
        Self {
            ancestors,
            self_uid_map,
            self_nspid_depth,
            ptrace_restricted,
        }
    }

    pub fn ptrace_scope_restricted(&self) -> bool {
        self.ptrace_restricted
    }

    pub fn is_own_ancestor(&self, pid: u32) -> bool {
        if self.ancestors.is_empty() {
            return false;
        }
        if self.ancestors.contains(&pid) {
            return true;
        }
        pid_or_tgid_in_ancestors(pid, read_tgid(pid), &self.ancestors)
    }

    /// A setuid-root program (`sudo`) started by a readable process of ours
    /// (DD-262). Its cwd and environ are hidden from us; its command line is
    /// not, and its parent's are readable.
    pub fn is_setuid_root_child(&self, pid: u32) -> bool {
        let Some(me) = crate::platform::rm_tool::effective_uid() else {
            return false;
        };
        setuid_root_child(pid, me, &read_credentials, &|pid| {
            fs::read_link(format!("/proc/{pid}/cwd")).is_ok()
        })
    }

    pub fn is_foreign_namespace(&self, pid: u32) -> bool {
        if !crate::platform::host::LINUX {
            return false;
        }
        if fs::read_to_string(format!("/proc/{pid}/uid_map"))
            .is_ok_and(|raw| foreign_uid_map(self.self_uid_map.as_deref(), &raw))
        {
            return true;
        }
        fs::read_to_string(format!("/proc/{pid}/status"))
            .is_ok_and(|status| nested_pid_namespace(self.self_nspid_depth, &status))
    }
}

fn verified_group(
    group: Option<u32>,
    uid: u32,
    read: &impl Fn(u32) -> Option<Process>,
    trusted: &impl Fn(&str) -> bool,
) -> bool {
    group
        .and_then(read)
        .is_some_and(|process| verified_service(&process, uid, read, trusted))
}

pub fn verified_desktop_service(pid: u32) -> bool {
    let Some(uid) = crate::platform::rm_tool::effective_uid() else {
        return false;
    };
    // Sysinfo includes tasks by default. Their kernel names need not match
    // the program (QDBusConnection, output workers, ...), but the kernel Tgid
    // proves which service owns them. Ordinary agent tasks are never ignored.
    verified_group(read_tgid(pid), uid, &read_process, &trusted_program)
}

fn full_proc_visibility(mountinfo: &str) -> bool {
    let mut found = false;
    for line in mountinfo.lines() {
        let Some((mount, filesystem)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<_> = mount.split_whitespace().collect();
        if fields.get(4) != Some(&"/proc") {
            continue;
        }
        found = true;
        let filesystem: Vec<_> = filesystem.split_whitespace().collect();
        if filesystem.first() != Some(&"proc") {
            return false;
        }
        if fields.get(5).is_none() || filesystem.get(2).is_none() {
            return false;
        }
        let mut options = fields
            .get(5)
            .into_iter()
            .chain(filesystem.get(2))
            .flat_map(|options| options.split(','));
        if options.any(|option| {
            option.starts_with("hidepid") && !matches!(option, "hidepid=0" | "hidepid=off")
        }) {
            return false;
        }
    }
    found
}

/// A disappeared task cannot own scratch. Only unrestricted Linux procfs
/// plus an actual NotFound answer prove this; hidden/denied reads are unknown.
pub fn task_has_exited(pid: u32) -> bool {
    crate::platform::host::LINUX
        && fs::metadata("/proc/self/status").is_ok()
        && fs::read_to_string("/proc/self/mountinfo").is_ok_and(|info| full_proc_visibility(&info))
        && fs::metadata(format!("/proc/{pid}"))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// Hard-link count of a regular file (#3200). A shared inode's mtime belongs
/// to every directory that links it, so the session-temp idle test ignores it.
pub fn hard_link_count(_path: &Path, meta: &fs::Metadata) -> Option<u64> {
    Some(meta.nlink())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager_process() -> Process {
        Process {
            parent: 1,
            comm: "systemd".into(),
            cgroup: "/user.slice/user-1000.slice/user@1000.service/init.scope".into(),
            command: vec!["/usr/lib/systemd/systemd".into(), "--user".into()],
        }
    }

    fn service() -> Process {
        Process {
            parent: 10,
            comm: ".kwin_wayland-w".into(),
            cgroup: "/user.slice/user-1000.slice/user@1000.service/session.slice/plasma-kwin_wayland.service".into(),
            command: vec!["/nix/store/system-kwin/bin/kwin_wayland".into()],
        }
    }

    #[test]
    fn only_a_verified_desktop_lineage_is_exempt() {
        let read = |pid| match pid {
            10 => Some(manager_process()),
            1 => Some(Process {
                parent: 0,
                ..manager_process()
            }),
            _ => None,
        };
        let process = service();
        assert!(verified_service(&process, 1000, &read, &|_| true));
        assert!(!verified_service(&process, 1000, &read, &|_| false));
        let mut fake = process.clone();
        fake.comm = "claude".into();
        assert!(!verified_service(&fake, 1000, &read, &|_| true));
        fake = process.clone();
        fake.cgroup = "/user.slice/app-claude.scope".into();
        assert!(!verified_service(&fake, 1000, &read, &|_| true));
        fake = process.clone();
        fake.command[0] = "/usr/bin/claude".into();
        assert!(!verified_service(&fake, 1000, &read, &|_| true));
        assert!(!verified_service(&process, 1000, &|_| None, &|_| true));
        assert!(!verified_service(&process, 1001, &read, &|_| true));
        let fake_manager = |_: u32| {
            let mut manager = manager_process();
            manager.parent = 20;
            Some(manager)
        };
        assert!(!verified_service(&process, 1000, &fake_manager, &|_| true));
    }

    #[test]
    fn manager_pam_and_nix_wrapper_require_their_actual_scope_and_parent() {
        let init = Process {
            parent: 0,
            comm: "systemd".into(),
            cgroup: "/init.scope".into(),
            command: vec!["/usr/lib/systemd/systemd".into()],
        };
        let read = |pid| match pid {
            1 => Some(init.clone()),
            10 => Some(manager_process()),
            11 => Some(Process {
                parent: 10,
                comm: ".kwin_wayland_w".into(),
                cgroup: service().cgroup,
                command: vec!["/nix/store/system-kwin/bin/kwin_wayland_wrapper".into()],
            }),
            _ => None,
        };
        assert!(verified_service(&manager_process(), 1000, &read, &|_| true));
        let mut pam = manager_process();
        pam.parent = 10;
        pam.comm = "(sd-pam)".into();
        pam.command = vec!["(sd-pam)".into()];
        assert!(verified_service(&pam, 1000, &read, &|_| true));
        pam.parent = 42;
        assert!(!verified_service(&pam, 1000, &read, &|_| true));
        let mut compositor = service();
        compositor.parent = 11;
        assert!(verified_service(&compositor, 1000, &read, &|_| true));
        assert!(!verified_service(&compositor, 1000, &read, &|path| !path
            .ends_with("_wrapper")));
        let policy = Process {
            parent: 10,
            comm: ".polkit-kde-aut".into(),
            cgroup: "/user.slice/user-1000.slice/user@1000.service/background.slice/plasma-polkit-agent.service".into(),
            command: vec!["/usr/libexec/polkit-kde-authentication-agent-1".into()],
        };
        assert!(verified_service(&policy, 1000, &read, &|_| true));
    }

    #[test]
    fn protected_tasks_follow_their_kernel_group_not_their_thread_name() {
        let read = |pid| match pid {
            1 => Some(Process {
                parent: 0,
                ..manager_process()
            }),
            10 => Some(manager_process()),
            20 => Some(service()),
            30 => Some(Process {
                comm: "claude".into(),
                ..service()
            }),
            _ => None,
        };
        let group = thread_group("Name:\tQDBusConnection\nTgid:\t20\nPid:\t21\n");
        assert!(verified_group(group, 1000, &read, &|_| true));
        assert!(!verified_group(Some(30), 1000, &read, &|_| true));
        assert!(!verified_group(Some(99), 1000, &read, &|_| true));
        assert!(!verified_group(
            thread_group("Pid:\t21\n"),
            1000,
            &read,
            &|_| true
        ));
    }

    #[test]
    fn kscreenlocker_threads_are_verified_through_tgid_and_compositor_lineage() {
        let init = Process {
            parent: 0,
            comm: "systemd".into(),
            cgroup: "/init.scope".into(),
            command: vec!["/usr/lib/systemd/systemd".into()],
        };
        let wrapper = Process {
            parent: 10,
            comm: ".kwin_wayland_w".into(),
            cgroup: service().cgroup,
            command: vec!["/nix/store/system-kwin/bin/kwin_wayland_wrapper".into()],
        };
        let mut compositor = service();
        compositor.parent = 11;
        let locker = Process {
            parent: 20,
            comm: ".kscreenlocker_".into(),
            cgroup: service().cgroup,
            command: vec![
                "/nix/store/system-kscreenlocker/bin/.kscreenlocker_greet-wrapped".into(),
            ],
        };
        let read = |pid| match pid {
            1 => Some(init.clone()),
            10 => Some(manager_process()),
            11 => Some(wrapper.clone()),
            20 => Some(compositor.clone()),
            440_382 => Some(locker.clone()),
            _ => None,
        };
        let thread_status = "Name:\tWaylandEventThr\nTgid:\t440382\nPid:\t443512\n";
        assert!(verified_group(
            thread_group(thread_status),
            1000,
            &read,
            &|_| true
        ));
        assert!(!verified_group(
            thread_group(thread_status),
            1000,
            &read,
            &|_| false
        ));
        let mut wrong_parent = locker.clone();
        wrong_parent.parent = 10;
        assert!(!verified_service(&wrong_parent, 1000, &read, &|_| true));
        let mut wrong_cgroup = locker.clone();
        wrong_cgroup.cgroup = "/user.slice/app-claude.scope".into();
        assert!(!verified_service(&wrong_cgroup, 1000, &read, &|_| true));
    }

    #[test]
    fn document_portal_fuse_helper_requires_scope_parent_and_fixed_mount() {
        let scope = "/user.slice/user-1000.slice/user@1000.service/session.slice/xdg-document-portal.service";
        let portal = Process {
            parent: 10,
            comm: ".xdg-document-p".into(),
            cgroup: scope.into(),
            command: vec!["/usr/libexec/xdg-document-portal".into()],
        };
        let read = |pid| match pid {
            1 => Some(Process {
                parent: 0,
                ..manager_process()
            }),
            10 => Some(manager_process()),
            40 => Some(portal.clone()),
            _ => None,
        };
        let helper = Process {
            parent: 40,
            comm: "fusermount3".into(),
            cgroup: scope.into(),
            command: [
                "/usr/bin/fusermount3",
                "-o",
                "rw,nosuid,nodev,fsname=portal,auto_unmount,subtype=portal",
                "--",
                "/run/user/1000/doc",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        };
        assert!(verified_service(&helper, 1000, &read, &|_| true));
        let mut wrong_mount = helper.clone();
        *wrong_mount.command.last_mut().unwrap() = "/home/u/.clud/tmp".into();
        assert!(!verified_service(&wrong_mount, 1000, &read, &|_| true));
        let mut wrong_parent = helper.clone();
        wrong_parent.parent = 10;
        assert!(!verified_service(&wrong_parent, 1000, &read, &|_| true));
        let mut wrong_options = helper.clone();
        wrong_options.command[2] = "rw,fsname=other,subtype=portal".into();
        assert!(!verified_service(&wrong_options, 1000, &read, &|_| true));
        for extra in [",fsname=other", ",fsname=portal", ",allow_other"] {
            let mut injected = helper.clone();
            injected.command[2].push_str(extra);
            assert!(!verified_service(&injected, 1000, &read, &|_| true));
        }
        let mut duplicate_pair = helper.clone();
        duplicate_pair
            .command
            .splice(3..3, ["-o".into(), "fsname=other,subtype=other".into()]);
        assert!(!verified_service(&duplicate_pair, 1000, &read, &|_| true));
        let mut extra_switch = helper.clone();
        extra_switch.command.insert(1, "--unmount".into());
        assert!(!verified_service(&extra_switch, 1000, &read, &|_| true));
        assert!(!verified_service(&helper, 1000, &read, &|_| false));
    }

    #[test]
    fn live_task_is_never_classified_as_exited() {
        assert!(!task_has_exited(std::process::id()));
        let visible = crate::platform::host::LINUX
            && fs::read_to_string("/proc/self/mountinfo")
                .is_ok_and(|info| full_proc_visibility(&info));
        assert_eq!(task_has_exited(u32::MAX), visible);
    }

    #[test]
    fn hidden_or_unverified_procfs_never_proves_a_missing_task_exited() {
        let visible = "10 1 0:5 / /proc rw,nosuid,nodev - proc proc rw\n";
        assert!(full_proc_visibility(visible));
        for restriction in [
            "hidepid=1",
            "hidepid=2",
            "hidepid=invisible",
            "hidepid=ptraceable",
            "hidepid=bad",
        ] {
            let restricted = format!("10 1 0:5 / /proc rw - proc proc rw,{restriction}\n");
            assert!(!full_proc_visibility(&restricted), "{restriction}");
            assert!(!full_proc_visibility(&format!("{visible}{restricted}")));
        }
        assert!(!full_proc_visibility(
            "10 1 0:5 / /proc rw,hidepid=2 - proc proc rw\n"
        ));
        assert!(!full_proc_visibility(
            "10 1 0:5 / /proc rw - tmpfs tmpfs rw\n"
        ));
        assert!(!full_proc_visibility(""));
        assert!(!full_proc_visibility("10 1 0:5 / /proc rw - proc proc\n"));
    }

    #[test]
    fn writable_programs_and_parent_directories_are_not_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let parent = tmp.path().join("writable-parent");
        fs::create_dir_all(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777)).unwrap();
        let program = parent.join("fusermount3");
        fs::write(&program, "not a system executable").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(!trusted_program(program.to_str().unwrap()));
        fs::set_permissions(&program, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(!trusted_program(program.to_str().unwrap()));
        assert!(!trusted_program("fusermount3"));
    }

    #[test]
    fn every_symlink_target_must_stay_under_root_control() {
        let inspect = |path: &Path| {
            let target = match path.to_str().unwrap() {
                "/trusted/bin" => Some("/home/user/bin"),
                "/trusted/bin/fusermount3" | "/home/user/bin/fusermount3" => {
                    Some("/nix/store/fuse/bin/fusermount3")
                }
                _ => None,
            };
            Some(PathEntry {
                controlled: path != Path::new("/home/user"),
                link_target: target.map(Into::into),
            })
        };
        assert!(!root_controlled_path(
            Path::new("/trusted/bin/fusermount3"),
            &mut 40,
            &inspect
        ));
        let root_links = |path: &Path| {
            Some(PathEntry {
                controlled: true,
                link_target: (path == Path::new("/run/current-system"))
                    .then(|| "/nix/store/system".into()),
            })
        };
        assert!(root_controlled_path(
            Path::new("/run/current-system/bin/fusermount3"),
            &mut 40,
            &root_links
        ));
        let cycle = |_: &Path| {
            Some(PathEntry {
                controlled: true,
                link_target: Some("/loop".into()),
            })
        };
        assert!(!root_controlled_path(Path::new("/loop"), &mut 40, &cycle));
        assert!(!root_controlled_path(
            Path::new("/unknown"),
            &mut 40,
            &|_| None
        ));
    }

    #[test]
    fn ancestor_chain_excludes_self_handles_threads_and_breaks_cycles() {
        let parents = |pid| match pid {
            5000 => Some(4000),
            4000 => Some(1290),
            1290 => Some(1),
            1 => Some(0),
            _ => None,
        };
        let ancestors = collect_ancestors(5000, &parents);
        assert!(ancestors.contains(&4000));
        assert!(ancestors.contains(&1290));
        assert!(ancestors.contains(&1));
        assert!(!ancestors.contains(&5000));
        assert!(!ancestors.contains(&0));
        assert!(pid_or_tgid_in_ancestors(1295, Some(1290), &ancestors));
        assert!(!pid_or_tgid_in_ancestors(6000, Some(6000), &ancestors));
        assert!(!pid_or_tgid_in_ancestors(5000, Some(5000), &ancestors));

        let cycle = |pid| match pid {
            20 => Some(30),
            30 => Some(20),
            _ => None,
        };
        let looped = collect_ancestors(20, &cycle);
        assert!(looped.contains(&30));

        let live = ScanContext::capture();
        assert!(!live.is_own_ancestor(std::process::id()));
        if crate::platform::host::LINUX {
            if let Some(ppid) = read_ppid(std::process::id()).filter(|&p| p > 0) {
                assert!(live.is_own_ancestor(ppid));
            }
        }
    }

    #[test]
    fn foreign_user_and_nested_pid_namespaces_are_detected() {
        let host_map = "         0          0 4294967295\n";
        assert!(!foreign_uid_map(Some(host_map), host_map));
        assert!(foreign_uid_map(
            Some(host_map),
            "         0       1000          1\n"
        ));
        assert!(foreign_uid_map(Some(host_map), "1000 1000 1\n"));
        assert!(foreign_uid_map(
            Some(host_map),
            "0 1000 1\n1 100000 65536\n"
        ));
        assert!(foreign_uid_map(Some(host_map), ""));
        // Same non-identity map inside the same rootless container is not foreign.
        assert!(!foreign_uid_map(Some("0 1000 1\n"), "0 1000 1\n"));
        assert!(!foreign_uid_map(Some(host_map), "not a uid map\n"));
        assert!(!foreign_uid_map(None, host_map));
        assert!(foreign_uid_map(None, "0 1000 1\n"));

        assert!(!nested_pid_namespace(
            Some(1),
            "Name:\tclaude\nNSpid:\t12345\n"
        ));
        assert!(nested_pid_namespace(
            Some(1),
            "Name:\tbrightkb\nNSpid:\t1899043\t26\n"
        ));
        assert!(nested_pid_namespace(
            Some(1),
            "Name:\ttini\nNSpid:\t4018408\t1\t5\n"
        ));
        assert!(!nested_pid_namespace(Some(1), "Name:\tlegacy\n"));
        assert!(!nested_pid_namespace(Some(1), "NSpid:\tnot-a-pid\n"));

        let live = ScanContext::capture();
        assert!(!live.is_foreign_namespace(std::process::id()));
    }

    #[test]
    fn parse_ptrace_scope_distinguishes_zero_and_restricted_values() {
        assert_eq!(parse_ptrace_scope("0\n"), Some(0));
        assert_eq!(parse_ptrace_scope("1\n"), Some(1));
        assert_eq!(parse_ptrace_scope("2\n"), Some(2));
        assert_eq!(parse_ptrace_scope("3\n"), Some(3));
        assert_eq!(parse_ptrace_scope(""), None);
        assert_eq!(parse_ptrace_scope("invalid"), None);
    }
}
