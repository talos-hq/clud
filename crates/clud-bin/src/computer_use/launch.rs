//! Deciding at launch whether the `cua` server can be registered (DD-245,
//! superseded in part by DD-247).
//!
//! DD-245/DD-246 downloaded a missing driver here, before the harness
//! started, because the server used to download inside the harness's
//! `MCP_TIMEOUT` startup window. Since DD-247 the server answers startup from
//! a bundled snapshot ([`super::lazy_mcp`]) and downloads the driver only on
//! the first tool call, so a launch never downloads anything. What remains is
//! DD-245's honesty rule: a server that can never start (unsupported host,
//! broken `CLUD_CUA_DRIVER`) is not registered, and the launch says why.

use super::pin;
use super::provision::{self, Resolution};

/// What the launch must do about the driver before the harness starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// The driver resolves; nothing to do.
    Ready,
    /// Not installed yet; the server installs it on the first tool call.
    InstallOnFirstUse,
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
        Some(Resolution::Missing) => Plan::InstallOnFirstUse,
    }
}

fn host_resolution() -> Option<Resolution> {
    let artifact = pin::for_host()?;
    let home = crate::home::user_home()?;
    Some(provision::resolve(&provision::host_inputs(&home, artifact)))
}

/// Prepares a launch that registers the `cua` server. Returns `Err` with the
/// reason when the server must not be registered; the caller drops it and the
/// directive, so the agent is never told about tools that do not exist.
pub fn prepare() -> Result<(), String> {
    match plan_for(host_resolution().as_ref()) {
        Plan::Ready | Plan::InstallOnFirstUse => Ok(()),
        Plan::Unavailable(reason) => Err(reason),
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
        Resolution::Ready(provision::Driver {
            path: PathBuf::from("/x/cua-driver"),
            source: Source::Managed,
        })
    }

    #[test]
    fn a_missing_driver_is_left_for_the_first_tool_call() {
        // DD-247: the launch never downloads the driver.
        assert_eq!(
            plan_for(Some(&Resolution::Missing)),
            Plan::InstallOnFirstUse
        );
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
    fn the_launch_never_downloads_the_driver() {
        let source = include_str!("launch.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        for banned in [concat!("ensure", "("), concat!("install", "_latest")] {
            assert!(
                !code.contains(banned),
                "{banned} is back in the launch path"
            );
        }
    }

    #[test]
    fn the_notice_names_the_recovery_command() {
        let notice = unavailable_notice("offline");
        assert!(notice.contains("offline"));
        assert!(notice.contains("clud computer-use install"));
        assert!(notice.contains("not registered"));
    }
}
