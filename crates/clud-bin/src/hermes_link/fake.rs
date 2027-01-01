//! A Hermes that behaves as v1.1.2 was recorded to (#3725): it listens with
//! the settings it last applied, applies them when a platform setting is set
//! or at its own next look, and never when a file is merely written.

use super::{Error, Host, Probe, Token};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What the gateway took from its files when it last applied them.
#[derive(Default, Clone)]
struct Live {
    enabled: bool,
    host: String,
    tokens: Vec<(String, String)>,
    tokens_set: bool,
    trusted: Vec<String>,
}

pub(crate) struct FakeHermes {
    pub dir: kernal_api::platform::fs::TemporaryDirectory,
    pub name: String,
    pub running: Cell<bool>,
    /// `hermes config set` tells the gateway (v1.1.2); older ones do not.
    pub applies_on_set: Cell<bool>,
    /// The gateway looks at its files by itself after this many pauses.
    pub looks_after: Cell<Option<u32>>,
    pub fail_on: RefCell<Option<String>>,
    pub yaml: RefCell<BTreeMap<String, String>>,
    pub yaml_trust: Vec<String>,
    /// Every command line, as a process list would show it.
    pub commands: RefCell<Vec<String>>,
    live: RefCell<Live>,
}

impl FakeHermes {
    pub fn new(name: &str, env: &str) -> Self {
        let fake = Self {
            dir: kernal_api::platform::fs::TemporaryDirectory::new().unwrap(),
            name: name.to_owned(),
            running: Cell::new(true),
            applies_on_set: Cell::new(true),
            looks_after: Cell::new(None),
            fail_on: RefCell::new(None),
            yaml: RefCell::default(),
            yaml_trust: Vec::new(),
            commands: RefCell::default(),
            live: RefCell::default(),
        };
        std::fs::write(fake.path(), env).unwrap();
        fake.apply();
        fake
    }

    pub fn path(&self) -> PathBuf {
        Path::join(self.dir.path(), "env-file")
    }

    pub fn settings(&self) -> String {
        std::fs::read_to_string(self.path()).unwrap()
    }

    /// Deliberately not the parser under test.
    pub fn value(&self, key: &str) -> String {
        let text = self.settings();
        let lines = text
            .lines()
            .map(|line| line.trim().trim_start_matches("export "));
        let raw = lines
            .filter_map(|line| line.strip_prefix(&format!("{key}=")))
            .next_back();
        let raw = raw
            .unwrap_or_default()
            .split(" #")
            .next()
            .unwrap_or_default();
        raw.trim().trim_matches(['"', '\'']).to_owned()
    }

    pub fn apply(&self) {
        let items = |key: &str| -> Vec<String> {
            let value = self.value(key);
            value
                .split(',')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let mut trusted = items("A2A_TRUSTED_PEERS");
        if trusted.is_empty() {
            trusted.clone_from(&self.yaml_trust);
        }
        *self.live.borrow_mut() = Live {
            enabled: !self.value("A2A_PORT").is_empty(),
            host: self.value("A2A_HOST"),
            tokens_set: !items("A2A_PEER_TOKENS").is_empty(),
            tokens: items("A2A_PEER_TOKENS")
                .iter()
                .filter_map(|pair| pair.split_once(':'))
                .map(|(name, token)| (name.to_owned(), token.to_owned()))
                .collect(),
            trusted,
        };
    }

    /// What a request with `token` gets, from here or from another machine.
    pub fn answer(&self, token: &str, remote: bool) -> Probe {
        let live = self.live.borrow();
        let loopback = live.tokens.is_empty() || matches!(&*live.host, "" | "127.0.0.1");
        if !self.running.get() || !live.enabled || (remote && loopback) {
            return Probe::NoAnswer;
        }
        if !live.tokens_set {
            return Probe::Status(200);
        }
        let Some((name, _)) = live.tokens.iter().find(|(_, known)| known == token) else {
            return Probe::Status(401);
        };
        let open = loopback && live.trusted.is_empty();
        Probe::Status(if open || live.trusted.contains(name) {
            200
        } else {
            403
        })
    }

    fn command(&self, line: String) -> Result<(), Error> {
        let fails = self
            .fail_on
            .borrow()
            .as_ref()
            .is_some_and(|part| line.contains(part));
        self.commands.borrow_mut().push(line);
        if fails {
            return Err(Error::Failed("Hermes refused a setting"));
        }
        Ok(())
    }
}

impl Host for FakeHermes {
    fn env_path(&self) -> Result<PathBuf, Error> {
        Ok(self.path())
    }

    fn yaml_trust(&self) -> Result<Vec<String>, Error> {
        Ok(self.yaml_trust.clone())
    }

    fn config_set(&self, key: &str, value: &str) -> Result<(), Error> {
        self.command(format!("config set {key} {value}"))?;
        if !key.starts_with("A2A_") {
            self.yaml
                .borrow_mut()
                .insert(key.to_owned(), value.to_owned());
            return Ok(());
        }
        // Like Hermes, rewrite the line plainly, losing quotes and comments.
        let text = self.settings();
        let is_key = |line: &&str| {
            line.trim_start_matches("export ")
                .starts_with(&format!("{key}="))
        };
        let mut lines: Vec<&str> = text.lines().filter(|line| !is_key(line)).collect();
        let line = format!("{key}={value}");
        lines.push(&line);
        std::fs::write(self.path(), lines.join("\n") + "\n").unwrap();
        if self.applies_on_set.get() {
            self.apply();
        }
        Ok(())
    }

    fn config_unset(&self, key: &str) -> Result<(), Error> {
        self.command(format!("config unset {key}"))?;
        self.yaml
            .borrow_mut()
            .retain(|known, _| !known.starts_with(key));
        Ok(())
    }

    fn probe(&self, _url: &str, token: &Token) -> Probe {
        self.answer(token.expose(), false)
    }

    fn card_name(&self, _url: &str) -> Option<String> {
        (self.running.get() && self.live.borrow().enabled).then(|| self.name.clone())
    }

    fn pause(&self, _time: Duration) {
        if let Some(left) = self.looks_after.get() {
            self.looks_after.set(left.checked_sub(1));
            if left == 0 {
                self.apply();
            }
        }
    }
}
