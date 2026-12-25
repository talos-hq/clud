//! Which paths live processes are using, for sweeps that delete directories
//! (#3494). A sweep takes one [`Snapshot`] to choose what to rename aside and
//! one more to re-check what it renamed, however many directories it has.

use std::path::{Path, PathBuf};

/// A direct child this old shows that its `uv` has finished preparing.
const CHILD_SETTLED_SECS: u64 = 10;
/// The longest a `uv` without such a child counts as preparing.
const MAX_PREPARE_SECS: u64 = 60 * 60;

/// One live process, reduced to what a sweep asks about.
pub(crate) struct Process {
    pub(crate) pid: u32,
    pub(crate) parent: Option<u32>,
    /// Seconds since the epoch; 0 when the host did not give it. Linux, macOS
    /// and Windows all report it, but not for every process.
    pub(crate) started: u64,
    pub(crate) name: String,
    /// `UV_CACHE_DIR`, if the host showed it.
    pub(crate) cache_dir: Option<PathBuf>,
    /// Executable, working directory, arguments and `VIRTUAL_ENV`.
    pub(crate) paths: Vec<PathBuf>,
}

pub(crate) struct Snapshot {
    pub(crate) processes: Vec<Process>,
    /// When the list was read, in seconds since the epoch.
    pub(crate) taken: u64,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn is_git(name: &str) -> bool {
    name.eq_ignore_ascii_case("git") || name.eq_ignore_ascii_case("git.exe")
}

/// Whether `uv` works in a cache other than this one. A `--cache-dir` argument
/// overrides the variable, a relative value depends on the directory, and one
/// that does not resolve here may be a container's mount of this cache, so
/// none of these means "elsewhere".
fn uses_another_cache(uv: &Process, cache_roots: &[PathBuf]) -> bool {
    use crate::platform::file_identity::file_identity;
    let overridden = uv
        .paths
        .iter()
        .any(|path| path.to_string_lossy().starts_with("--cache-dir"));
    let Some(dir) = uv.cache_dir.as_ref().filter(|dir| dir.is_absolute()) else {
        return false;
    };
    let Ok(resolved) = std::fs::canonicalize(dir) else {
        return false;
    };
    // The same directory under another path, as a bind mount gives.
    let identity = file_identity(&resolved);
    !overridden
        && !cache_roots.iter().any(|root| {
            root == &resolved || (identity.is_some() && file_identity(root) == identity)
        })
}

/// Whether `path` is inside a `builds-*` folder of a cache root, where uv
/// builds packages.
fn in_builds(path: &Path, cache_roots: &[PathBuf]) -> bool {
    cache_roots.iter().any(|root| {
        path.strip_prefix(root).ok().is_some_and(|rest| {
            rest.components()
                .next()
                .is_some_and(|first| first.as_os_str().to_string_lossy().starts_with("builds-"))
        })
    })
}

/// True for the process name of `uv` on any host.
pub(crate) fn is_uv(name: &str) -> bool {
    name.eq_ignore_ascii_case("uv") || name.eq_ignore_ascii_case("uv.exe")
}

impl Snapshot {
    /// A list that lacks this process is not a list of the host, so nothing
    /// can be concluded from it: everything then counts as in use.
    fn is_blind(&self) -> bool {
        let me = std::process::id();
        !self.processes.iter().any(|process| process.pid == me)
    }

    /// Whether any process uses something at or under one of `roots`, given
    /// literally or through symlinks.
    pub(crate) fn uses(&self, roots: &[&Path]) -> bool {
        let mut all: Vec<PathBuf> = roots.iter().map(|root| root.to_path_buf()).collect();
        all.extend(
            roots
                .iter()
                .filter_map(|root| std::fs::canonicalize(root).ok()),
        );
        self.is_blind()
            || self.processes.iter().any(|process| {
                process
                    .paths
                    .iter()
                    .any(|path| all.iter().any(|root| path.starts_with(root)))
            })
    }

    /// Whether some `uv` is still preparing, so that it may be about to use
    /// something in `cache_root` that no process names yet. A `uv` that has a
    /// settled child is done; one without blocks for an hour at most. Where
    /// the host gives no parent or start time, the `uv` keeps blocking.
    pub(crate) fn uv_preparing(&self, cache_root: &Path) -> bool {
        if self.is_blind() {
            return true;
        }
        let mut roots = vec![cache_root.to_path_buf()];
        roots.extend(std::fs::canonicalize(cache_root).ok());
        self.processes
            .iter()
            .filter(|process| is_uv(&process.name) && !uses_another_cache(process, &roots))
            .any(|uv| {
                let too_old =
                    uv.started != 0 && self.taken.saturating_sub(uv.started) >= MAX_PREPARE_SECS;
                !too_old
                    && !self
                        .processes
                        .iter()
                        .any(|child| self.is_settled_child(child, uv, &roots))
            })
    }

    /// A direct child that is at least [`CHILD_SETTLED_SECS`] old, is not git
    /// (uv fetches with it) and is not a package build. A child that shows no
    /// path at all could be a build, so it does not count.
    fn is_settled_child(&self, child: &Process, uv: &Process, cache_roots: &[PathBuf]) -> bool {
        child.parent == Some(uv.pid)
            && child.started != 0
            // An older process only reuses the parent id of a dead one.
            && child.started >= uv.started
            && self.taken.saturating_sub(child.started) >= CHILD_SETTLED_SECS
            && !is_git(&child.name)
            && !child.paths.is_empty()
            && !child.paths.iter().any(|path| in_builds(path, cache_roots))
    }
}

/// Read the host's process list.
pub(crate) fn scan() -> Snapshot {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::Always)
            .with_cwd(UpdateKind::Always)
            .with_environ(UpdateKind::Always)
            // Threads share these, and each one costs an open `/proc` handle.
            .without_tasks(),
    );
    Snapshot {
        processes: sys.processes().values().map(reduce).collect(),
        taken: now_secs(),
    }
}

