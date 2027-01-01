//! The local half of a Hermes A2A link: set up one peer, check it, undo it.
//!
//! Hermes' own command line is the boundary. It names the files
//! (`hermes config env-path`), so this module never guesses a profile or a
//! home, and it tells the running gateway to apply a change, which answers
//! once the change is live. Tokens go only into Hermes' `.env`; commands
//! carry a reference to them. See `docs/architecture/hermes-a2a.md`.

mod command;
mod env_file;
#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

pub use command::Installed;

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;
use zeroize::Zeroizing;

/// A gateway that did not apply a change when told looks at its files every
/// 30 s and announces nothing, so this is the one wait that has to look.
/// clud never restarts the gateway: without an installed service,
/// `hermes gateway restart` runs it in the foreground of the caller.
const APPLY_CHECKS: u32 = 20;
const APPLY_CHECK_EVERY: Duration = Duration::from_secs(2);

/// A bearer token. Never printed, even by `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(Zeroizing<String>);

impl Token {
    /// 256 random bits in characters that need no quoting anywhere.
    pub fn generate() -> Result<Self, Error> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let mut bytes = Zeroizing::new([0_u8; 32]);
        kernal_api::random::SecureRandom::fill(&mut *bytes)
            .map_err(|_| Error::Failed("no system randomness"))?;
        Ok(Self(Zeroizing::new(URL_SAFE_NO_PAD.encode(*bytes))))
    }

    /// A token another machine sent; refused unless it has that same shape.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
        if text.len() < 32 || text.len() > 128 || !text.bytes().all(plain) {
            return Err(Error::Failed("malformed token"));
        }
        Ok(Self(Zeroizing::new(text.to_owned())))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

/// Why setup stopped. Messages are fixed text, so no secret can ride in one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// No `hermes` command, or one that does not answer.
    Missing,
    /// A setting clud will not rewrite; the user has to.
    Unsupported(&'static str),
    Failed(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("Hermes is not installed, or its command does not work"),
            Self::Unsupported(what) | Self::Failed(what) => f.write_str(what),
        }
    }
}

impl std::error::Error for Error {}

/// What an authenticated, model-free request to a gateway got back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    NoAnswer,
    Status(u16),
}

/// One direction of a link, judged from both ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    GatewayDown,
    TokenNotLoaded,
    PeerNameNotTrusted,
    Unreachable,
    WrongMachine,
    TokenDiffersBetweenSides,
    Unknown,
}

/// What both ends saw of one direction. The caller alone cannot tell a token
/// the callee has not loaded from one that differs between the sides: both
/// are a 401. The callee asking its own gateway is what separates them.
#[derive(Debug, Clone, Copy)]
pub struct Evidence<'a> {
    /// The callee's probe of its own gateway with the token it was given.
    pub callee: Probe,
    /// The caller's probe of the callee.
    pub caller: Probe,
    /// The agent name the caller read from the callee's card.
    pub card: Option<&'a str>,
    /// The agent name the callee reads from its own card.
    pub expected: &'a str,
}

pub fn judge(evidence: &Evidence<'_>) -> Verdict {
    match (evidence.callee, evidence.caller) {
        (Probe::NoAnswer, _) => Verdict::GatewayDown,
        (Probe::Status(401), _) => Verdict::TokenNotLoaded,
        (Probe::Status(403), _) => Verdict::PeerNameNotTrusted,
        (Probe::Status(200), Probe::NoAnswer) => Verdict::Unreachable,
        (Probe::Status(200), _) if evidence.card != Some(evidence.expected) => {
            Verdict::WrongMachine
        }
        (Probe::Status(200), Probe::Status(200)) => Verdict::Ok,
        (Probe::Status(200), Probe::Status(401)) => Verdict::TokenDiffersBetweenSides,
        _ => Verdict::Unknown,
    }
}

/// Everything this module asks of the machine; the tests supply a fake.
pub trait Host {
    /// `hermes config env-path`.
    fn env_path(&self) -> Result<PathBuf, Error>;
    /// The names under `a2a.trusted_peers` in `config.yaml`.
    fn yaml_trust(&self) -> Result<Vec<String>, Error>;
    /// `hermes config set`. For a platform setting, Hermes also has the
    /// running gateway apply its files, and returns when that is done.
    fn config_set(&self, key: &str, value: &str) -> Result<(), Error>;
    fn config_unset(&self, key: &str) -> Result<(), Error>;
    /// An authenticated `tasks/list`, which needs no model.
    fn probe(&self, url: &str, token: &Token) -> Probe;
    /// The agent name on the card at `url`.
    fn card_name(&self, url: &str) -> Option<String>;
    fn pause(&self, time: Duration);
}

/// The other machine, as this one will call it and be called by it.
#[derive(Debug, Clone)]
pub struct Peer {
    name: String,
    pub url: String,
    /// What the peer presents to us.
    pub inbound: Token,
    /// What we present to the peer.
    pub outbound: Token,
}

