//! `clud doctor --prompt` (#3121 stage 1): a ten-second check, with no sudo
//! involved, of which lokr would run, which display backends exist and whether
//! a prompt window really opens.
use super::lokr::{self, Source};
use super::session::{Open, Reply, Window};
use super::sudo_grant::{self, Choice, Facts};
use super::{Failure, Options};
use clap::Parser;
use std::path::Path;
use std::time::Duration;

/// A doctor test window may stay open this long before it counts as unanswered.
const TEST_WINDOW_TIMEOUT: Duration = Duration::from_secs(30);

/// Which ways a prompt could reach the user on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Backends {
    pub wayland: Option<String>,
    pub x11: Option<String>,
    pub tty: bool,
}

impl Backends {
    pub(super) fn any(&self) -> bool {
        self.wayland.is_some() || self.x11.is_some() || self.tty
    }
}

/// Pure detection: `env` reads variables, `exists` probes a socket path.
pub(super) fn detect(
    env: impl Fn(&str) -> Option<String>,
    exists: impl Fn(&Path) -> bool,
    tty: bool,
) -> Backends {
    let wayland = env("WAYLAND_DISPLAY")
        .filter(|name| !name.is_empty())
        .filter(|name| {
            let path = Path::new(name);
            if path.is_absolute() {
                exists(path)
            } else {
                env("XDG_RUNTIME_DIR").is_some_and(|dir| exists(&Path::new(&dir).join(name)))
            }
        });
    let x11 = env("DISPLAY")
        .filter(|name| !name.is_empty())
        .filter(|name| {
            // `:N[.S]` is a local socket we can check; `host:N` is taken on trust.
            match name.strip_prefix(':') {
                Some(rest) => {
                    let number = rest.split('.').next().unwrap_or("");
                    exists(&Path::new("/tmp/.X11-unix").join(format!("X{number}")))
                }
                None => true,
            }
        });
    Backends { wayland, x11, tty }
}

fn describe(backends: &Backends) -> Vec<String> {
    let line = |label: &str, value: &Option<String>| match value {
        Some(name) => format!("  {label}: available ({name})"),
        None => format!("  {label}: not available"),
    };
    vec![
        line("Wayland", &backends.wayland),
        line("X11", &backends.x11),
        format!(
            "  TTY: {}",
            if backends.tty {
                "available (controlling terminal)"
            } else {
                "not available"
            }
        ),
    ]
}

fn lokr_version(path: &Path, source: Source) -> String {
    if source == Source::Pinned {
        if let Some(version) = crate::managed_lokr::pinned_version() {
            return version;
        }
    }
    crate::loop_spec::run_capture(
        vec![path.to_string_lossy().into_owned(), "--version".into()],
        None,
    )
    .ok()
    .filter(|(code, _)| *code == 0)
    .and_then(|(_, text)| text.lines().next().map(|line| line.trim().to_string()))
    .filter(|line| !line.is_empty())
    .unwrap_or_else(|| "unknown".into())
}

/// The dummy request shown by the test window; nothing typed is kept.
fn test_options(sink: &Path) -> Options {
    Options::try_parse_from([
        "secret",
        "--title",
        "clud doctor prompt test",
        "--message",
        "Type anything and submit, or cancel. This only tests the window; nothing is stored or run.",
        "--to-file",
        &sink.to_string_lossy(),
    ])
    .expect("static doctor prompt options parse")
}

/// Verdict of the test window, as (passed, one-line reason).
fn verdict(result: Result<(), Failure>, backends: &Backends) -> (bool, String) {
    match result {
        Ok(()) => (true, "the window opened and accepted input".into()),
        Err(Failure::Cancelled) => (true, "the window opened and was cancelled".into()),
        Err(Failure::TimedOut) => (
            false,
            "nobody answered within the time limit; the window may have opened behind other windows or not at all".into(),
        ),
        Err(Failure::NoLokr) => (false, super::NO_LOKR_MESSAGE.into()),
        Err(_) => {
            let mut reason = String::from("lokr started but could not show a window");
            if backends.wayland.is_some() && backends.x11.is_some() {
                reason.push_str(
                    "; on Wayland, retry with `env -u WAYLAND_DISPLAY clud doctor --prompt` to test over X11/XWayland",
                );
            }
            (false, reason)
        }
    }
}

