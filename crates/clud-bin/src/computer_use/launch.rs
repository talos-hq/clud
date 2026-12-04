//! Making sure the driver exists before the harness asks for it (DD-245).
//!
//! The `cua` server downloads the driver on its first start, but Claude Code
//! gives a stdio MCP server only `MCP_TIMEOUT` (30 s by default) to answer
//! `initialize`. A first download on a slow link (a remote-assistance session
//! on a fresh machine) outlived that window: the server was dropped as failed,
//! no `mcp__cua__*` tool was registered, and the system prompt still told the
//! agent computer use was available.
//!
//! A launch that registers the server therefore resolves the driver first:
//! - remote-assistance sessions provision it before the harness starts, with a
//!   bounded wait; failure drops the registration and says why;
//! - other launches keep the lazy first-start download, but the harness gets a
//!   startup window that fits it (`MCP_TIMEOUT`, unless the user set one).
//!
//! Both paths reuse [`super::provision::ensure`]; there is no second installer.

use std::sync::mpsc;
use std::time::Duration;

use super::pin;
use super::provision::{self, Driver, Resolution};

/// Upper bound for one provisioning attempt: catalog lookup plus download.
pub const PROVISION_TIMEOUT: Duration = Duration::from_secs(150);

/// Claude Code's MCP startup window for a launch whose driver is not yet
/// installed (milliseconds), longer than [`PROVISION_TIMEOUT`].
pub const LAZY_MCP_TIMEOUT_MS: &str = "180000";

/// Claude Code's MCP server startup timeout variable.
pub const MCP_TIMEOUT_ENV: &str = "MCP_TIMEOUT";

/// What the launch must do about the driver before the harness starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// The driver resolves; nothing to do.
    Ready,
    /// Provision now, before the harness starts.
    ProvisionNow,
    /// Leave provisioning to the server's first start, with a startup window
    /// that fits a download.
    Lazy,
    /// The server cannot work; do not register it.
    Unavailable(String),
}

/// The decision, from where the driver resolves and the kind of launch.
pub fn plan_for(resolution: Option<&Resolution>, remote_session: bool) -> Plan {
    match resolution {
        None => Plan::Unavailable("cua-driver publishes no build for this OS/architecture".into()),
        Some(Resolution::Ready(_)) => Plan::Ready,
        Some(Resolution::BadOverride(path)) => Plan::Unavailable(format!(
            "{}={} is not an executable file; fix or unset it",
            provision::OVERRIDE_ENV,
            path.display()
        )),
        Some(Resolution::Missing) if remote_session => Plan::ProvisionNow,
        Some(Resolution::Missing) => Plan::Lazy,
    }
}

/// The `MCP_TIMEOUT` value to give the harness for a lazy launch, or `None`
/// when the user already chose one.
pub fn lazy_mcp_timeout(current: Option<&str>) -> Option<&'static str> {
    match current {
        Some(value) if !value.trim().is_empty() => None,
        _ => Some(LAZY_MCP_TIMEOUT_MS),
    }
}

/// Runs `work` on a helper thread and waits at most `limit` for it. On a
/// timeout the thread is left to finish on its own; its result is ignored.
pub fn bounded<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    match receiver.recv_timeout(limit) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
            "provisioning did not finish within {} s",
            limit.as_secs()
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("provisioning stopped without a result".into())
        }
    }
}

/// [`provision::ensure`] for this host, bounded by [`PROVISION_TIMEOUT`].
pub fn ensure_bounded() -> Result<Driver, String> {
    bounded(PROVISION_TIMEOUT, || {
        let artifact =
            pin::for_host().ok_or("cua-driver publishes no build for this OS/architecture")?;
        let home = crate::home::user_home().ok_or("home directory unavailable")?;
        provision::ensure(&provision::host_inputs(&home, artifact))
    })
}

fn host_resolution() -> Option<Resolution> {
    let artifact = pin::for_host()?;
    let home = crate::home::user_home()?;
    Some(provision::resolve(&provision::host_inputs(&home, artifact)))
}

