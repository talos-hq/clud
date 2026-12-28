use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::sync::{Deadline, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static LAUNCH_START: OnceLock<Instant> = OnceLock::new();
static LOG_FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();
const ENABLE_BUDGET: Duration = Duration::from_millis(250);
const WRITE_LOCK_BUDGET: Duration = Duration::from_millis(25);
const FILE_HOLD_BUDGET: Duration = Duration::from_secs(1);

const ENV_VERBOSE_LOG_DIR: &str = "CLUD_VERBOSE_LOG_DIR";

pub fn init_launch_clock() {
    let _ = LAUNCH_START.set(Instant::now());
}

pub fn enable_file_logging() -> io::Result<PathBuf> {
    let dir = default_log_dir()?;
    let mut slot = LOG_FILE
        .get_or_init(|| Mutex::new(None))
        .lock_for(Deadline::after(ENABLE_BUDGET), FILE_HOLD_BUDGET)
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?;
    std::fs::create_dir_all(&dir)?;
    let (path, file) = create_launch_log_file(&dir)?;
    *slot = Some(file);
    Ok(path)
}

fn format_line(message: impl std::fmt::Display) -> String {
    let start = LAUNCH_START.get_or_init(Instant::now);
    format!("{:.2} {}", start.elapsed().as_secs_f64(), message)
}

fn write_line_to_file(line: &str) -> bool {
    let Some(log_file) = LOG_FILE.get() else {
        return false;
    };
    if let Ok(mut slot) = log_file.lock_for(Deadline::after(WRITE_LOCK_BUDGET), FILE_HOLD_BUDGET) {
        if let Some(file) = slot.as_mut() {
            return writeln!(file, "{line}").and_then(|()| file.flush()).is_ok();
        }
    }
    false
}

/// Append a timestamped line to the launch verbose log file when file logging
/// is active (`--verbose`), without writing to stderr or the deferred
/// diagnostic queue. Returns `true` if the line was written to the file.
pub fn log_to_file_only(message: impl std::fmt::Display) -> bool {
    if LOG_FILE.get().is_none() {
        return false;
    }
    let line = format_line(message);
    write_line_to_file(&line)
}

pub fn log(message: impl std::fmt::Display) {
    let line = format_line(message);
    let wrote_to_file = write_line_to_file(&line);
    // When a live raw-mode TUI or dashboard owns stderr and file logging is
    // already capturing every line, skip `DEFERRED_DIAGNOSTICS` so long
    // `--verbose` sessions do not saturate the 1,000-line exit buffer (#3394).
    if !(wrote_to_file && crate::loop_console::stderr_is_owned()) {
        crate::loop_console::eprint_diagnostic(&line);
    }
}

pub fn display_path(path: &Path) -> String {
    if let Some(home) = crate::home::user_home() {
        if let Ok(rest) = path.strip_prefix(&home) {
            return format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if let Ok(rest) = path.strip_prefix(cwd) {
            return format!(".{}{}", std::path::MAIN_SEPARATOR, rest.display());
        }
    }
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

fn default_log_dir() -> io::Result<PathBuf> {
    if let Ok(path) = std::env::var(ENV_VERBOSE_LOG_DIR) {
        return Ok(PathBuf::from(path));
    }
    let home = crate::home::user_home()
        .ok_or_else(|| io::Error::other("no home directory; cannot resolve verbose log dir"))?;
    Ok(home.join(".clud").join("state").join("verbose"))
}

fn create_launch_log_file(dir: &Path) -> io::Result<(PathBuf, File)> {
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let pid = std::process::id();
    for suffix in 0..100 {
        let name = if suffix == 0 {
            format!("clud-{unix_ms}-{pid}.log")
        } else {
            format!("clud-{unix_ms}-{pid}-{suffix}.log")
        };
        let path = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique verbose log file",
    ))
}

#[cfg(test)]
pub(crate) fn file_log_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn clear_log_file_for_test() {
    if let Some(log_file) = LOG_FILE.get() {
        if let Ok(mut slot) = log_file.lock_for(Deadline::after(ENABLE_BUDGET), FILE_HOLD_BUDGET) {
            *slot = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_path_strips_home_prefix() {
        let Some(home) = crate::home::user_home() else {
            return;
        };
        let path = home
            .join(".clud")
            .join("state")
            .join("verbose")
            .join("x.log");
        let rendered = display_path(&path);
        assert!(rendered.starts_with('~'), "rendered={rendered}");
        assert!(rendered.ends_with("x.log"), "rendered={rendered}");
    }

    #[test]
    fn enabled_file_logging_writes_timestamped_lines() {
        let _lock = file_log_test_lock();
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
        std::env::set_var(ENV_VERBOSE_LOG_DIR, tmp.path());
        let path = enable_file_logging().expect("enable file logging");

        log("[clud] test message");
        clear_log_file_for_test();

        let text = std::fs::read_to_string(&path).expect("read log");
        assert!(text.contains("[clud] test message"), "text={text:?}");
        assert!(
            text.lines()
                .any(|line| line.split_once(' ').is_some_and(|(ts, _)| ts.contains('.'))),
            "text={text:?}"
        );
        std::env::remove_var(ENV_VERBOSE_LOG_DIR);
    }

    #[test]
    fn file_logging_during_owned_stderr_does_not_flood_deferred_buffer_3394() {
        let _lock = file_log_test_lock();
        let _deferred_lock = crate::loop_console::deferred_test_lock();
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
        std::env::set_var(ENV_VERBOSE_LOG_DIR, tmp.path());
        let path = enable_file_logging().expect("enable file logging");

        let _guard = crate::loop_console::StderrGuard::acquire();
        let _ = crate::loop_console::take_deferred_for_test();
        log("[clud] verbose-only-to-file-3394");
        let deferred = crate::loop_console::take_deferred_for_test();
        clear_log_file_for_test();
        assert!(
            !deferred
                .iter()
                .any(|line| line.contains("verbose-only-to-file-3394")),
            "file-backed verbose logs must not flood DEFERRED_DIAGNOSTICS during raw mode: {deferred:?}"
        );
        let text = std::fs::read_to_string(&path).expect("read log");
        assert!(text.contains("verbose-only-to-file-3394"), "text={text:?}");
        std::env::remove_var(ENV_VERBOSE_LOG_DIR);
    }
}
