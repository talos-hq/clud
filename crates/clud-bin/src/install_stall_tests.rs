use std::io::{self, Read};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::*;

/// A fake clock the test advances by hand.
#[derive(Clone)]
struct FakeClock(Arc<Mutex<Instant>>);

impl FakeClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn advance(&self, by: Duration) {
        *self.0.lock().unwrap() += by;
    }

    fn boxed(&self) -> Clock {
        let inner = Arc::clone(&self.0);
        Box::new(move || *crate::sync::lock_for_test(&inner).unwrap())
    }
}

/// Each step advances the fake clock, then yields bytes or a would-block.
enum Step {
    Bytes(Duration, usize),
    Wait(Duration),
}

struct Scripted {
    clock: FakeClock,
    steps: std::vec::IntoIter<Step>,
    /// Bytes of the current chunk not yet handed out (small caller buffers).
    pending: usize,
}

impl Read for Scripted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pending == 0 {
            match self.steps.next() {
                None => return Ok(0),
                Some(Step::Bytes(after, n)) => {
                    self.clock.advance(after);
                    self.pending = n;
                }
                Some(Step::Wait(after)) => {
                    self.clock.advance(after);
                    return Err(io::ErrorKind::WouldBlock.into());
                }
            }
        }
        let n = self.pending.min(buf.len());
        buf[..n].fill(7);
        self.pending -= n;
        Ok(n)
    }
}

fn reader(clock: &FakeClock, steps: Vec<Step>, window: Duration) -> StallReader<Scripted> {
    let inner = Scripted {
        clock: clock.clone(),
        steps: steps.into_iter(),
        pending: 0,
    };
    StallReader::with_clock(
        inner,
        "https://example.test/driver.tgz",
        window,
        clock.boxed(),
    )
}

#[test]
fn a_slow_but_steady_download_outlives_any_old_total_deadline() {
    let clock = FakeClock::new();
    // 1 KiB every 50 s for 2 hours: far past the old 150 s / 300 s deadlines,
    // never a full 60 s window without a byte.
    let steps = (0..144)
        .map(|_| Step::Bytes(Duration::from_secs(50), 1024))
        .collect();
    let mut body = reader(&clock, steps, Duration::from_secs(60));
    let mut out = Vec::new();
    body.read_to_end(&mut out)
        .expect("steady progress never stalls");
    assert_eq!(out.len(), 144 * 1024);
    assert_eq!(body.delivered(), 144 * 1024);
}

#[test]
fn waits_shorter_than_the_window_are_retried() {
    let clock = FakeClock::new();
    let steps = vec![
        Step::Wait(Duration::from_secs(30)),
        Step::Wait(Duration::from_secs(29)),
        Step::Bytes(Duration::from_secs(0), 10),
    ];
    let mut out = Vec::new();
    reader(&clock, steps, Duration::from_secs(60))
        .read_to_end(&mut out)
        .expect("59 s of silence is inside a 60 s window");
    assert_eq!(out.len(), 10);
}

#[test]
fn a_stalled_download_fails_naming_the_url_and_the_window() {
    let clock = FakeClock::new();
    let steps = vec![
        Step::Bytes(Duration::from_secs(1), 100),
        Step::Wait(Duration::from_secs(40)),
        Step::Wait(Duration::from_secs(40)),
    ];
    let mut out = Vec::new();
    let error = reader(&clock, steps, Duration::from_secs(60))
        .read_to_end(&mut out)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    let message = error.to_string();
    assert!(
        message.contains("https://example.test/driver.tgz"),
        "{message}"
    );
    assert!(message.contains("60 s"), "{message}");
    assert!(message.contains(STALL_ENV), "{message}");
}

#[test]
fn a_transport_read_timeout_is_reported_as_a_stall() {
    struct TimesOut;
    impl Read for TimesOut {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::TimedOut.into())
        }
    }
    let clock = FakeClock::new();
    let mut body =
        StallReader::with_clock(TimesOut, "https://x.test/a", DEFAULT_STALL, clock.boxed());
    let message = body.read(&mut [0; 8]).unwrap_err().to_string();
    assert!(
        message.contains("https://x.test/a") && message.contains("120 s"),
        "{message}"
    );
}

#[test]
fn progress_lines_show_bytes_and_rate_at_most_every_two_seconds() {
    let clock = FakeClock::new();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    let steps = (0..10)
        .map(|_| Step::Bytes(Duration::from_secs(1), 1024))
        .collect();
    let mut out = Vec::new();
    reader(&clock, steps, Duration::from_secs(60))
        .report_to(
            "cua-driver",
            Some(10 * 1024),
            Box::new(move |line| {
                crate::sync::lock_for_test(&sink)
                    .unwrap()
                    .push(line.to_owned())
            }),
        )
        .read_to_end(&mut out)
        .unwrap();
    let lines = crate::sync::lock_for_test(&lines).unwrap();
    assert_eq!(lines.len(), 5, "{lines:?}");
    assert_eq!(lines[0], "cua-driver: 2.0 KiB of 10.0 KiB (1.0 KiB/s)");
}

#[test]
fn the_stall_window_parses_the_override_and_ignores_nonsense() {
    assert_eq!(parse_stall_window(None), DEFAULT_STALL);
    assert_eq!(parse_stall_window(Some("300")), Duration::from_secs(300));
    assert_eq!(parse_stall_window(Some(" 5 ")), Duration::from_secs(5));
    assert_eq!(parse_stall_window(Some("0")), DEFAULT_STALL);
    assert_eq!(parse_stall_window(Some("soon")), DEFAULT_STALL);
}

#[test]
fn stall_watch_resets_on_progress() {
    let start = Instant::now();
    let mut watch = StallWatch::new(Duration::from_secs(10), start);
    assert!(!watch.stalled(start + Duration::from_secs(9)));
    watch.progressed(start + Duration::from_secs(9));
    assert!(!watch.stalled(start + Duration::from_secs(18)));
    assert!(watch.stalled(start + Duration::from_secs(19)));
}

#[test]
fn tree_bytes_counts_nested_files_as_growth() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    assert_eq!(tree_bytes(dir.path()), 0);
    std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
    std::fs::write(dir.path().join("a/b/part"), [0u8; 300]).unwrap();
    std::fs::write(dir.path().join("top"), [0u8; 12]).unwrap();
    assert_eq!(tree_bytes(dir.path()), 312);
    assert_eq!(tree_bytes(&dir.path().join("missing")), 0);
}

#[test]
fn install_agents_carry_no_overall_deadline() {
    let source = include_str!("install_stall.rs");
    let agent = source.split("pub fn agent(").nth(1).unwrap();
    let body = &agent[..agent.find("\n}\n").unwrap()];
    assert!(body.contains(".timeout_read(") && body.contains(".timeout_connect("));
    assert!(!body.contains(concat!(".timeout", "(")));
}