fn host_backends() -> Backends {
    detect(
        |key| std::env::var(key).ok(),
        Path::exists,
        std::fs::File::open("/dev/tty").is_ok(),
    )
}

fn demo_open(kind: &'static str, timeout: Duration) -> Open {
    let facts = Facts {
        session: true,
        ..Facts::default()
    };
    let is_consent = kind == "consent";
    let (reason, footer) = if is_consent {
        (
            "Testing the clud administrator consent dialog (clud doctor --prompt)",
            "Test mode: press Enter or click OK to accept, or press Escape to cancel.",
        )
    } else {
        (
            "Testing the clud sudo password dialog (clud doctor --prompt)",
            "Test mode: type anything and press Enter (or type \"wrong\" to test retry), or press Escape to cancel.",
        )
    };
    Open {
        kind,
        title: Some("Authentication Required".into()),
        command: Some("id --user (demo only — nothing is executed)".into()),
        host: Some(super::sudo::host_name()),
        reason: Some(reason.into()),
        account: (!is_consent).then(|| "demo".into()),
        requester: Some("clud doctor --prompt".into()),
        max_attempts: (!is_consent).then_some(3),
        durations: facts.picker(sudo_grant::until_label),
        deadline_secs: Some(super::session::deadline_secs(timeout)),
        footer: Some(footer.into()),
    }
}

/// Open the real `--session` elevation dialog against a built-in demo verifier
/// (no sudo is touched; submitting anything succeeds, or type `"wrong"` to test
/// inline retry). Falls back to the legacy single-shot prompt when lokr does
/// not support `--session`.
fn open_test_dialog(timeout: Duration) -> Result<(), Failure> {
    let kind = if crate::platform::host::WINDOWS {
        "consent"
    } else {
        "elevation"
    };
    let open = demo_open(kind, timeout);
    let mut window = match Window::open(open, None) {
        Ok(window) => window,
        Err(Failure::Unavailable) => {
            let dir =
                kernal_api::platform::fs::TemporaryDirectory::new().map_err(|_| Failure::Sink)?;
            let options = test_options(&dir.path().join("credential"));
            return lokr::request_within(&options, timeout);
        }
        Err(error) => return Err(error),
    };
    for attempt in 1..=3 {
        let answer = window.answer()?;
        let chosen = Choice::from_id(answer.duration_id.as_deref());
        if kind == "elevation" && answer.secret.as_str() == "wrong" {
            let attempts_left = 3 - attempt;
            let reply = Reply::Rejected {
                attempt: if attempts_left == 0 {
                    attempt
                } else {
                    attempt + 1
                },
                attempts_left,
                message: None,
            };
            if attempts_left == 0 {
                window.conclude(&reply);
                return Ok(());
            }
            window.send(&reply)?;
            continue;
        }
        window.conclude(&Reply::Accepted);
        println!("selected duration: {}", chosen.label());
        return Ok(());
    }
    Ok(())
}

