//! Guards for the central typed `EnvKey` registry and `docs/env.json` (#3552).
//!
//! 1. `docs/env.json` stays byte-identical to `clud env list --schema`
//!    (`clud::env::render_registry_schema_json()`), so `ci-lint` rule `GEN-035`
//!    always reads the exact registry compiled into `clud`.
//! 2. Every `public` `owned` key in `EnvKey::ALL` is documented under `docs/`.
//! 3. Retired dead documentation keys never reappear in `docs/`.
//! 4. `clud env list` hides internal keys without `--all`, emits valid JSON,
//!    and redacts credential/token values (`[redacted]`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clud::env::{render_registry_schema_json, ChildEnv, EnvKey, EnvOwner, EnvVisibility};
use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode,
};
use serde::Deserialize;

use crate::exe;

#[derive(Debug, Deserialize)]
struct EnvListDoc {
    keys: Vec<EnvListEntry>,
}

#[derive(Debug, Deserialize)]
struct EnvListEntry {
    name: String,
    visibility: String,
    set: bool,
    value: Option<String>,
}

const COMMITTED_ENV_JSON: &str = include_str!("../../../../../docs/env.json");

const RETIRED_DEAD_DOC_KEYS: &[&str] = &[
    "CLUD_GC_SCANNER_VERBOSE",
    "CLUD_GH_BROKER_FLIGHT_TIMEOUT_SECS",
    "CLUD_TERM_GUARD",
    "CLUD_NO_DAEMON",
    "CLUD_PTY_DEFAULT",
    "CLUD_DOCKER_TTY",
];

fn collect_md_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("cannot read dir {}: {error}", dir.display()));
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_md_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

fn run_clud(args: &[&str], env: ChildEnv) -> (i32, String) {
    let bin = exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"))
        .to_string_lossy()
        .into_owned();
    let mut argv = vec![bin];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: None,
        env: Some(env.into_pairs()),
        capture: true,
        stderr_mode: StderrMode::Stdout,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().expect("spawn clud");
    let deadline = Instant::now() + crate::common::scaled(Duration::from_secs(30));
    let mut output = String::new();
    let exit_code = loop {
        match process.read_combined(Some(Duration::from_millis(50))) {
            ReadStatus::Line(event) => {
                output.push_str(&String::from_utf8_lossy(&event.line));
                output.push('\n');
            }
            ReadStatus::Timeout | ReadStatus::Eof => {}
        }
        match process.poll() {
            Ok(Some(code)) => {
                while let ReadStatus::Line(event) =
                    process.read_combined(Some(Duration::from_millis(20)))
                {
                    output.push_str(&String::from_utf8_lossy(&event.line));
                    output.push('\n');
                }
                break code;
            }
            Ok(None) => {
                assert!(
                    Instant::now() < deadline,
                    "clud {:?} timed out; output:\n{output}",
                    args
                );
            }
            Err(err) => panic!("poll clud failed: {err}"),
        }
    };
    (exit_code, output)
}

#[test]
fn docs_env_json_matches_compiled_registry() {
    let actual = COMMITTED_ENV_JSON.replace("\r\n", "\n");
    let expected = render_registry_schema_json();
    assert_eq!(
        actual, expected,
        "docs/env.json is out of sync with EnvKey::ALL -- regenerate with `clud env list --schema > docs/env.json` (#3552)"
    );
}

#[test]
fn every_public_owned_env_key_is_documented_and_dead_doc_keys_stay_gone() {
    let docs_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    if !docs_dir.is_dir() {
        // Prebuilt CI exec bundles ship without the source checkout's docs/ tree.
        return;
    }
    let mut docs = Vec::new();
    collect_md_files(&docs_dir, &mut docs);
    let mut corpus = String::new();
    for path in &docs {
        corpus.push_str(&std::fs::read_to_string(path).unwrap_or_default());
        corpus.push('\n');
    }

    let missing: Vec<&str> = EnvKey::ALL
        .iter()
        .map(|k| k.meta())
        .filter(|m| m.owner == EnvOwner::Owned && m.visibility == EnvVisibility::Public)
        .filter(|m| !corpus.contains(m.name))
        .map(|m| m.name)
        .collect();
    assert!(
        missing.is_empty(),
        "public owned EnvKey entries missing from docs/: {missing:?}"
    );

    for dead in RETIRED_DEAD_DOC_KEYS {
        assert!(
            !corpus.contains(dead),
            "retired dead env key {dead} reappeared in docs/ (#3552)"
        );
    }
}

#[test]
fn cli_env_list_emits_valid_json_and_hides_internal_without_all() {
    let (code, public_text) = run_clud(&["env", "list", "--json"], ChildEnv::inherited());
    assert_eq!(code, 0, "stdout/stderr:\n{public_text}");
    let public_doc: EnvListDoc = serde_json::from_str(&public_text).expect("public env list JSON");
    assert!(!public_doc.keys.is_empty());
    assert!(
        public_doc.keys.iter().all(|k| k.visibility == "public"),
        "internal keys must stay hidden without --all"
    );

    let (code, all_text) = run_clud(&["env", "list", "--all", "--json"], ChildEnv::inherited());
    assert_eq!(code, 0, "stdout/stderr:\n{all_text}");
    let all_doc: EnvListDoc = serde_json::from_str(&all_text).expect("all env list JSON");
    assert_eq!(all_doc.keys.len(), EnvKey::ALL.len());
    assert!(all_doc.keys.len() > public_doc.keys.len());

    let (code, schema_text) = run_clud(&["env", "list", "--schema"], ChildEnv::inherited());
    assert_eq!(code, 0, "stdout/stderr:\n{schema_text}");
    assert_eq!(schema_text, render_registry_schema_json());
}

#[test]
fn env_list_reports_credential_presence_without_printing_secrets() {
    let marker = "env-list-private-fixture-value-3552";
    for json in [false, true] {
        let mut child = ChildEnv::inherited();
        child
            .set(EnvKey::GithubToken, marker)
            .set(EnvKey::CludDaemonHttpToken, marker)
            .set(EnvKey::CludRemoteProxyToken, marker)
            .set(EnvKey::CludAzureSigningToken, marker)
            .remove(EnvKey::AnthropicApiKey);
        let args: &[&str] = if json {
            &["env", "list", "--all", "--json"]
        } else {
            &["env", "list", "--all"]
        };
        let (code, text) = run_clud(args, child);
        assert_eq!(code, 0, "stdout/stderr:\n{text}");
        assert!(
            !text.contains(marker),
            "secret marker leaked in clud env list output"
        );
        if json {
            let doc: EnvListDoc = serde_json::from_str(&text).expect("list JSON");
            let row = |key: EnvKey| {
                doc.keys
                    .iter()
                    .find(|entry| entry.name == key.name())
                    .unwrap_or_else(|| panic!("missing row for {}", key.name()))
            };
            for key in [
                EnvKey::GithubToken,
                EnvKey::CludDaemonHttpToken,
                EnvKey::CludRemoteProxyToken,
                EnvKey::CludAzureSigningToken,
            ] {
                assert!(row(key).set, "{}", key.name());
                assert_eq!(
                    row(key).value.as_deref(),
                    Some("[redacted]"),
                    "{}",
                    key.name()
                );
            }
            assert!(!row(EnvKey::AnthropicApiKey).set);
            assert!(row(EnvKey::AnthropicApiKey).value.is_none());
        } else {
            assert!(text.lines().any(|line| {
                line.starts_with(EnvKey::CludDaemonHttpToken.name()) && line.contains("[redacted]")
            }));
        }
    }
}
