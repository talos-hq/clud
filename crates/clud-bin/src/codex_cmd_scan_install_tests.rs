use super::*;
use kernal_api::platform::fs::TemporaryDirectory;
use serde_json::json;
use std::path::{Path, PathBuf};

fn layout(root: &Path) -> (PathBuf, PathBuf) {
    (root.join(".clud"), root.join(".codex"))
}

fn run(clud_dir: &Path, codex_dir: &Path) -> (InstallOutcome, String) {
    let mut buf: Vec<u8> = Vec::new();
    let outcome = run_at(clud_dir, codex_dir, &mut buf, true).expect("run_at");
    (outcome, String::from_utf8(buf).unwrap())
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn scan_group() -> Value {
    json!({"matcher": "*", "hooks": [{"type": "command", "command": "clud-cmd-scan"}]})
}

fn trusted_hash(codex_dir: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(codex_dir.join("config.toml")).ok()?;
    let doc = text.parse::<DocumentMut>().ok()?;
    doc.get("hooks")?
        .get("state")?
        .get(key)?
        .get("trusted_hash")?
        .as_str()
        .map(str::to_string)
}

fn state_key(codex_dir: &Path, group: usize) -> String {
    format!(
        "{}:pre_tool_use:{group}:0",
        codex_dir.join("hooks.json").to_string_lossy()
    )
}

#[test]
fn missing_hooks_file_is_created_with_the_scan_entry_and_trust() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    let (outcome, out) = run(&clud_dir, &codex_dir);
    assert!(outcome.hooks_written && outcome.trust_written, "{out}");
    let doc = read_json(&codex_dir.join("hooks.json"));
    assert_eq!(doc, json!({"hooks": {"PreToolUse": [scan_group()]}}));
    assert_eq!(
        trusted_hash(&codex_dir, &state_key(&codex_dir, 0)),
        Some(codex_hook_trust_hash("*", SCAN_COMMAND, 600))
    );
}

#[test]
fn user_hooks_and_unknown_fields_are_preserved_and_entry_appended() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    std::fs::create_dir_all(&codex_dir).unwrap();
    let user = json!({
        "custom": {"keep": true},
        "hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "mine"}]}],
            "Stop": [{"hooks": [{"type": "command", "command": "bye"}]}]
        }
    });
    std::fs::write(codex_dir.join("hooks.json"), user.to_string()).unwrap();
    std::fs::write(codex_dir.join("config.toml"), "model = \"x\"\n").unwrap();
    let (outcome, _) = run(&clud_dir, &codex_dir);
    assert!(outcome.hooks_written);
    let doc = read_json(&codex_dir.join("hooks.json"));
    let mut expected = user.clone();
    expected["hooks"]["PreToolUse"]
        .as_array_mut()
        .unwrap()
        .push(scan_group());
    assert_eq!(doc, expected);
    let config = std::fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(config.starts_with("model = \"x\"\n"), "{config}");
    assert!(trusted_hash(&codex_dir, &state_key(&codex_dir, 1)).is_some());
}

#[test]
fn already_installed_means_no_change_and_no_rewrite() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    run(&clud_dir, &codex_dir);
    let hooks = codex_dir.join("hooks.json");
    let config = codex_dir.join("config.toml");
    let before = (
        std::fs::read_to_string(&hooks).unwrap(),
        std::fs::metadata(&hooks).unwrap().modified().unwrap(),
        std::fs::read_to_string(&config).unwrap(),
        std::fs::metadata(&config).unwrap().modified().unwrap(),
    );
    std::thread::sleep(std::time::Duration::from_millis(20));
    let (outcome, out) = run(&clud_dir, &codex_dir);
    assert_eq!(outcome, InstallOutcome::default());
    assert!(out.is_empty(), "{out}");
    let after = (
        std::fs::read_to_string(&hooks).unwrap(),
        std::fs::metadata(&hooks).unwrap().modified().unwrap(),
        std::fs::read_to_string(&config).unwrap(),
        std::fs::metadata(&config).unwrap().modified().unwrap(),
    );
    assert_eq!(before, after);
}

#[test]
fn existing_bash_scoped_scan_entry_is_not_duplicated() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    std::fs::create_dir_all(&codex_dir).unwrap();
    let body = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"clud-cmd-scan"}]}]}}"#;
    std::fs::write(codex_dir.join("hooks.json"), body).unwrap();
    let (outcome, _) = run(&clud_dir, &codex_dir);
    assert!(!outcome.hooks_written);
    assert_eq!(
        std::fs::read_to_string(codex_dir.join("hooks.json")).unwrap(),
        body
    );
    assert_eq!(
        trusted_hash(&codex_dir, &state_key(&codex_dir, 0)),
        Some(codex_hook_trust_hash("Bash", SCAN_COMMAND, 600))
    );
}

