//! A normal launch may follow a newer live daemon to its pinned CLI (#3346).
//! Daemon RPCs themselves keep the forward-only compatibility guard.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::process::Command; // running-process: command-builder

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use super::client::{
    incompatible_daemon_error, print_incompatible_daemon_error, probe_existing, probe_record,
};
use super::client_compat::compare_versions;
use super::io_helpers::read_json_file;
use super::paths::daemon_info_path;
use super::types::DaemonInfo;

pub const FOREGROUND_HANDOFF_ENV: &str = "CLUD_FOREGROUND_HANDOFF";

/// Return the delegated exit status, or continue local startup when no handoff
/// applies. Utilities and daemon controls never follow another executable.
pub fn handoff_foreground(args: &crate::args::Args, delegated: bool) -> Option<i32> {
    if args.command.is_some()
        || args.dry_run
        || args.no_daemon
        || args.clean_worktrees
        || args.demo_gfx_sixel
    {
        return None;
    }
    let state = super::resolve_board_state_dir(args.daemon_state_dir.as_deref())?;
    // Skip process and socket probes on the usual matching-version path.
    let info = read_json_file::<DaemonInfo>(&daemon_info_path(&state)).ok()?;
    let version = info.version.as_deref()?;
    if compare_versions(version, env!("CARGO_PKG_VERSION")) != Some(Ordering::Greater) {
        return None;
    }
    let info = probe_record(info)?;
    let Some(image) = verified_target(&info, &state, delegated) else {
        print_incompatible_daemon_error(&incompatible_daemon_error(&info));
        eprintln!("[clud] Cannot safely hand off to the live daemon. Upgrade the clud executable first on PATH.");
        if let Ok(paths) = which::which_all("clud") {
            let mut seen = std::collections::HashSet::new();
            for path in paths.filter(|path| seen.insert(path.clone())) {
                eprintln!("[clud] PATH: {}", path.display());
            }
        }
        return Some(1);
    };
    eprintln!("[clud] using running daemon's clud ({})", image.display());
    let mut command = Command::new(&image); // running-process: command-builder
    command
        .args(std::env::args_os().skip(1))
        .env(FOREGROUND_HANDOFF_ENV, "1");
    Some(crate::platform::shim_main::exec(
        "daemon handoff",
        &image,
        command,
    ))
}

fn verified_target(info: &DaemonInfo, state: &Path, delegated: bool) -> Option<PathBuf> {
    if delegated || !info.identity().has_start_time() {
        return None;
    }
    let pid = Pid::from_u32(info.pid);
    let caller = Pid::from_u32(std::process::id());
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid, caller]),
        true,
        ProcessRefreshKind::nothing()
            .with_user(UpdateKind::Always)
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::Always),
    );
    let process = system.process(pid)?;
    if process.user_id()? != system.process(caller)?.user_id()?
        || process.start_time() != info.pid_start
        || process.cmd().get(1)? != "__daemon"
        || process.cmd().get(2)? != "--state-dir"
        || Path::new(process.cmd().get(3)?) != state
    {
        return None;
    }
    let recorded = Path::new(info.executable.as_deref()?);
    let image = process.exe()?.canonicalize().ok()?;
    let home = crate::home::user_home()?.canonicalize().ok()?;
    if image == std::env::current_exe().ok()?.canonicalize().ok()?
        || !recorded.is_absolute()
        || image != recorded.canonicalize().ok()?
        || !crate::version_dir::verified_image(&home, &image, info.version.as_deref()?)
    {
        return None;
    }
    // The daemon could have retired while we verified the image.
    let live = probe_existing(state)?;
    (live.identity() == info.identity()
        && live.version == info.version
        && live.executable == info.executable)
        .then_some(image)
}