impl Peer {
    pub fn new(host: &str, url: String, inbound: Token, outbound: Token) -> Self {
        Self {
            name: peer_name(host),
            url,
            inbound,
            outbound,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

/// A name safe in every place Hermes puts it: a list, a key and a prompt.
pub fn peer_name(host: &str) -> String {
    let short: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let short = short.trim_matches('-');
    format!("clud-{}", if short.is_empty() { "peer" } else { short })
}

/// This machine's Hermes.
pub struct Local<H> {
    host: H,
    env_path: PathBuf,
}

/// A peer that [`Local::add`] configured; hand it back to remove it.
#[derive(Debug, Clone)]
pub struct Added {
    name: String,
    undo: env_file::Undo,
}

impl<H: Host> Local<H> {
    pub fn open(host: H) -> Result<Self, Error> {
        let path = host.env_path()?;
        // Edit the file behind a symlink, not the link.
        let env_path = path.canonicalize().unwrap_or(path);
        Ok(Self { host, env_path })
    }

    pub fn host(&self) -> &H {
        &self.host
    }

    /// The port the gateway serves A2A on, or will once a peer is added.
    pub fn port(&self) -> Result<u16, Error> {
        Ok(env_file::Listener::read(&self.read()?).port)
    }

    /// The name on our own card: what the peer must find at our address.
    pub fn agent_name(&self) -> Result<Option<String>, Error> {
        Ok(self.host.card_name(&self.local_url()?))
    }

    /// Ask our own gateway whether it accepts `token`.
    pub fn self_probe(&self, token: &Token) -> Result<Probe, Error> {
        Ok(self.host.probe(&self.local_url()?, token))
    }

    /// Configure both directions for `peer` and have the gateway apply it.
    /// On failure nothing of the peer is left behind.
    pub fn add(&self, peer: &Peer) -> Result<Added, Error> {
        let before = self.read()?;
        let running = self.self_probe(&peer.inbound)? != Probe::NoAnswer;
        let (text, undo) = env_file::add_peer(
            &before,
            &peer.name,
            &peer.inbound,
            &peer.outbound,
            &self.host.yaml_trust()?,
        )?;
        let added = Added {
            name: peer.name.clone(),
            undo,
        };
        let done = self.write(&text).and_then(|()| {
            self.add_outbound(peer)?;
            self.apply(&text)?;
            self.await_loaded(&peer.inbound, running)
        });
        if let Err(error) = done {
            let _ = self.remove(&added);
            return Err(error);
        }
        Ok(added)
    }

    /// Remove what [`Self::add`] added and nothing else, even if the files
    /// changed in between.
    pub fn remove(&self, added: &Added) -> Result<(), Error> {
        let text = env_file::remove_peer(&self.read()?, &added.name, &added.undo)?;
        self.write(&text)?;
        let unset = self.host.config_unset(&agent_key(&added.name));
        self.apply(&text)?;
        let without_port = env_file::remove_port(&text, &added.undo);
        if without_port != text {
            self.write(&without_port)?;
        }
        unset
    }

    fn add_outbound(&self, peer: &Peer) -> Result<(), Error> {
        let key = agent_key(&peer.name);
        let token = format!("${{{}}}", env_file::token_variable(&peer.name));
        self.host.config_set(&format!("{key}.url"), &peer.url)?;
        self.host
            .config_set(&format!("{key}.auth.type"), "bearer")?;
        self.host.config_set(&format!("{key}.auth.token"), &token)
    }

    /// Have the running gateway read its files. Setting the port to the value
    /// it has changes nothing and holds no secret, and Hermes then applies
    /// the whole file. `config unset` does not do that.
    fn apply(&self, text: &str) -> Result<(), Error> {
        let port = env_file::Listener::read(text).port;
        self.host.config_set(env_file::PORT, &port.to_string())?;
        // Hermes may have rewritten the line; keep the user's quotes and comment.
        if *self.read()? == *text {
            Ok(())
        } else {
            self.write(text)
        }
    }

    /// Give a gateway that was running until its next look to accept `token`.
    /// One that still does not is for [`judge`] to report.
    fn await_loaded(&self, token: &Token, was_running: bool) -> Result<(), Error> {
        for _ in 0..if was_running { APPLY_CHECKS } else { 0 } {
            if self.self_probe(token)? == Probe::Status(200) {
                break;
            }
            self.host.pause(APPLY_CHECK_EVERY);
        }
        Ok(())
    }

    fn local_url(&self) -> Result<String, Error> {
        Ok(env_file::Listener::read(&self.read()?).local_url())
    }

    fn read(&self) -> Result<Zeroizing<String>, Error> {
        match std::fs::read_to_string(&self.env_path) {
            Ok(text) => Ok(Zeroizing::new(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Zeroizing::default()),
            Err(_) => Err(Error::Failed("cannot read Hermes' .env file")),
        }
    }

    fn write(&self, text: &str) -> Result<(), Error> {
        crate::fs_private::write_private_atomic(&self.env_path, text.as_bytes())
            .map_err(|_| Error::Failed("cannot write Hermes' .env file"))
    }
}

fn agent_key(name: &str) -> String {
    format!("a2a_agents.{name}")
}