#[test]
fn malformed_json_is_left_untouched_and_logged() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    std::fs::create_dir_all(&codex_dir).unwrap();
    let body = "{ this is not json";
    std::fs::write(codex_dir.join("hooks.json"), body).unwrap();
    let (outcome, out) = run(&clud_dir, &codex_dir);
    assert_eq!(outcome, InstallOutcome::default());
    assert!(out.contains("malformed JSON"), "{out}");
    assert_eq!(
        std::fs::read_to_string(codex_dir.join("hooks.json")).unwrap(),
        body
    );
    assert!(!codex_dir.join("config.toml").exists());
}

#[test]
fn malformed_toml_is_left_untouched_and_logged() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::write(codex_dir.join("config.toml"), "[[[ nope").unwrap();
    let (outcome, out) = run(&clud_dir, &codex_dir);
    assert!(outcome.hooks_written && !outcome.trust_written);
    assert!(out.contains("malformed TOML"), "{out}");
    assert_eq!(
        std::fs::read_to_string(codex_dir.join("config.toml")).unwrap(),
        "[[[ nope"
    );
}

#[test]
fn existing_trust_entry_is_never_overwritten() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    std::fs::create_dir_all(&codex_dir).unwrap();
    let key = state_key(&codex_dir, 0);
    let config = format!(
        "[hooks.state.\"{}\"]\ntrusted_hash = \"user\"\n",
        key.replace('\\', "\\\\")
    );
    std::fs::write(codex_dir.join("config.toml"), &config).unwrap();
    let (outcome, _) = run(&clud_dir, &codex_dir);
    assert!(outcome.hooks_written && !outcome.trust_written);
    assert_eq!(trusted_hash(&codex_dir, &key).as_deref(), Some("user"));
}

#[test]
fn wrong_shape_is_left_untouched() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    std::fs::create_dir_all(&codex_dir).unwrap();
    let body = r#"{"hooks":{"PreToolUse":{"not":"an array"}}}"#;
    std::fs::write(codex_dir.join("hooks.json"), body).unwrap();
    let (outcome, out) = run(&clud_dir, &codex_dir);
    assert_eq!(outcome, InstallOutcome::default());
    assert!(out.contains("unexpected shape"), "{out}");
    assert_eq!(
        std::fs::read_to_string(codex_dir.join("hooks.json")).unwrap(),
        body
    );
}

#[test]
fn settings_opt_out_skips_the_install() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    std::fs::create_dir_all(&clud_dir).unwrap();
    let settings = json!({"hooks": {OPT_OUT_KEY: false}});
    std::fs::write(clud_dir.join(SETTINGS_FILE_NAME), settings.to_string()).unwrap();
    let (outcome, _) = run(&clud_dir, &codex_dir);
    assert!(outcome.opted_out);
    assert!(!codex_dir.join("hooks.json").exists());
}

#[test]
fn trust_hash_matches_the_session_flag_hash_clud_already_ships() {
    // Pins the canonical form command::builder has used for the `-c` hook.
    let hash = codex_hook_trust_hash("Bash", SCAN_COMMAND, 600);
    assert!(
        hash.starts_with("sha256:") && hash.len() == 7 + 64,
        "{hash}"
    );
    assert_ne!(hash, codex_hook_trust_hash("*", SCAN_COMMAND, 600));
}

#[test]
fn sync_hooks_trust_updates_matching_hash_when_timeout_normalizes() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    std::fs::create_dir_all(&codex_dir).unwrap();
    let hooks_path = codex_dir.join("hooks.json");
    let before = json!({
        "hooks": {
            "PreToolUse": [{
                "matcher": "*",
                "hooks": [{"type": "command", "command": "clud-cmd-scan", "timeout": 5}]
            }]
        }
    });
    std::fs::write(&hooks_path, before.to_string()).unwrap();
    let old_hash = codex_hook_trust_hash("*", SCAN_COMMAND, 5);
    let key = state_key(&codex_dir, 0);
    let config = format!(
        "[hooks.state.\"{}\"]\ntrusted_hash = \"{old_hash}\"\n",
        key.replace('\\', "\\\\")
    );
    std::fs::write(codex_dir.join("config.toml"), &config).unwrap();

    let mut out = Vec::new();
    let outcome =
        crate::codex_hook_normalize::run_at(&clud_dir, &hooks_path, &mut out, true).unwrap();
    assert_eq!(outcome.changed, 1);
    assert_eq!(
        trusted_hash(&codex_dir, &key),
        Some(codex_hook_trust_hash("*", SCAN_COMMAND, 30))
    );
}

