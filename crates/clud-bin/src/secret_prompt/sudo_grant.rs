//! How long a `clud sudo` approval lasts (talos-hq/clud#3121 sections 6.1,
//! 6.3 and 6.4; F12).
//!
//! The person typing the password chooses: **Just this once | This session |
//! 8 hours | 24 hours**, default once. A longer choice becomes an absolute
//! deadline on the session leader (`sudo_cache.rs`), which keeps sudo's own
//! ticket alive until then and runs `sudo -k` at the end. Nothing here
//! stores a password. This module is the policy: which options the picker
//! offers, what the administrator's policy file allows, what clud has
//! learned about this host's sudo, and when a grant ends.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::session::DurationOption;
use crate::platform::sudo_cache as host;

/// The longest grant for a request made on this machine.
pub(crate) const LOCAL_CAP: Duration = Duration::from_secs(24 * 60 * 60);
/// Requests through `clud remote` keep remote connect's cap (DD-216).
pub(crate) const REMOTE_CAP: Duration = crate::remote_connect::leader::CAP;
/// Safety ceiling for the "This session" grant (also ends immediately on session exit).
pub(crate) const SESSION_CAP: Duration = REMOTE_CAP;
/// `CLUD_SUDO_REMEMBER_SECS`: `0` hides the picker (never remember); a
/// positive value caps every grant at that many seconds.
pub(crate) const REMEMBER_ENV: &str = "CLUD_SUDO_REMEMBER_SECS";

pub(crate) const WHY_POLICY: &str = "Limited by this computer's policy.";
pub(crate) const WHY_NO_TICKET: &str =
    "Not available: this computer's sudo policy asks for the password every time.";
pub(crate) const WHY_REMOTE: &str = "Remote requests are limited to 4 hours.";
pub(crate) const WHY_NO_SESSION: &str = "Not available outside a clud session.";
pub(crate) const WHY_NO_LEADER: &str =
    "Not available: clud could not start the process that keeps access for this session.";
pub(crate) const WHY_OVER_THE_SHOULDER: &str =
    "Not available: UAC elevates to a different administrator account; only 'Just this once' is allowed.";
pub(crate) const DOWNGRADED: &str =
    "This computer's sudo policy does not keep authorization. Approved for this command only.";

/// One picker option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum Choice {
    Once,
    Session,
    EightHours,
    Day,
}

impl Choice {
    pub(crate) const ALL: [Self; 4] = [Self::Once, Self::Session, Self::EightHours, Self::Day];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Session => "session",
            Self::EightHours => "8h",
            Self::Day => "24h",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Once => "Just this once",
            Self::Session => "This session",
            Self::EightHours => "8 hours",
            Self::Day => "24 hours",
        }
    }

    /// How long the grant lasts; zero for once.
    pub(crate) fn length(self) -> Duration {
        match self {
            Self::Once => Duration::ZERO,
            Self::Session => SESSION_CAP,
            Self::EightHours => Duration::from_secs(8 * 60 * 60),
            Self::Day => Duration::from_secs(24 * 60 * 60),
        }
    }

    /// The choice lokr reported. Anything unknown, or none, is once: a
    /// grant only ever comes from an explicit choice. Accepts legacy `"1h"`
    /// as an alias for `Session`.
    pub(crate) fn from_id(id: Option<&str>) -> Self {
        match id {
            Some("session" | "1h") => Self::Session,
            other => Self::ALL
                .into_iter()
                .find(|choice| Some(choice.id()) == other)
                .unwrap_or(Self::Once),
        }
    }
}

/// The administrator's policy file (spec 6.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Policy {
    /// `sudo.max_remember`: the longest choice offered.
    pub max_remember: Option<Choice>,
    /// Extra duration ceiling preserved for legacy `max_remember = "1h"` so an
    /// existing 1-hour policy is never silently relaxed to `SESSION_CAP`.
    pub max_duration: Option<Duration>,
    /// `sudo.remember = "sudo-policy"`: never refresh the ticket, so a grant
    /// lasts only as long as sudo's own `timestamp_timeout`.
    pub sudo_policy_only: bool,
}

