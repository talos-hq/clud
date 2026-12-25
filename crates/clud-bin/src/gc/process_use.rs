//! Which paths live processes are using, for sweeps that delete directories
//! (#3494). A sweep takes one [`Snapshot`] to choose what to rename aside and
//! one more to re-check what it renamed, however many directories it has.

use std::path::{Path, PathBuf};

/// One live process, reduced to what a sweep asks about.
pub(crate) struct Process {
    pub(crate) pid: u32,
    pub(crate) name: String,
    /// Executable, working directory, arguments and `VIRTUAL_ENV`.
    pub(crate) paths: Vec<PathBuf>,
}

pub(crate) struct Snapshot(pub(crate) Vec<Process>);

/// True for the process name of `uv` on any host.
pub(crate) fn is_uv(name: &str) -> bool {
    name.eq_ignore_ascii_case("uv") || name.eq_ignore_ascii_case("uv.exe")
}

impl Snapshot {
    /// A list that lacks this process is not a list of the host, so nothing
    /// can be concluded from it: everything then counts as in use.
    fn is_blind(&self) -> bool {
        let me = std::process::id();
        !self.0.iter().any(|process| process.pid == me)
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
            || self.0.iter().any(|process| {
                process
                    .paths
                    .iter()
                    .any(|path| all.iter().any(|root| path.starts_with(root)))
            })
    }

    pub(crate) fn uv_running(&self) -> bool {
        self.is_blind() || self.0.iter().any(|process| is_uv(&process.name))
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
    Snapshot(sys.processes().values().map(reduce).collect())
}

fn reduce(process: &sysinfo::Process) -> Process {
    let virtual_env = process
        .environ()
        .iter()
        .filter_map(|var| var.to_str()?.strip_prefix("VIRTUAL_ENV="))
        .map(PathBuf::from);
    Process {
        pid: process.pid().as_u32(),
        name: process.name().to_string_lossy().into_owned(),
        paths: process
            .exe()
            .into_iter()
            .chain(process.cwd())
            .map(Path::to_path_buf)
            .chain(process.cmd().iter().map(PathBuf::from))
            .chain(virtual_env)
            .collect(),
    }
}

/// A snapshot for tests: this process, plus one per `(name, path)`.
#[cfg(test)]
pub(crate) fn snapshot_of(others: &[(&str, &Path)]) -> Snapshot {
    let mut list = vec![Process {
        pid: std::process::id(),
        name: "test".to_string(),
        paths: Vec::new(),
    }];
    list.extend(others.iter().map(|(name, path)| Process {
        pid: 0,
        name: (*name).to_string(),
        paths: vec![path.to_path_buf()],
    }));
    Snapshot(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_without_this_process_uses_everything() {
        let blind = Snapshot(Vec::new());
        assert!(blind.uses(&[Path::new("/nowhere")]));
        assert!(blind.uv_running());
        let seeing = snapshot_of(&[]);
        assert!(!seeing.uses(&[Path::new("/nowhere")]));
        assert!(!seeing.uv_running());
    }

    #[test]
    fn the_real_scan_sees_this_process() {
        assert!(!scan().uses(&[Path::new("/nowhere/at/all")]));
    }
}