/// `clud doctor --prompt [--no-open]`: exit 0 when a prompt can open.
pub fn run(open_window: bool) -> i32 {
    let located = lokr::locate();
    match &located {
        Ok((path, source)) => println!(
            "lokr: {} (version {}, {})",
            path.display(),
            lokr_version(path, *source),
            source.label()
        ),
        Err(Failure::NoLokr) => {
            println!("lokr: not found (no pinned lokr, none next to clud or on PATH)");
            eprintln!("clud doctor --prompt: FAIL: {}", super::NO_LOKR_MESSAGE);
            return 1;
        }
        Err(_) => {
            println!("lokr: {}", crate::managed_lokr::preview());
            eprintln!("clud doctor --prompt: FAIL: the pinned lokr could not be installed or started; reinstall clud from a published installer.");
            return 1;
        }
    }
    let backends = if crate::platform::host::LINUX {
        let backends = host_backends();
        println!("display backends:");
        for line in describe(&backends) {
            println!("{line}");
        }
        if !backends.any() {
            eprintln!("clud doctor --prompt: FAIL: no Wayland or X11 display and no controlling terminal, so no prompt can reach a user");
            return 1;
        }
        backends
    } else {
        println!("display backends: native window system");
        Backends {
            wayland: None,
            x11: None,
            tty: false,
        }
    };
    if !open_window {
        println!("window: not tested (--no-open)");
        return 0;
    }
    if crate::platform::host::WINDOWS {
        println!(
            "opening a test consent prompt (press Enter or click OK, or Escape to cancel); nothing is stored or run..."
        );
    } else {
        println!(
            "opening a test prompt (type anything and press Enter, or Escape to cancel); nothing is stored or run..."
        );
    }
    let timeout = TEST_WINDOW_TIMEOUT.min(lokr::prompt_timeout());
    let (passed, reason) = verdict(open_test_dialog(timeout), &backends);
    if passed {
        println!("window: ok ({reason})");
        0
    } else {
        eprintln!("clud doctor --prompt: FAIL: {reason}");
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &'static [(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn wayland_needs_its_socket_and_x11_its_local_socket() {
        let env = env_of(&[
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("DISPLAY", ":0"),
        ]);
        let both = detect(&env, |_| true, false);
        assert_eq!(both.wayland.as_deref(), Some("wayland-0"));
        assert_eq!(both.x11.as_deref(), Some(":0"));
        assert!(both.any());
        let neither = detect(&env, |_| false, false);
        assert!(!neither.any());
        let tty_only = detect(env_of(&[]), |_| false, true);
        assert!(tty_only.any() && tty_only.wayland.is_none());
    }

    #[test]
    fn remote_display_is_trusted_and_dotted_screen_is_stripped() {
        let remote = detect(env_of(&[("DISPLAY", "host:10")]), |_| false, false);
        assert!(remote.x11.is_some());
        let probed = std::cell::RefCell::new(None);
        detect(
            env_of(&[("DISPLAY", ":1.0")]),
            |path| {
                *probed.borrow_mut() = Some(path.to_path_buf());
                true
            },
            false,
        );
        assert_eq!(
            probed.borrow().as_deref(),
            Some(Path::new("/tmp/.X11-unix/X1"))
        );
    }

    #[test]
    fn test_prompt_options_are_valid() {
        let options = test_options(Path::new("/tmp/x"));
        assert!(options.to_file.is_some());
    }

    #[test]
    fn demo_open_matches_redesign_contract_for_elevation_and_consent() {
        let elevation = demo_open("elevation", Duration::from_secs(30));
        assert_eq!(elevation.title.as_deref(), Some("Authentication Required"));
        assert_eq!(elevation.account.as_deref(), Some("demo"));
        let ids: Vec<_> = elevation
            .durations
            .as_deref()
            .expect("demo includes duration picker")
            .iter()
            .map(|d| d.id.as_str())
            .collect();
        assert_eq!(ids, ["once", "session", "8h", "24h"]);

        let consent = demo_open("consent", Duration::from_secs(30));
        assert_eq!(consent.title.as_deref(), Some("Authentication Required"));
        assert_eq!(consent.account, None);
        assert_eq!(consent.max_attempts, None);
        assert!(consent.reason.as_deref().unwrap().contains("consent"));
        assert!(!consent.footer.as_deref().unwrap().contains("wrong"));
    }

    #[test]
    fn cancel_passes_and_failure_explains_itself() {
        let none = Backends {
            wayland: None,
            x11: None,
            tty: false,
        };
        assert!(verdict(Ok(()), &none).0);
        assert!(verdict(Err(Failure::Cancelled), &none).0);
        let (passed, reason) = verdict(Err(Failure::TimedOut), &none);
        assert!(!passed && reason.contains("nobody answered"));
        let both = Backends {
            wayland: Some("w".into()),
            x11: Some(":0".into()),
            tty: false,
        };
        let (passed, reason) = verdict(Err(Failure::Sink), &both);
        assert!(!passed && reason.contains("WAYLAND_DISPLAY"), "{reason}");
        assert!(!verdict(Err(Failure::NoLokr), &none).0);
    }
}