fn reduce(process: &sysinfo::Process) -> Process {
    let variable = |prefix: &'static str| {
        process
            .environ()
            .iter()
            .filter_map(move |var| var.to_str()?.strip_prefix(prefix))
            .map(PathBuf::from)
    };
    Process {
        pid: process.pid().as_u32(),
        parent: process.parent().map(sysinfo::Pid::as_u32),
        started: process.start_time(),
        name: process.name().to_string_lossy().into_owned(),
        cache_dir: variable("UV_CACHE_DIR=").next(),
        paths: process
            .exe()
            .into_iter()
            .chain(process.cwd())
            .map(Path::to_path_buf)
            .chain(process.cmd().iter().map(PathBuf::from))
            .chain(variable("VIRTUAL_ENV="))
            .collect(),
    }
}

/// A snapshot for tests: this process, plus one per `(name, path)`, with no
/// parent or start time.
#[cfg(test)]
pub(crate) fn snapshot_of(others: &[(&str, &Path)]) -> Snapshot {
    let mut processes = vec![Process {
        pid: std::process::id(),
        parent: None,
        started: 0,
        name: "test".to_string(),
        cache_dir: None,
        paths: Vec::new(),
    }];
    processes.extend(others.iter().map(|(name, path)| Process {
        pid: 0,
        parent: None,
        started: 0,
        name: (*name).to_string(),
        cache_dir: None,
        paths: vec![path.to_path_buf()],
    }));
    Snapshot {
        processes,
        taken: 1_000_000,
    }
}

/// A `uv` of age `uv_age` seconds with the given `(age, name, path)` children.
#[cfg(test)]
pub(crate) fn uv_with_children(uv_age: u64, children: &[(u64, &str, &Path)]) -> Snapshot {
    let mut snapshot = snapshot_of(&[("uv", Path::new("/usr/bin/uv"))]);
    let taken = snapshot.taken;
    snapshot.processes[1].pid = 1;
    snapshot.processes[1].started = taken - uv_age;
    for (index, (age, name, path)) in children.iter().enumerate() {
        snapshot.processes.push(Process {
            pid: 2 + index as u32,
            parent: Some(1),
            started: taken - age,
            name: (*name).to_string(),
            cache_dir: None,
            paths: vec![path.to_path_buf()],
        });
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_without_this_process_uses_everything() {
        let blind = Snapshot {
            processes: Vec::new(),
            taken: 0,
        };
        assert!(blind.uses(&[Path::new("/nowhere")]));
        assert!(blind.uv_preparing(Path::new("/cache")));
        let seeing = snapshot_of(&[]);
        assert!(!seeing.uses(&[Path::new("/nowhere")]));
        assert!(!seeing.uv_preparing(Path::new("/cache")));
    }

    /// #3494: which `uv` still blocks a cache sweep.
    #[test]
    fn a_uv_blocks_only_while_it_prepares() {
        let cache = Path::new("/cache");
        let tool = Path::new("/usr/bin/tool");
        let build = Path::new("/cache/builds-v0/.tmp1/bin/python");
        let blocks = |uv_age, children: &[(u64, &str, &Path)]| {
            uv_with_children(uv_age, children).uv_preparing(cache)
        };
        assert!(!blocks(60, &[(20, "python", tool)]), "has a settled child");
        assert!(!blocks(2 * 3600, &[]), "old and childless");
        assert!(blocks(5, &[]), "new and childless");
        assert!(blocks(60, &[(20, "python", build)]), "package build");
        assert!(blocks(60, &[(20, "git", tool)]), "fetching");
        assert!(blocks(60, &[(5, "python", tool)]), "child too new");
        // No start time from the host: the careful rule.
        assert!(snapshot_of(&[("uv", tool)]).uv_preparing(cache));
    }

    #[test]
    fn a_uv_of_another_cache_does_not_block() {
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let cache = tmp.path().join("cache");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let blocks = |dir: &Path, argument: Option<&str>| {
            let mut snapshot = uv_with_children(5, &[]);
            snapshot.processes[1].cache_dir = Some(dir.to_path_buf());
            snapshot.processes[1]
                .paths
                .extend(argument.map(PathBuf::from));
            snapshot.uv_preparing(&cache)
        };
        assert!(!blocks(&other, None));
        assert!(blocks(&cache, None));
        assert!(blocks(&other, Some("--cache-dir")));
        assert!(blocks(Path::new("relative"), None));
        // A container's path, which may be a mount of this cache.
        assert!(blocks(&tmp.path().join("not-on-this-host"), None));
    }

    #[test]
    fn the_real_scan_sees_this_process() {
        let snapshot = scan();
        assert!(!snapshot.uses(&[Path::new("/nowhere/at/all")]));
        let me = std::process::id();
        let this = snapshot.processes.iter().find(|p| p.pid == me).unwrap();
        assert!(this.started > 0 && this.parent.is_some());
    }
}