/// Parse `policy.toml`. Unknown keys are ignored; a bad value is an error
/// so a typo in a cap is not silently read as "no cap".
pub(crate) fn parse_policy(text: &str) -> Result<Policy, String> {
    let document: toml_edit::DocumentMut = text.parse().map_err(|error| format!("{error}"))?;
    let Some(sudo) = document.get("sudo") else {
        return Ok(Policy::default());
    };
    let mut policy = Policy::default();
    if let Some(value) = sudo.get("max_remember") {
        let text = value.as_str().ok_or("sudo.max_remember must be a string")?;
        policy.max_remember = Some(match text {
            "once" => Choice::Once,
            "session" => Choice::Session,
            "1h" => {
                policy.max_duration = Some(Duration::from_secs(60 * 60));
                Choice::Session
            }
            "8h" => Choice::EightHours,
            "24h" => Choice::Day,
            _ => {
                return Err(format!(
                    "sudo.max_remember = {text:?}: expected once, session, 1h, 8h or 24h"
                ))
            }
        });
    }
    if let Some(value) = sudo.get("remember") {
        match value.as_str() {
            Some("sudo-policy") => policy.sudo_policy_only = true,
            Some("clud") => {}
            _ => return Err("sudo.remember must be \"sudo-policy\" or \"clud\"".into()),
        }
    }
    Ok(policy)
}

/// Where this host keeps the policy file, if it has one.
pub(crate) fn policy_path() -> Option<PathBuf> {
    if crate::platform::host::MACOS {
        Some(PathBuf::from(
            "/Library/Application Support/clud/policy.toml",
        ))
    } else if crate::platform::host::UNIX {
        Some(PathBuf::from("/etc/clud/policy.toml"))
    } else {
        let data = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        Some(data.join("clud").join("policy.toml"))
    }
}

/// The policy in force. A file that is not owned by root, or that others
/// can write, is ignored with a warning: it would let the agent's own user
/// raise its cap. A file that does not parse caps everything at once, the
/// safe reading of an administrator's intent.
pub(crate) fn load_policy() -> Policy {
    let Some(path) = policy_path() else {
        return Policy::default();
    };
    load_policy_from(&path, host::root_owned(&path))
}

pub(crate) fn load_policy_from(path: &Path, trusted: bool) -> Policy {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Policy::default();
    };
    if !trusted {
        eprintln!(
            "clud sudo: ignoring {}: it must be owned by root (Administrators on Windows) and writable by them only",
            path.display()
        );
        return Policy::default();
    }
    parse_policy(&text).unwrap_or_else(|error| {
        eprintln!(
            "clud sudo: {}: {error}; offering only \"Just this once\"",
            path.display()
        );
        Policy {
            max_remember: Some(Choice::Once),
            max_duration: None,
            sudo_policy_only: false,
        }
    })
}

/// What clud has learned about this host's sudo, cached per host and sudo
/// binary so the second prompt can disable what cannot work (spec 6.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Capabilities {
    /// `false` when `sudo -n -v` failed right after a validation
    /// (`timestamp_timeout=0`).
    pub keeps_ticket: Option<bool>,
    /// `true` when a process outside the leader's children shares the
    /// ticket (`timestamp_type=global`).
    pub global: Option<bool>,
}

fn capabilities_path() -> Option<PathBuf> {
    Some(
        crate::home::user_home()?
            .join(".clud")
            .join("state")
            .join("sudo-capabilities.json"),
    )
}

fn capabilities_key() -> String {
    let sudo = which::which("sudo")
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "sudo".into());
    format!("{}|{sudo}", super::sudo::host_name())
}

pub(crate) fn load_capabilities() -> Capabilities {
    capabilities_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<BTreeMap<String, Capabilities>>(&text).ok())
        .and_then(|map| map.get(&capabilities_key()).copied())
        .unwrap_or_default()
}

pub(crate) fn store_capabilities(caps: Capabilities) {
    let Some(path) = capabilities_path() else {
        return;
    };
    let mut map: BTreeMap<String, Capabilities> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    map.insert(capabilities_key(), caps);
    if let (Some(parent), Ok(text)) = (path.parent(), serde_json::to_vec_pretty(&map)) {
        let _ = std::fs::create_dir_all(parent);
        let _ = std::fs::write(&path, text);
    }
}

