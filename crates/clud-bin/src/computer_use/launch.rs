//! Making sure the driver exists before the harness asks for it (DD-245,
//! DD-246).
//!
//! The `cua` server downloads the driver on its first start, but Claude Code
//! gives a stdio MCP server only `MCP_TIMEOUT` (30 s by default) to answer
//! `initialize`. That is a total deadline clud cannot turn into stall
//! detection, and a first download on a slow link outlived it: the server was
//! dropped as failed, no `mcp__cua__*` tool was registered, and the system
//! prompt still told the agent computer use was available.
//!
//! A launch that registers the server therefore provisions a missing driver
//! before the harness starts, so the harness window only ever covers starting
//! an installed driver. The download has no total deadline; it fails only when
//! no byte arrives for the install stall window
//! ([`crate::install_stall`]), and prints its progress. Failure drops the
//! registration and says why.
//!
//! This reuses [`super::provision::ensure`]; there is no second installer.

use super::pin;
use super::provision::{self, Driver, Resolution};

/// What the launch must do about the driver before the harness starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// The driver resolves; nothing to do.
    Ready,
    /// Provision now, before the harness starts.
    ProvisionNow,
    /// The server cannot work; do not register it.
    Unavailable(String),
}

/// The decision, from where the driver resolves.
pub fn plan_for(resolution: Option<&Resolution>) -> Plan {
    match resolution {
        None => Plan::Unavailable("cua-driver publishes no build for this OS/architecture".into()),
        Some(Resolution::Ready(_)) => Plan::Ready,
        Some(Resolution::BadOverride(path)) => Plan::Unavailable(format!(
            "{}={} is not an executable file; fix or unset it",
            provision::OVERRIDE_ENV,
            path.display()
        )),
        Some(Resolution::Missing) => Plan::ProvisionNow,
    }
}

/// [`provision::ensure`] for this host. No total deadline: the download fails
/// only on a stall (DD-246).
pub fn ensure_for_host() -> Result<Driver, String> {
    let artifact =
        pin::for_host().ok_or("cua-driver publishes no build for this OS/architecture")?;
    let home = crate::home::user_home().ok_or("home directory unavailable")?;
    provision::ensure(&provision::host_inputs(&home, artifact))
}

fn host_resolution() -> Option<Resolution> {
    let artifact = pin::for_host()?;
    let home = crate::home::user_home()?;
    Some(provision::resolve(&provision::host_inputs(&home, artifact)))
}

/// The line printed before a launch-time install.
pub fn install_notice() -> String {
    format!(
        "[clud] computer use: installing the cua driver before the session starts. There is \
         no time limit while it makes progress; it stops only after {} s without data \
         (set {} to change that, or pass --no-computer-use to skip it).",
        crate::install_stall::stall_window().as_secs(),
        crate::install_stall::STALL_ENV
    )
}

/// Prepares a launch that registers the `cua` server. Returns `Err` with the
/// reason when the server must not be registered; the caller drops it and the
/// directive, so the agent is never told about tools that do not exist.
pub fn prepare() -> Result<(), String> {
    match plan_for(host_resolution().as_ref()) {
        Plan::Ready => Ok(()),
        Plan::Unavailable(reason) => Err(reason),
        Plan::ProvisionNow => {
            eprintln!("{}", install_notice());
            ensure_for_host().map(|_| ())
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
    fn a_missing_driver_is_provisioned_before_the_harness_starts() {
        assert_eq!(plan_for(Some(&Resolution::Missing)), Plan::ProvisionNow);
    }

    #[test]
    fn an_installed_driver_needs_nothing() {
        assert_eq!(plan_for(Some(&ready())), Plan::Ready);
    }

    #[test]
    fn a_broken_override_or_unsupported_host_is_never_registered() {
        let bad = Resolution::BadOverride(PathBuf::from("/nope"));
        let Plan::Unavailable(reason) = plan_for(Some(&bad)) else {
            panic!("a bad override must not register the server");
        };
        assert!(reason.contains(provision::OVERRIDE_ENV));
        assert!(matches!(plan_for(None), Plan::Unavailable(_)));
    }

    #[test]
    fn provisioning_has_no_total_deadline() {
        // DD-246: the old 150 s cap aborted steady installs on slow links.
        let source = include_str!("launch.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        for banned in [
            concat!("recv_", "timeout"),
            concat!("PROVISION_", "TIMEOUT"),
        ] {
            assert!(!code.contains(banned), "{banned} is back");
        }
        assert!(install_notice().contains(crate::install_stall::STALL_ENV));
    }

    #[test]
    fn the_notice_names_the_recovery_command() {
        let notice = unavailable_notice("offline");
        assert!(notice.contains("offline"));
        assert!(notice.contains("clud computer-use install"));
        assert!(notice.contains("not registered"));
    }
}