#[test]
fn ensure_trust_repairs_stale_sha256_hash_for_cmd_scan() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    std::fs::create_dir_all(&codex_dir).unwrap();
    let (first, _) = run(&clud_dir, &codex_dir);
    assert!(first.hooks_written && first.trust_written);
    let key = state_key(&codex_dir, 0);
    let expected = codex_hook_trust_hash("*", SCAN_COMMAND, DEFAULT_TIMEOUT);
    assert_eq!(
        trusted_hash(&codex_dir, &key).as_deref(),
        Some(expected.as_str())
    );

    // Corrupt with a stale sha256 hash; run_at must repair it.
    let stale = format!(
        "[hooks.state.\"{}\"]\ntrusted_hash = \"sha256:0000000000000000000000000000000000000000000000000000000000000000\"\n",
        key.replace('\\', "\\\\")
    );
    std::fs::write(codex_dir.join("config.toml"), &stale).unwrap();
    let (repaired, _) = run(&clud_dir, &codex_dir);
    assert!(!repaired.hooks_written && repaired.trust_written);
    assert_eq!(
        trusted_hash(&codex_dir, &key).as_deref(),
        Some(expected.as_str())
    );
}

#[test]
fn active_trusted_global_cmd_scan_checks_hooks_trust_and_opt_out() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (clud_dir, codex_dir) = layout(tmp.path());
    assert!(!has_active_trusted_global_cmd_scan_at(
        &clud_dir, &codex_dir
    ));

    let (installed, _) = run(&clud_dir, &codex_dir);
    assert!(installed.hooks_written && installed.trust_written);
    assert!(has_active_trusted_global_cmd_scan_at(&clud_dir, &codex_dir));

    // Stale trust hash -> false (so builder falls back to `-c`).
    let key = state_key(&codex_dir, 0);
    let stale = format!(
        "[hooks.state.\"{}\"]\ntrusted_hash = \"sha256:deadbeef\"\n",
        key.replace('\\', "\\\\")
    );
    std::fs::write(codex_dir.join("config.toml"), &stale).unwrap();
    assert!(!has_active_trusted_global_cmd_scan_at(
        &clud_dir, &codex_dir
    ));

    // Re-repair -> true again.
    let _ = run(&clud_dir, &codex_dir);
    assert!(has_active_trusted_global_cmd_scan_at(&clud_dir, &codex_dir));

    // Opt-out in settings.json -> false.
    let settings = json!({"hooks": {OPT_OUT_KEY: false}});
    std::fs::write(clud_dir.join(SETTINGS_FILE_NAME), settings.to_string()).unwrap();
    assert!(!has_active_trusted_global_cmd_scan_at(
        &clud_dir, &codex_dir
    ));
}

#[test]
fn sync_hooks_trust_updates_post_tool_use_and_stop_events() {
    let tmp = TemporaryDirectory::new().unwrap();
    let (_clud_dir, codex_dir) = layout(tmp.path());
    std::fs::create_dir_all(&codex_dir).unwrap();
    let hooks_path = codex_dir.join("hooks.json");
    let before = json!({
        "hooks": {
            "PostToolUse": [{
                "matcher": "*",
                "hooks": [{"type": "command", "command": "my-post-hook", "timeout": 5}]
            }],
            "Stop": [{
                "matcher": "*",
                "hooks": [{"type": "command", "command": "my-stop-hook", "timeout": 5}]
            }]
        }
    });
    let after = json!({
        "hooks": {
            "PostToolUse": [{
                "matcher": "*",
                "hooks": [{"type": "command", "command": "my-post-hook", "timeout": 30}]
            }],
            "Stop": [{
                "matcher": "*",
                "hooks": [{"type": "command", "command": "my-stop-hook", "timeout": 30}]
            }]
        }
    });
    let post_old =
        codex_hook_group_trust_hash("post_tool_use", &before["hooks"]["PostToolUse"][0]).unwrap();
    let stop_old = codex_hook_group_trust_hash("stop", &before["hooks"]["Stop"][0]).unwrap();
    let post_key = format!("{}:post_tool_use:0:0", hooks_path.to_string_lossy());
    let stop_key = format!("{}:stop:0:0", hooks_path.to_string_lossy());
    let config = format!(
        "[hooks.state.\"{}\"]\ntrusted_hash = \"{post_old}\"\n[hooks.state.\"{}\"]\ntrusted_hash = \"{stop_old}\"\n",
        post_key.replace('\\', "\\\\"),
        stop_key.replace('\\', "\\\\"),
    );
    std::fs::write(codex_dir.join("config.toml"), &config).unwrap();

    assert!(sync_hooks_trust_in_config(&codex_dir, &hooks_path, &before, &after).unwrap());
    let post_new =
        codex_hook_group_trust_hash("post_tool_use", &after["hooks"]["PostToolUse"][0]).unwrap();
    let stop_new = codex_hook_group_trust_hash("stop", &after["hooks"]["Stop"][0]).unwrap();
    assert_eq!(trusted_hash(&codex_dir, &post_key), Some(post_new));
    assert_eq!(trusted_hash(&codex_dir, &stop_key), Some(stop_new));
}
