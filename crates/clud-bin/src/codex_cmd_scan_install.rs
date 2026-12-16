//! Issue #1972: install `clud-cmd-scan` as a global Codex `PreToolUse` hook.
//!
//! clud-launched Codex sessions already get the scanner through `-c
//! hooks.PreToolUse=...` (`command::builder`). A bare `codex` started in any
//! other repo did not, so its shell calls ran unguarded. On every Codex
//! global launch setup this pass makes sure `~/.codex/hooks.json` carries
//!
//! ```json
//! {"matcher": "*", "hooks": [{"type": "command", "command": "clud-cmd-scan"}]}
//! ```
//!
//! and that `~/.codex/config.toml` trusts that exact handler under
//! `[hooks.state."<hooks.json>:pre_tool_use:G:H"]`, which Codex requires
//! before it runs a hook from a file.
//!
//! Safety rules mirror `codex_hook_normalize` and share its lock
//! (`~/.clud/settings.lock`): a missing file is created; every other hook and
//! unknown field is preserved; an existing `clud-cmd-scan` handler (any
//! matcher) counts as installed and is never duplicated; malformed JSON or
//! TOML, or an unexpected shape, is logged and left untouched; an existing
//! trust entry is never overwritten; nothing is rewritten when nothing
//! changed. Opt out with `"hooks": {"codex_global_cmd_scan": false}` in
//! `~/.clud/settings.json`.

use std::io::{self, Write};
use std::path::Path;

use serde_json::{json, Map, Value};
use toml_edit::{value, DocumentMut, Item, Table};

use crate::codex_hook_normalize::{acquire_lock, LOCK_FILE_NAME, SETTINGS_FILE_NAME};

/// The scanner's multicall name, as installed on PATH.
pub const SCAN_COMMAND: &str = "clud-cmd-scan";
/// `hooks.<key>` in `~/.clud/settings.json`; `false` disables this pass.
pub const OPT_OUT_KEY: &str = "codex_global_cmd_scan";
/// Codex's default handler timeout, part of the trust hash.
const DEFAULT_TIMEOUT: u64 = 600;
const GREEN: &str = "\x1b[32m";
const RESET: &str = "\x1b[0m";

/// What one pass changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InstallOutcome {
    pub hooks_written: bool,
    pub trust_written: bool,
    pub opted_out: bool,
}

/// Codex's trust hash for one command handler: sha256 of the canonical JSON
/// of the handler's normalized group.
pub fn codex_hook_trust_hash(matcher: &str, command: &str, timeout: u64) -> String {
    use kernal_api::hash::Sha256Hasher as Sha256;
    let value = json!({
        "event_name": "pre_tool_use",
        "hooks": [{"async": false, "command": command, "timeout": timeout, "type": "command"}],
        "matcher": matcher,
    });
    format!("sha256:{:x}", Sha256::digest(value.to_string().as_bytes()))
}

/// Codex's trust hash for an arbitrary normalized hook group in `hooks.json`
/// (preserving multi-handler groups, `async`, `command`, `timeout`, `type`,
/// and `matcher`).
pub fn codex_hook_group_trust_hash(event_name: &str, group: &Value) -> Option<String> {
    use kernal_api::hash::Sha256Hasher as Sha256;
    let handlers = group.get("hooks")?.as_array()?;
    let mut normalized = Vec::with_capacity(handlers.len());
    for handler in handlers {
        let mut obj = Map::new();
        obj.insert(
            "async".into(),
            Value::Bool(
                handler
                    .get("async")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
        );
        if let Some(command) = handler.get("command").and_then(Value::as_str) {
            obj.insert("command".into(), Value::String(command.to_string()));
        }
        obj.insert(
            "timeout".into(),
            Value::from(
                handler
                    .get("timeout")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_TIMEOUT),
            ),
        );
        if let Some(kind) = handler.get("type").and_then(Value::as_str) {
            obj.insert("type".into(), Value::String(kind.to_string()));
        }
        normalized.push(Value::Object(obj));
    }
    let matcher = group.get("matcher").and_then(Value::as_str).unwrap_or("*");
    let value = json!({
        "event_name": event_name,
        "hooks": normalized,
        "matcher": matcher,
    });
    Some(format!(
        "sha256:{:x}",
        Sha256::digest(value.to_string().as_bytes())
    ))
}

