//! Adding one A2A peer to Hermes' `.env` text, and taking exactly it out again.
//!
//! Hermes keeps inbound A2A settings as environment lines. These edits touch
//! only the lines they need and keep every other byte: comments, order,
//! quotes, line endings and other peers.

use super::{Error, Token};

pub(super) const PORT: &str = "A2A_PORT";
const HOST: &str = "A2A_HOST";
const PEER_TOKENS: &str = "A2A_PEER_TOKENS";
const BEARER: &str = "A2A_BEARER_TOKEN";
const TRUSTED: &str = "A2A_TRUSTED_PEERS";
pub(super) const DEFAULT_PORT: u16 = 9900;
const ANY_ADDRESS: &str = "0.0.0.0";

/// The inbound settings that decide where and how Hermes listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Listener {
    pub host: String,
    pub port: u16,
}

impl Listener {
    pub fn read(text: &str) -> Self {
        Self {
            host: get(text, HOST)
                .filter(|host| !host.is_empty())
                .unwrap_or_else(|| "127.0.0.1".into()),
            port: get(text, PORT)
                .and_then(|port| port.parse().ok())
                .unwrap_or(DEFAULT_PORT),
        }
    }

    fn is_loopback(&self) -> bool {
        matches!(&*self.host, "127.0.0.1" | "localhost" | "::1")
    }

    /// Where this machine reaches its own gateway.
    pub fn local_url(&self) -> String {
        let host = match &*self.host {
            ANY_ADDRESS | "::" | "localhost" => "127.0.0.1",
            host => host.trim_matches(['[', ']']),
        };
        if host.contains(':') {
            format!("http://[{host}]:{}", self.port)
        } else {
            format!("http://{host}:{}", self.port)
        }
    }
}

/// What [`add_peer`] changed beyond the peer's own entries.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Undo {
    added_port: bool,
    /// The loopback host replaced by [`ANY_ADDRESS`]; `Some(None)` if unset.
    replaced_host: Option<Option<String>>,
    /// The trust list this created, without the peer.
    created_trust: Option<Vec<String>>,
}

/// Names the peer's outbound token in `.env`; `config.yaml` refers to it, so
/// the token itself is never a command argument.
pub(super) fn token_variable(peer: &str) -> String {
    let name: String = peer
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("A2A_TOKEN_{name}")
}

/// Accept `inbound` from `peer`, hold `outbound` for calling it, and listen
/// where the peer can reach. `yaml_trust` is the list in `config.yaml`, which
/// Hermes ignores once `.env` has one.
pub(super) fn add_peer(
    text: &str,
    peer: &str,
    inbound: &Token,
    outbound: &Token,
    yaml_trust: &[String],
) -> Result<(String, Undo), Error> {
    let listener = Listener::read(text);
    let mut undo = Undo::default();
    let mut tokens = list(text, PEER_TOKENS);
    let others: Vec<String> = tokens
        .iter()
        .filter_map(|entry| {
            entry
                .split_once(':')
                .map(|(name, _)| name.trim().to_owned())
        })
        .filter(|name| name != peer)
        .collect();
    tokens.retain(|entry| !names(entry, peer));
    tokens.push(format!("{peer}:{}", inbound.expose()));
    let mut trusted = list(text, TRUSTED);
    if trusted.is_empty() {
        trusted = if !yaml_trust.is_empty() {
            yaml_trust.to_vec()
        } else if listener.is_loopback() {
            // Without a list, a loopback listener trusts every token holder.
            // A list must name them, or adding this peer would lock them out.
            let shared = get(text, BEARER).is_some_and(|token| !token.is_empty());
            others
                .into_iter()
                .chain(shared.then(|| "ip:127.0.0.1".to_owned()))
                .collect()
        } else {
            Vec::new()
        };
        undo.created_trust = Some(trusted.clone());
    }
    trusted.retain(|name| name != peer);
    trusted.push(peer.to_owned());

    let mut out = text.to_owned();
    if get(text, PORT).is_none_or(|port| port.is_empty()) {
        // Hermes serves A2A only when a port is set.
        undo.added_port = true;
        out = set(&out, PORT, &listener.port.to_string())?;
    }
    if listener.is_loopback() {
        undo.replaced_host = Some(get(text, HOST));
        out = set(&out, HOST, ANY_ADDRESS)?;
    }
    out = set(&out, PEER_TOKENS, &tokens.join(","))?;
    out = set(&out, TRUSTED, &trusted.join(","))?;
    out = set(&out, &token_variable(peer), outbound.expose())?;
    Ok((out, undo))
}

