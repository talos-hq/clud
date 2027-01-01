//! The installed Hermes: its command line, and its gateway over HTTP.

use super::{Error, Host, Probe, Token};
use crate::http_client::{AgentBuilder, Error as HttpError};
use serde::Deserialize;
use std::path::PathBuf;
use std::time::Duration;

/// Hermes starts slowly, more so on a busy machine, and a setting it applies
/// to the gateway waits for that too.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(90);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const LIST_TASKS: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tasks/list","params":{}}"#;

/// The `hermes` on this user's PATH.
pub struct Installed {
    program: String,
}

impl Installed {
    pub fn find() -> Result<Self, Error> {
        let path = which::which("hermes").map_err(|_| Error::Missing)?;
        Ok(Self {
            program: path.to_string_lossy().into_owned(),
        })
    }

    #[cfg(test)]
    pub(super) fn at(program: &str) -> Self {
        Self {
            program: program.to_owned(),
        }
    }

    /// Standard output, or `None` when Hermes reports failure. Its messages
    /// are not passed on: they can quote settings.
    fn run(&self, args: &[&str]) -> Result<Option<String>, Error> {
        let argv = std::iter::once(&*self.program)
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect();
        let output = crate::subprocess::capture_separate(argv, COMMAND_TIMEOUT)
            .map_err(|_| Error::Missing)?;
        if output.error.is_some() {
            return Err(Error::Failed("the hermes command did not finish in time"));
        }
        Ok((output.exit == 0).then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
    }
}

#[derive(Deserialize)]
struct Card {
    name: String,
}

impl Host for Installed {
    fn env_path(&self) -> Result<PathBuf, Error> {
        let out = self.run(&["config", "env-path"])?.ok_or(Error::Missing)?;
        let path = out.lines().map(str::trim).rfind(|line| !line.is_empty());
        path.map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or(Error::Missing)
    }

    fn yaml_trust(&self) -> Result<Vec<String>, Error> {
        // Exit 1 is how Hermes says the key is not set.
        let Some(out) = self.run(&["config", "get", "a2a.trusted_peers", "--json"])? else {
            return Ok(Vec::new());
        };
        serde_json::from_str::<Vec<String>>(out.trim())
            .map_err(|_| Error::Unsupported("a2a.trusted_peers in Hermes' config is not a list"))
    }

    fn config_set(&self, key: &str, value: &str) -> Result<(), Error> {
        self.run(&["config", "set", key, value])?
            .map(drop)
            .ok_or(Error::Failed("Hermes refused a setting"))
    }

    fn config_unset(&self, key: &str) -> Result<(), Error> {
        // A key that is already gone is exit 1, and is what was asked for.
        self.run(&["config", "unset", key]).map(drop)
    }

    fn probe(&self, url: &str, token: &Token) -> Probe {
        let agent = AgentBuilder::new()
            .timeout(HTTP_TIMEOUT)
            .redirects(0)
            .build();
        let sent = agent
            .post(url)
            .set("Content-Type", "application/json")
            .set("Authorization", &format!("Bearer {}", token.expose()))
            .send_string(LIST_TASKS);
        match sent {
            Ok(response) => Probe::Status(response.status()),
            Err(HttpError::Status(code, _)) => Probe::Status(code),
            Err(HttpError::Transport(_)) => Probe::NoAnswer,
        }
    }

    fn card_name(&self, url: &str) -> Option<String> {
        let agent = AgentBuilder::new()
            .timeout(HTTP_TIMEOUT)
            .redirects(0)
            .build();
        let response = agent
            .get(&format!("{url}/.well-known/agent-card.json"))
            .call()
            .ok()?;
        response.into_json::<Card>().ok().map(|card| card.name)
    }

    fn pause(&self, time: Duration) {
        std::thread::sleep(time);
    }
}