/// Everything that decides what the picker offers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub policy: Policy,
    pub caps: Capabilities,
    /// The request came through `clud remote`.
    pub remote: bool,
    /// A session leader exists to hold a grant.
    pub session: bool,
    /// There is a clud session, but its leader could not take the request.
    pub leader_failed: bool,
    /// `CLUD_SUDO_REMEMBER_SECS`: `Some(ZERO)` hides the picker; a positive
    /// value caps every grant.
    pub user_cap: Option<Duration>,
    /// Windows over-the-shoulder UAC / Administrator Protection where the
    /// elevated token belongs to a different account than the caller (#3307).
    pub over_the_shoulder: bool,
}

pub(crate) fn user_cap_from(value: Option<&str>) -> Option<Duration> {
    value?.trim().parse::<u64>().ok().map(Duration::from_secs)
}

impl Facts {
    /// The longest grant these facts allow.
    pub(crate) fn cap(&self) -> Duration {
        let mut cap = if self.remote { REMOTE_CAP } else { LOCAL_CAP };
        if let Some(policy_cap) = self.policy.max_duration {
            cap = cap.min(policy_cap);
        }
        if let Some(user) = self.user_cap {
            cap = cap.min(user);
        }
        cap
    }

    /// The picker is hidden when the user turned remembering off.
    pub(crate) fn picker_hidden(&self) -> bool {
        self.user_cap == Some(Duration::ZERO)
    }

    /// Why `choice` cannot be offered, or `None` when it can.
    pub(crate) fn why_disabled(&self, choice: Choice) -> Option<&'static str> {
        if choice == Choice::Once {
            return None;
        }
        if self.policy.max_remember.is_some_and(|max| choice > max) {
            return Some(WHY_POLICY);
        }
        if self.caps.keeps_ticket == Some(false) {
            return Some(WHY_NO_TICKET);
        }
        if self.remote && choice.length() > REMOTE_CAP {
            return Some(WHY_REMOTE);
        }
        if self.over_the_shoulder {
            return Some(WHY_OVER_THE_SHOULDER);
        }
        if self.leader_failed {
            return Some(WHY_NO_LEADER);
        }
        if !self.session {
            return Some(WHY_NO_SESSION);
        }
        None
    }

    /// Who a grant covers, in the helper line's words.
    pub(crate) fn scope(&self) -> &'static str {
        if self.caps.global == Some(true) {
            "all of your processes on this computer"
        } else {
            "this clud session"
        }
    }

    /// The picker for lokr's `open`, or `None` when it is hidden. `until`
    /// renders a grant's end for the helper line.
    pub(crate) fn picker(&self, until: impl Fn(Duration) -> String) -> Option<Vec<DurationOption>> {
        if self.picker_hidden() {
            return None;
        }
        Some(
            Choice::ALL
                .into_iter()
                .map(|choice| {
                    let why = self.why_disabled(choice);
                    DurationOption {
                        id: choice.id().into(),
                        label: choice.label().into(),
                        enabled: why.is_none(),
                        why_disabled: why.map(str::to_owned),
                        detail: Some(self.detail(choice, &until)),
                    }
                })
                .collect(),
        )
    }

    fn detail(&self, choice: Choice, until: &impl Fn(Duration) -> String) -> String {
        if choice == Choice::Once {
            return "Only this command.".into();
        }
        let length = choice.length().min(self.cap());
        let end = if self.policy.sudo_policy_only {
            format!("For at most {}", until(length))
        } else if choice == Choice::Session {
            format!("Until the session exits (up to {})", until(length))
        } else {
            format!("Until {}", until(length))
        };
        format!(
            "{end}, {} can run any command as administrator without asking again. Revoke with: clud sudo --forget",
            self.scope()
        )
    }

    /// The grant `choice` yields, after the caps: `None` for once.
    pub(crate) fn grant_length(&self, choice: Choice) -> Option<Duration> {
        if choice == Choice::Once || self.why_disabled(choice).is_some() {
            return None;
        }
        Some(choice.length().min(self.cap())).filter(|length| !length.is_zero())
    }
}