/// Convert a Codex `hooks.json` event key (e.g. `PreToolUse`, `PostToolUse`,
/// `UserPromptSubmit`, `Stop`) into the snake_case event name used in
/// `config.toml`'s `[hooks.state]` keys and trust hashes.
fn codex_event_snake_case(event_key: &str) -> String {
    let mut out = String::with_capacity(event_key.len() + 4);
    for (idx, ch) in event_key.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if idx > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Update any existing `[hooks.state."..."] trusted_hash` entries in
/// `codex_dir/config.toml` whose stored hash matched `before_doc` across all
/// hook events (`PreToolUse`, `PostToolUse`, `SessionStart`, `UserPromptSubmit`,
/// `Stop`, etc.) so mutating `hooks.json` never silently untrusts an
/// already-trusted hook. Custom/unmatched hashes are left untouched.
pub fn sync_hooks_trust_in_config(
    codex_dir: &Path,
    hooks_path: &Path,
    before_doc: &Value,
    after_doc: &Value,
) -> io::Result<bool> {
    let config_path = codex_dir.join("config.toml");
    let text = match std::fs::read_to_string(&config_path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let Ok(mut doc) = text.parse::<DocumentMut>() else {
        return Ok(false);
    };
    let Some(state) = doc
        .get_mut("hooks")
        .and_then(Item::as_table_mut)
        .and_then(|hooks| hooks.get_mut("state"))
        .and_then(Item::as_table_mut)
    else {
        return Ok(false);
    };

    let Some(before_events) = before_doc.get("hooks").and_then(Value::as_object) else {
        return Ok(false);
    };
    let Some(after_events) = after_doc.get("hooks").and_then(Value::as_object) else {
        return Ok(false);
    };

    let mut updated = false;
    for (event_key, before_val) in before_events {
        let Some(before_groups) = before_val.as_array() else {
            continue;
        };
        let Some(after_groups) = after_events.get(event_key).and_then(Value::as_array) else {
            continue;
        };
        let event_name = codex_event_snake_case(event_key);
        for (group_idx, (before_group, after_group)) in
            before_groups.iter().zip(after_groups.iter()).enumerate()
        {
            let (Some(old_hash), Some(new_hash)) = (
                codex_hook_group_trust_hash(&event_name, before_group),
                codex_hook_group_trust_hash(&event_name, after_group),
            ) else {
                continue;
            };
            if old_hash == new_hash {
                continue;
            }
            let handler_count = after_group
                .get("hooks")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            for handler_idx in 0..handler_count {
                let key = format!(
                    "{}:{event_name}:{group_idx}:{handler_idx}",
                    hooks_path.to_string_lossy()
                );
                if let Some(entry) = state.get_mut(&key).and_then(Item::as_table_mut) {
                    if entry.get("trusted_hash").and_then(Item::as_str) == Some(old_hash.as_str()) {
                        entry["trusted_hash"] = value(new_hash.clone());
                        updated = true;
                    }
                }
            }
        }
    }
    if updated {
        std::fs::write(&config_path, doc.to_string())?;
    }
    Ok(updated)
}

/// Return `true` when `codex_dir/hooks.json` has an active catch-all `*`
/// `clud-cmd-scan` `PreToolUse` handler whose group hash is trusted in
/// `codex_dir/config.toml` and the user has not opted out of global install.
///
/// Used by `command::builder` (#3274) to skip injecting a duplicate
/// `-c hooks.PreToolUse` session override while preserving the `-c` fallback
/// whenever global config is opted out, absent, or untrusted.
pub fn has_active_trusted_global_cmd_scan_at(clud_dir: &Path, codex_dir: &Path) -> bool {
    let settings_path = clud_dir.join(SETTINGS_FILE_NAME);
    if opted_out(&settings_path) {
        return false;
    }
    let hooks_path = codex_dir.join("hooks.json");
    let Ok(hooks_text) = std::fs::read_to_string(&hooks_path) else {
        return false;
    };
    let Ok(hooks_doc) = serde_json::from_str::<Value>(&hooks_text) else {
        return false;
    };
    let Some(groups) = hooks_doc
        .get("hooks")
        .and_then(|h| h.get("PreToolUse"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    let config_path = codex_dir.join("config.toml");
    let Ok(config_text) = std::fs::read_to_string(&config_path) else {
        return false;
    };
    let Ok(config_doc) = config_text.parse::<DocumentMut>() else {
        return false;
    };
    let Some(state) = config_doc
        .get("hooks")
        .and_then(Item::as_table)
        .and_then(|hooks| hooks.get("state"))
        .and_then(Item::as_table)
    else {
        return false;
    };
    for (group_idx, group) in groups.iter().enumerate() {
        let matcher = group.get("matcher").and_then(Value::as_str).unwrap_or("");
        if matcher != "*" {
            continue;
        }
        let Some(expected_hash) = codex_hook_group_trust_hash("pre_tool_use", group) else {
            continue;
        };
        let Some(handlers) = group.get("hooks").and_then(Value::as_array) else {
            continue;
        };
        for (handler_idx, handler) in handlers.iter().enumerate() {
            let is_scan = handler
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                == Some(SCAN_COMMAND);
            if !is_scan {
                continue;
            }
            let key = format!(
                "{}:pre_tool_use:{group_idx}:{handler_idx}",
                hooks_path.to_string_lossy()
            );
            let trusted = state
                .get(&key)
                .and_then(Item::as_table)
                .and_then(|entry| entry.get("trusted_hash"))
                .and_then(Item::as_str);
            if trusted == Some(expected_hash.as_str()) {
                return true;
            }
        }
    }
    false
}

/// Process-level wrapper around [`has_active_trusted_global_cmd_scan_at`].
pub fn has_active_trusted_global_cmd_scan() -> bool {
    let Some(home) = crate::home::user_home() else {
        return false;
    };
    let clud_dir = home.join(".clud");
    let codex_dir = crate::home::codex_home_dir(&home);
    has_active_trusted_global_cmd_scan_at(&clud_dir, &codex_dir)
}

/// Run one pass with explicit paths (`codex_dir` holds `hooks.json` and
/// `config.toml`). Never fails the launch for a malformed user file.
pub fn run_at<W: Write + ?Sized>(
    clud_dir: &Path,
    codex_dir: &Path,
    out: &mut W,
    verbose: bool,
) -> io::Result<InstallOutcome> {
    std::fs::create_dir_all(clud_dir)?;
    let settings_path = clud_dir.join(SETTINGS_FILE_NAME);
    if !settings_path.exists() {
        std::fs::write(&settings_path, "{}\n")?;
    }
    let _lock = acquire_lock(&clud_dir.join(LOCK_FILE_NAME))?;
    if opted_out(&settings_path) {
        return Ok(InstallOutcome {
            opted_out: true,
            ..InstallOutcome::default()
        });
    }
    let hooks_path = codex_dir.join("hooks.json");
    let Some((handler, hooks_written)) = ensure_hooks_entry(&hooks_path, out, verbose)? else {
        return Ok(InstallOutcome::default());
    };
    let trust_written = ensure_trust(codex_dir, &hooks_path, &handler, out, verbose)?;
    Ok(InstallOutcome {
        hooks_written,
        trust_written,
        opted_out: false,
    })
}

fn opted_out(settings_path: &Path) -> bool {
    std::fs::read(settings_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|doc| doc.get("hooks")?.get(OPT_OUT_KEY)?.as_bool())
        == Some(false)
}

/// Where the scan handler sits and what Codex hashes for it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Handler {
    group: usize,
    index: usize,
    trust_hash: String,
    /// `true` when every handler in this group is `clud-cmd-scan`, so
    /// auto-repairing a stale `sha256:` hash cannot silently re-trust an
    /// unapproved edit to a third-party handler sharing the group.
    solo_cmd_scan: bool,
}

fn log<W: Write + ?Sized>(out: &mut W, verbose: bool, message: std::fmt::Arguments<'_>) {
    if verbose {
        let _ = writeln!(out, "[clud] codex cmd-scan hook: {message}");
    }
}

/// Ensure the entry exists. `None` means the file was left alone (unreadable,
/// malformed, or an unexpected shape).
fn ensure_hooks_entry<W: Write + ?Sized>(
    hooks_path: &Path,
    out: &mut W,
    verbose: bool,
) -> io::Result<Option<(Handler, bool)>> {
    let mut doc = match std::fs::read_to_string(hooks_path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(doc) => doc,
            Err(e) => {
                log(
                    out,
                    verbose,
                    format_args!("malformed JSON in {}: {e}", hooks_path.display()),
                );
                return Ok(None);
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(e) => {
            log(
                out,
                verbose,
                format_args!("cannot read {}: {e}", hooks_path.display()),
            );
            return Ok(None);
        }
    };
    let Some(groups) = pre_tool_use_groups(&mut doc) else {
        log(
            out,
            verbose,
            format_args!(
                "unexpected shape in {}; left untouched",
                hooks_path.display()
            ),
        );
        return Ok(None);
    };
    if let Some(handler) = find_handler(groups) {
        return Ok(Some((handler, false)));
    }
    let new_group = json!({
        "matcher": "*",
        "hooks": [{"type": "command", "command": SCAN_COMMAND}],
    });
    let trust_hash = codex_hook_group_trust_hash("pre_tool_use", &new_group)
        .unwrap_or_else(|| codex_hook_trust_hash("*", SCAN_COMMAND, DEFAULT_TIMEOUT));
    groups.push(new_group);
    let handler = Handler {
        group: groups.len() - 1,
        index: 0,
        trust_hash,
        solo_cmd_scan: true,
    };
    let mut text = serde_json::to_string_pretty(&doc)
        .map_err(|e| io::Error::other(format!("serialize hooks.json: {e}")))?;
    text.push('\n');
    if let Some(parent) = hooks_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(hooks_path, text)?;
    let _ = writeln!(
        out,
        "{GREEN}[clud] installed clud-cmd-scan PreToolUse hook in {}{RESET}",
        hooks_path.display()
    );
    Ok(Some((handler, true)))
}

/// `doc.hooks.PreToolUse`, created when absent; `None` if any level has the
/// wrong type.
fn pre_tool_use_groups(doc: &mut Value) -> Option<&mut Vec<Value>> {
    let hooks = doc
        .as_object_mut()?
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    hooks
        .as_object_mut()?
        .entry("PreToolUse")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
}

fn find_handler(groups: &[Value]) -> Option<Handler> {
    groups.iter().enumerate().find_map(|(group, entry)| {
        let handlers = entry.get("hooks")?.as_array()?;
        let index = handlers.iter().position(|h| {
            h.get("command").and_then(Value::as_str).map(str::trim) == Some(SCAN_COMMAND)
        })?;
        let matcher = entry.get("matcher").and_then(Value::as_str).unwrap_or("*");
        let timeout = handlers[index]
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT);
        let trust_hash = codex_hook_group_trust_hash("pre_tool_use", entry)
            .unwrap_or_else(|| codex_hook_trust_hash(matcher, SCAN_COMMAND, timeout));
        let solo_cmd_scan = handlers
            .iter()
            .all(|h| h.get("command").and_then(Value::as_str).map(str::trim) == Some(SCAN_COMMAND));
        Some(Handler {
            group,
            index,
            trust_hash,
            solo_cmd_scan,
        })
    })
}

/// Seed `[hooks.state."<key>"] trusted_hash` for the handler unless any entry
/// for that key already exists.
fn ensure_trust<W: Write + ?Sized>(
    codex_dir: &Path,
    hooks_path: &Path,
    handler: &Handler,
    out: &mut W,
    verbose: bool,
) -> io::Result<bool> {
    let config_path = codex_dir.join("config.toml");
    let text = match std::fs::read_to_string(&config_path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            log(
                out,
                verbose,
                format_args!("cannot read {}: {e}", config_path.display()),
            );
            return Ok(false);
        }
    };
    let mut doc = match text.parse::<DocumentMut>() {
        Ok(doc) => doc,
        Err(e) => {
            log(
                out,
                verbose,
                format_args!("malformed TOML in {}: {e}", config_path.display()),
            );
            return Ok(false);
        }
    };
    let key = format!(
        "{}:pre_tool_use:{}:{}",
        hooks_path.to_string_lossy(),
        handler.group,
        handler.index
    );
    let Some(state) = state_table(&mut doc) else {
        log(
            out,
            verbose,
            format_args!(
                "unexpected hooks.state in {}; left untouched",
                config_path.display()
            ),
        );
        return Ok(false);
    };
    if let Some(existing) = state.get_mut(&key) {
        // Repair a stale `sha256:...` trust hash only when `clud-cmd-scan`
        // owns the entire hook group (never silently re-trusting a modified
        // third-party handler in a shared group, #3274).
        if handler.solo_cmd_scan {
            if let Some(table) = existing.as_table_mut() {
                if let Some(stored) = table.get("trusted_hash").and_then(Item::as_str) {
                    if stored.starts_with("sha256:") && stored != handler.trust_hash {
                        table["trusted_hash"] = value(handler.trust_hash.clone());
                        std::fs::write(&config_path, doc.to_string())?;
                        return Ok(true);
                    }
                }
            }
        }
        return Ok(false);
    }
    let mut entry = Table::new();
    entry["trusted_hash"] = value(handler.trust_hash.clone());
    state.insert(&key, Item::Table(entry));
    std::fs::write(&config_path, doc.to_string())?;
    Ok(true)
}

fn state_table(doc: &mut DocumentMut) -> Option<&mut Table> {
    let hooks = doc
        .entry("hooks")
        .or_insert_with(|| Item::Table(implicit_table()))
        .as_table_mut()?;
    hooks
        .entry("state")
        .or_insert_with(|| Item::Table(implicit_table()))
        .as_table_mut()
}

fn implicit_table() -> Table {
    let mut table = Table::new();
    table.set_implicit(true);
    table
}

#[cfg(test)]
#[path = "codex_cmd_scan_install_tests.rs"]
mod tests;