/// Take `peer` out of the current text, which may have changed since. The
/// port stays, see [`remove_port`].
pub(super) fn remove_peer(text: &str, peer: &str, undo: &Undo) -> Result<String, Error> {
    let mut out = unset(text, &token_variable(peer));
    let mut tokens = list(&out, PEER_TOKENS);
    tokens.retain(|entry| !names(entry, peer));
    out = set_list(&out, PEER_TOKENS, &tokens)?;
    let mut trusted = list(&out, TRUSTED);
    trusted.retain(|name| name != peer);
    if undo.created_trust.as_ref() == Some(&trusted) {
        trusted.clear();
    }
    out = set_list(&out, TRUSTED, &trusted)?;
    if let Some(before) = &undo.replaced_host {
        if get(&out, HOST).as_deref() == Some(ANY_ADDRESS) {
            out = match before {
                Some(host) => set(&out, HOST, host)?,
                None => unset(&out, HOST),
            };
        }
    }
    Ok(out)
}

/// Drop a port [`add_peer`] added. Separate, because the gateway has to be
/// told to forget the token while A2A still has its port.
pub(super) fn remove_port(text: &str, undo: &Undo) -> String {
    if undo.added_port {
        unset(text, PORT)
    } else {
        text.to_owned()
    }
}

fn names(entry: &str, peer: &str) -> bool {
    entry
        .split_once(':')
        .is_some_and(|(name, _)| name.trim() == peer)
}

fn list(text: &str, key: &str) -> Vec<String> {
    get(text, key)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn set_list(text: &str, key: &str, items: &[String]) -> Result<String, Error> {
    if items.is_empty() {
        Ok(unset(text, key))
    } else {
        set(text, key, &items.join(","))
    }
}

/// One assignment line: the text before its value, the value, its quote.
struct Assignment<'a> {
    head: &'a str,
    value: &'a str,
    quote: &'a str,
    tail: &'a str,
}

fn assignment<'a>(line: &'a str, key: &str) -> Option<Assignment<'a>> {
    let trimmed = line.trim_start();
    let body = trimmed
        .strip_prefix("export ")
        .unwrap_or(trimmed)
        .trim_start();
    let after = body.strip_prefix(key)?.trim_start().strip_prefix('=')?;
    let raw = after.trim_start_matches([' ', '\t']);
    let head = &line[..line.len() - raw.len()];
    for quote in ["\"", "'"] {
        if let Some((value, tail)) = raw.strip_prefix(quote).and_then(|r| r.split_once(quote)) {
            return Some(Assignment {
                head,
                value,
                quote,
                tail,
            });
        }
    }
    let end = raw
        .find(" #")
        .unwrap_or(raw.trim_end_matches(['\r', '\n']).len());
    let value = raw[..end].trim_end();
    Some(Assignment {
        head,
        value,
        quote: "",
        tail: &raw[value.len()..],
    })
}

/// The value in effect: the last assignment wins, as in python-dotenv.
fn get(text: &str, key: &str) -> Option<String> {
    text.split_inclusive('\n')
        .filter_map(|line| assignment(line, key))
        .next_back()
        .map(|found| found.value.to_owned())
}

fn set(text: &str, key: &str, value: &str) -> Result<String, Error> {
    // Anything that could end the line, the quote or the value early.
    if value.contains(['\n', '\r', '"', '\'', '#', '\\', '$', ' ']) {
        return Err(Error::Unsupported(
            "an existing A2A setting has characters clud cannot rewrite",
        ));
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let last = lines
        .iter()
        .rposition(|line| assignment(line, key).is_some());
    let Some(last) = last else {
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let gap = if text.is_empty() || text.ends_with('\n') {
            ""
        } else {
            eol
        };
        return Ok(format!("{text}{gap}{key}={value}{eol}"));
    };
    Ok(lines
        .iter()
        .enumerate()
        .map(|(index, line)| match assignment(line, key) {
            Some(Assignment {
                head, quote, tail, ..
            }) if index == last => {
                format!("{head}{quote}{value}{quote}{tail}")
            }
            _ => (*line).to_owned(),
        })
        .collect())
}

fn unset(text: &str, key: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| assignment(line, key).is_none())
        .collect()
}
