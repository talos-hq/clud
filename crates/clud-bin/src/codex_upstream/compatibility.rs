//! The verified subscription wire identity and its refresh budget.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::server_settings::{self, CodexCompatibility};
use crate::sync::{Deadline, Mutex};

const REFRESH_COOLDOWN: Duration = Duration::from_secs(60);
const VERSION_LOCK_BUDGET: Duration = Duration::from_millis(50);

#[derive(Clone, Copy)]
pub(super) enum Lookup {
    Current,
    Refresh,
}

struct Compatibility {
    initial_version: String,
    version: Mutex<String>,
    last_refresh: Mutex<Option<Instant>>,
}

impl Compatibility {
    fn new(version: String) -> Self {
        Self {
            initial_version: version.clone(),
            version: Mutex::new(version),
            last_refresh: Mutex::new(None),
        }
    }

    fn resolve(&self, lookup: Lookup, fetch: impl FnOnce() -> Option<String>) -> String {
        if matches!(lookup, Lookup::Refresh) {
            self.refresh_if_due(fetch);
        }
        self.version
            .lock_for(Deadline::after(VERSION_LOCK_BUDGET), VERSION_LOCK_BUDGET)
            .map_or_else(|_| self.initial_version.clone(), |version| version.clone())
    }

    fn refresh_if_due(&self, fetch: impl FnOnce() -> Option<String>) {
        // Keep recovery requests coalesced while ordinary lookups can continue
        // reading the last verified version during the bounded request.
        let budget = server_settings::REFRESH_SECTION_TIMEOUT + VERSION_LOCK_BUDGET;
        let Ok(mut last_refresh) = self.last_refresh.lock_for(Deadline::after(budget), budget)
        else {
            return;
        };
        if last_refresh.is_some_and(|at| at.elapsed() < REFRESH_COOLDOWN) {
            return;
        }
        *last_refresh = Some(Instant::now());
        if let Some(version) = fetch() {
            if let Ok(mut current) = self
                .version
                .lock_for(Deadline::after(VERSION_LOCK_BUDGET), VERSION_LOCK_BUDGET)
            {
                *current = version;
            }
        }
    }
}

pub(super) fn subscription_client_version(lookup: Lookup) -> String {
    static STATE: OnceLock<Compatibility> = OnceLock::new();
    let state = STATE.get_or_init(|| {
        Compatibility::new(
            server_settings::snapshot()
                .section::<CodexCompatibility>()
                .client_version,
        )
    });
    state.resolve(lookup, || {
        server_settings::refresh_section::<CodexCompatibility>().map(|settings| {
            server_settings::trace(format_args!(
                "refreshed Codex subscription client version to {}",
                settings.client_version
            ));
            settings.client_version
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_replaces_current_identity_and_is_coalesced() {
        let state = Compatibility::new("0.164.0".to_string());
        assert_eq!(state.resolve(Lookup::Current, || unreachable!()), "0.164.0");
        assert_eq!(
            state.resolve(Lookup::Refresh, || Some("0.171.0".to_string())),
            "0.171.0"
        );
        assert_eq!(state.resolve(Lookup::Refresh, || unreachable!()), "0.171.0");
        assert_eq!(state.resolve(Lookup::Current, || unreachable!()), "0.171.0");
    }

    #[test]
    fn unsuccessful_refresh_keeps_the_last_verified_identity_and_cools_down() {
        let state = Compatibility::new("0.171.0".to_string());
        assert_eq!(state.resolve(Lookup::Refresh, || None), "0.171.0");
        assert_eq!(state.resolve(Lookup::Refresh, || unreachable!()), "0.171.0");
    }
}