/// Prepares a launch that registers the `cua` server. Returns `Err` with the
/// reason when the server must not be registered; the caller drops it and the
/// directive, so the agent is never told about tools that do not exist.
pub fn prepare(remote_session: bool) -> Result<(), String> {
    match plan_for(host_resolution().as_ref(), remote_session) {
        Plan::Ready => Ok(()),
        Plan::Unavailable(reason) => Err(reason),
        Plan::Lazy => {
            let current = std::env::var(MCP_TIMEOUT_ENV).ok();
            if let Some(value) = lazy_mcp_timeout(current.as_deref()) {
                // SAFETY: launch setup, before the harness starts; the child
                // inherits the value. main.rs sets launch variables the same way.
                unsafe { std::env::set_var(MCP_TIMEOUT_ENV, value) };
            }
            Ok(())
        }
        Plan::ProvisionNow => {
            eprintln!(
                "[clud] computer use: installing the cua driver before the session starts \
                 (up to {} s)",
                PROVISION_TIMEOUT.as_secs()
            );
            ensure_bounded().map(|_| ())
        }
    }
}

/// The message printed when [`prepare`] fails.
pub fn unavailable_notice(reason: &str) -> String {
    format!(
        "[clud] computer use unavailable for this session: {reason}. The `cua` server is \
         not registered; run `clud computer-use install`, then start a new session."
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::computer_use::provision::Source;

    fn ready() -> Resolution {
        Resolution::Ready(Driver {
            path: PathBuf::from("/x/cua-driver"),
            source: Source::Managed,
        })
    }

    #[test]
    fn a_remote_session_provisions_a_missing_driver_before_the_harness_starts() {
        assert_eq!(
            plan_for(Some(&Resolution::Missing), true),
            Plan::ProvisionNow
        );
    }

    #[test]
    fn a_local_launch_keeps_the_lazy_download_with_a_window_that_fits_it() {
        assert_eq!(plan_for(Some(&Resolution::Missing), false), Plan::Lazy);
        assert_eq!(lazy_mcp_timeout(None), Some(LAZY_MCP_TIMEOUT_MS));
        assert_eq!(lazy_mcp_timeout(Some("  ")), Some(LAZY_MCP_TIMEOUT_MS));
        assert_eq!(
            lazy_mcp_timeout(Some("5000")),
            None,
            "the user's value wins"
        );
        let window: u64 = LAZY_MCP_TIMEOUT_MS.parse().unwrap();
        assert!(window > PROVISION_TIMEOUT.as_millis() as u64);
    }

    #[test]
    fn an_installed_driver_needs_nothing_either_way() {
        assert_eq!(plan_for(Some(&ready()), true), Plan::Ready);
        assert_eq!(plan_for(Some(&ready()), false), Plan::Ready);
    }

    #[test]
    fn a_broken_override_or_unsupported_host_is_never_registered() {
        let bad = Resolution::BadOverride(PathBuf::from("/nope"));
        for remote in [true, false] {
            let Plan::Unavailable(reason) = plan_for(Some(&bad), remote) else {
                panic!("a bad override must not register the server");
            };
            assert!(reason.contains(provision::OVERRIDE_ENV));
            assert!(matches!(plan_for(None, remote), Plan::Unavailable(_)));
        }
    }

    #[test]
    fn bounded_returns_the_result_or_fails_loudly_on_timeout() {
        assert_eq!(bounded(Duration::from_secs(5), || Ok(7)), Ok(7));
        let slow = bounded(Duration::from_millis(20), || {
            std::thread::sleep(Duration::from_secs(2));
            Ok(())
        });
        assert!(slow.unwrap_err().contains("did not finish"));
        let failed: Result<(), String> = bounded(Duration::from_secs(5), || Err("boom".into()));
        assert_eq!(failed, Err("boom".into()));
    }

    #[test]
    fn the_notice_names_the_recovery_command() {
        let notice = unavailable_notice("offline");
        assert!(notice.contains("offline"));
        assert!(notice.contains("clud computer-use install"));
        assert!(notice.contains("not registered"));
    }
}
