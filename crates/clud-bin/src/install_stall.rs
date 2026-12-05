//! Installs have no total deadline; only stall detection (DD-246).
//!
//! A client on a slow link can need an hour to fetch a driver or a runtime.
//! A wall-clock cap on the whole download aborts that install even though it
//! is making steady progress, so every install path in clud bounds only:
//!
//! - the TCP/TLS connect ([`CONNECT_TIMEOUT`]), and
//! - the time without a single byte arriving ([`stall_window`], default
//!   [`DEFAULT_STALL`], overridable through [`STALL_ENV`]).
//!
//! [`agent`] builds the HTTP agent for an install download; its per-read
//! timeout is the stall window and it sets no overall timeout.
//! [`StallReader`] wraps the body: it turns a stall into an error that names
//! the URL and the window, and can print bytes and rate so a slow install
//! visibly moves. [`StallWatch`] is the same rule for a subprocess install,
//! fed by whatever progress signal the caller has (output lines, file growth).
//!
//! Metadata lookups, health probes and version checks are not installs and
//! keep their short fixed timeouts.

use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};

/// Environment override for the stall window, in whole seconds.
pub const STALL_ENV: &str = "CLUD_INSTALL_STALL_SECS";

/// Default time an install may go without any progress before it fails.
pub const DEFAULT_STALL: Duration = Duration::from_secs(120);

/// Connect timeout for install downloads. Not a total deadline.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Minimum spacing between two progress lines.
const PROGRESS_EVERY: Duration = Duration::from_secs(2);

/// The stall window for this process: [`STALL_ENV`] when set to a positive
/// number of seconds, otherwise [`DEFAULT_STALL`].
pub fn stall_window() -> Duration {
    parse_stall_window(std::env::var(STALL_ENV).ok().as_deref())
}

/// [`stall_window`]'s parser. Invalid or zero values keep the default.
pub fn parse_stall_window(value: Option<&str>) -> Duration {
    value
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or(DEFAULT_STALL, Duration::from_secs)
}

/// HTTP agent for an install download: connect timeout plus a per-read stall
/// timeout of [`stall_window`], and no overall timeout.
pub fn agent(redirects: u8) -> crate::http_client::Agent {
    crate::http_client::AgentBuilder::new()
        .redirects(redirects)
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(stall_window())
        .build()
}

/// The error for an install that stopped making progress.
pub fn stall_error(what: &str, window: Duration) -> String {
    format!(
        "no progress from {what} for {} s; the install stalled (there is no limit on total \
         install time; set {STALL_ENV} to wait longer)",
        window.as_secs()
    )
}

/// Tracks the last moment an install made progress.
#[derive(Debug, Clone, Copy)]
pub struct StallWatch {
    window: Duration,
    last_progress: Instant,
}

impl StallWatch {
    pub fn new(window: Duration, now: Instant) -> Self {
        Self {
            window,
            last_progress: now,
        }
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    /// Record progress at `now`.
    pub fn progressed(&mut self, now: Instant) {
        self.last_progress = now;
    }

    /// True once `now` is a full window past the last progress.
    pub fn stalled(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_progress) >= self.window
    }
}

/// Total bytes of the regular files under `root`: a file-growth progress
/// signal for a subprocess install that prints nothing while it downloads.
pub fn tree_bytes(root: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => tree_bytes(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |meta| meta.len()),
            _ => 0,
        })
        .sum()
}

/// One human progress line: `label: 12.0 MiB of 40.0 MiB (210 KiB/s)`.
pub fn progress_line(label: &str, done: u64, total: Option<u64>, elapsed: Duration) -> String {
    let rate = (done as f64 / elapsed.as_secs_f64().max(0.001)) as u64;
    match total {
        Some(total) => format!(
            "{label}: {} of {} ({}/s)",
            human_bytes(done),
            human_bytes(total),
            human_bytes(rate)
        ),
        None => format!("{label}: {} ({}/s)", human_bytes(done), human_bytes(rate)),
    }
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

type Clock = Box<dyn Fn() -> Instant + Send>;
/// Receives one progress line at a time.
pub type Sink = Box<dyn FnMut(&str) + Send>;

struct Progress {
    label: String,
    total: Option<u64>,
    started: Instant,
    last_line: Instant,
    sink: Sink,
}

/// A download body that fails only when no byte arrives for the stall window.
///
/// A timed-out read from the transport is a stall by construction (its read
/// timeout is the window); `WouldBlock`/`Interrupted` reads are retried until
/// the window has passed without progress.
pub struct StallReader<R> {
    inner: R,
    url: String,
    watch: StallWatch,
    clock: Clock,
    done: u64,
    progress: Option<Progress>,
}

impl<R: Read> StallReader<R> {
    pub fn new(inner: R, url: &str) -> Self {
        Self::with_clock(inner, url, stall_window(), Box::new(Instant::now))
    }

    /// Like [`Self::new`] with an explicit window and clock (tests).
    pub fn with_clock(inner: R, url: &str, window: Duration, clock: Clock) -> Self {
        let now = clock();
        Self {
            inner,
            url: url.to_owned(),
            watch: StallWatch::new(window, now),
            clock,
            done: 0,
            progress: None,
        }
    }

    /// Print `label: bytes of total (rate)` to stderr at most every 2 s.
    pub fn show_progress(self, label: &str, total: Option<u64>) -> Self {
        self.report_to(label, total, Box::new(|line| eprintln!("[clud] {line}")))
    }

    /// Like [`Self::show_progress`] with an explicit sink (tests).
    pub fn report_to(mut self, label: &str, total: Option<u64>, sink: Sink) -> Self {
        let now = (self.clock)();
        self.progress = Some(Progress {
            label: label.to_owned(),
            total,
            started: now,
            last_line: now,
            sink,
        });
        self
    }

    /// Bytes delivered so far.
    pub fn delivered(&self) -> u64 {
        self.done
    }

    fn stall(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::TimedOut,
            stall_error(&self.url, self.watch.window()),
        )
    }

    fn advance(&mut self, n: usize) {
        let now = (self.clock)();
        self.watch.progressed(now);
        self.done += n as u64;
        if let Some(progress) = &mut self.progress {
            if now.saturating_duration_since(progress.last_line) >= PROGRESS_EVERY {
                progress.last_line = now;
                let elapsed = now.saturating_duration_since(progress.started);
                let line = progress_line(&progress.label, self.done, progress.total, elapsed);
                (progress.sink)(&line);
            }
        }
    }
}

impl<R: Read> Read for StallReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.inner.read(buf) {
                Ok(n) => {
                    if n > 0 {
                        self.advance(n);
                    }
                    return Ok(n);
                }
                Err(error) if error.kind() == io::ErrorKind::TimedOut => return Err(self.stall()),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    if self.watch.stalled((self.clock)()) {
                        return Err(self.stall());
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
#[path = "install_stall_tests.rs"]
mod tests;