/// `18:42 today` / `09:15 tomorrow` for a grant `length` from now, from the
/// local clock; a plain duration where the host cannot say.
pub(crate) fn until_label(length: Duration) -> String {
    let now = std::time::SystemTime::now();
    match (host::local_clock(now), host::local_clock(now + length)) {
        (Some((day, _, _)), Some((end_day, hour, minute))) => {
            let when = match end_day.saturating_sub(day) {
                0 => "today",
                1 => "tomorrow",
                _ => "later",
            };
            format!("{hour:02}:{minute:02} {when}")
        }
        _ => format!("{} minutes from now", length.as_secs() / 60),
    }
}

/// Seconds as `2h 05m` for `--status`.
pub(crate) fn remaining_label(secs: u64) -> String {
    let (hours, minutes) = (secs / 3600, (secs % 3600) / 60);
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {:02}s", secs % 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            session: true,
            ..Facts::default()
        }
    }

    #[test]
    fn choices_round_trip_and_default_to_once() {
        for choice in Choice::ALL {
            assert_eq!(Choice::from_id(Some(choice.id())), choice);
        }
        assert_eq!(Choice::from_id(None), Choice::Once);
        assert_eq!(Choice::from_id(Some("1h")), Choice::Session);
        assert_eq!(Choice::from_id(Some("forever")), Choice::Once);
        assert_eq!(Choice::Day.length(), LOCAL_CAP);
        assert!(Choice::Once.length().is_zero());
    }

    #[test]
    fn picker_offers_four_options_with_once_first_and_enabled() {
        let picker = facts().picker(|_| "18:42 today".into()).unwrap();
        let ids: Vec<_> = picker.iter().map(|option| option.id.as_str()).collect();
        assert_eq!(ids, ["once", "session", "8h", "24h"]);
        assert!(picker.iter().all(|option| option.enabled));
        assert_eq!(picker[0].detail.as_deref(), Some("Only this command."));
        let session = picker[1].detail.as_deref().unwrap();
        assert!(
            session.starts_with(
                "Until the session exits (up to 18:42 today), this clud session can run"
            ),
            "{session}"
        );
        assert!(
            session.ends_with("Revoke with: clud sudo --forget"),
            "{session}"
        );
    }

    #[test]
    fn zero_remember_hides_the_picker_and_a_positive_one_caps_grants() {
        let hidden = Facts {
            user_cap: Some(Duration::ZERO),
            ..facts()
        };
        assert!(hidden.picker(|_| String::new()).is_none());
        assert_eq!(hidden.grant_length(Choice::Session), None);
        let short = Facts {
            user_cap: Some(Duration::from_secs(5)),
            ..facts()
        };
        assert_eq!(
            short.grant_length(Choice::Day),
            Some(Duration::from_secs(5))
        );
        assert_eq!(short.grant_length(Choice::Once), None);
    }

    #[test]
    fn policy_cap_disables_longer_options_with_the_policy_reason() {
        let capped = Facts {
            policy: parse_policy("[sudo]\nmax_remember = \"session\"\n").unwrap(),
            ..facts()
        };
        let picker = capped.picker(|_| String::new()).unwrap();
        let enabled: Vec<_> = picker.iter().map(|option| option.enabled).collect();
        assert_eq!(enabled, [true, true, false, false]);
        assert_eq!(picker[2].why_disabled.as_deref(), Some(WHY_POLICY));
        assert_eq!(capped.grant_length(Choice::Day), None);
        assert_eq!(
            capped.grant_length(Choice::Session),
            Some(Choice::Session.length())
        );
        // Legacy "1h" in existing policy files maps to Session while preserving its 1-hour ceiling.
        let legacy = Facts {
            policy: parse_policy("[sudo]\nmax_remember = \"1h\"\n").unwrap(),
            ..facts()
        };
        assert_eq!(legacy.policy.max_remember, Some(Choice::Session));
        assert_eq!(
            legacy.grant_length(Choice::Session),
            Some(Duration::from_secs(3600))
        );
        assert_eq!(legacy.grant_length(Choice::EightHours), None);
    }

    #[test]
    fn policy_file_parsing() {
        assert_eq!(parse_policy("").unwrap(), Policy::default());
        assert_eq!(parse_policy("[other]\nx = 1\n").unwrap(), Policy::default());
        let policy =
            parse_policy("[sudo]\nmax_remember = \"8h\"\nremember = \"sudo-policy\"\n").unwrap();
        assert_eq!(policy.max_remember, Some(Choice::EightHours));
        assert!(policy.sudo_policy_only);
        assert!(parse_policy("[sudo]\nmax_remember = \"2h\"\n").is_err());
        assert!(parse_policy("[sudo]\nmax_remember = 1\n").is_err());
        assert!(parse_policy("[sudo]\nremember = \"always\"\n").is_err());
        assert!(parse_policy("not toml [").is_err());
    }

    #[test]
    fn untrusted_or_broken_policy_files() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = dir.path().join("policy.toml");
        assert_eq!(load_policy_from(&path, true), Policy::default());
        std::fs::write(&path, "[sudo]\nmax_remember = \"once\"\n").unwrap();
        // A user-writable file must not be able to cap or uncap anything.
        assert_eq!(load_policy_from(&path, false), Policy::default());
        assert_eq!(
            load_policy_from(&path, true).max_remember,
            Some(Choice::Once)
        );
        std::fs::write(&path, "[sudo]\nmax_remember = \"forever\"\n").unwrap();
        assert_eq!(
            load_policy_from(&path, true).max_remember,
            Some(Choice::Once)
        );
    }

    #[test]
    fn no_ticket_capability_disables_every_duration_after_the_first_prompt() {
        let learned = Facts {
            caps: Capabilities {
                keeps_ticket: Some(false),
                global: None,
            },
            ..facts()
        };
        let picker = learned.picker(|_| String::new()).unwrap();
        assert!(picker[0].enabled);
        for option in &picker[1..] {
            assert!(!option.enabled);
            assert_eq!(option.why_disabled.as_deref(), Some(WHY_NO_TICKET));
        }
        // The first prompt knows nothing yet and offers everything.
        assert!(facts().picker(|_| String::new()).unwrap()[3].enabled);
    }

    #[test]
    fn global_ticket_widens_the_scope_wording() {
        let global = Facts {
            caps: Capabilities {
                keeps_ticket: Some(true),
                global: Some(true),
            },
            ..facts()
        };
        let detail = global.picker(|_| "x".into()).unwrap()[1]
            .detail
            .clone()
            .unwrap();
        assert!(
            detail.contains("all of your processes on this computer"),
            "{detail}"
        );
        assert!(!detail.contains("this clud session"), "{detail}");
    }

    #[test]
    fn remote_requests_keep_the_four_hour_cap() {
        let remote = Facts {
            remote: true,
            ..facts()
        };
        let picker = remote.picker(|_| String::new()).unwrap();
        assert!(picker[1].enabled);
        assert_eq!(picker[2].why_disabled.as_deref(), Some(WHY_REMOTE));
        assert_eq!(picker[3].why_disabled.as_deref(), Some(WHY_REMOTE));
        assert!(remote.cap() <= REMOTE_CAP);
    }

    #[test]
    fn outside_a_session_only_once_is_offered() {
        let lone = Facts::default();
        let picker = lone.picker(|_| String::new()).unwrap();
        assert!(picker[0].enabled);
        assert!(picker[1..]
            .iter()
            .all(|option| option.why_disabled.as_deref() == Some(WHY_NO_SESSION)));
    }

    /// #3705: a session whose leader failed is not "outside a clud session".
    #[test]
    fn a_failed_leader_is_not_reported_as_a_missing_session() {
        let failed = Facts {
            leader_failed: true,
            ..Facts::default()
        };
        assert_eq!(failed.why_disabled(Choice::Once), None);
        assert_eq!(failed.why_disabled(Choice::Session), Some(WHY_NO_LEADER));
        assert_eq!(failed.grant_length(Choice::Session), None);
    }

    #[test]
    fn remaining_time_is_human_readable() {
        assert_eq!(remaining_label(7500), "2h 05m");
        assert_eq!(remaining_label(125), "2m 05s");
        assert_eq!(remaining_label(9), "9s");
    }
}
