//! Enforce the typed `ToolManifest` boundary inside `crates/clud-bin/src/tools/` (#3554).
//!
//! Every tool package under `crates/clud-bin/src/tools/<tool>/`:
//! 1. Must be declared in `crates/clud-bin/src/tools/mod.rs` (and every declared
//!    module must exist on disk — no orphaned directories or dead mods).
//! 2. Must provide `manifest.rs` implementing `ToolManifest` with `fn render(`.
//! 3. Must provide golden argv unit tests in `manifest.rs` (or a sibling
//!    `manifest_tests.rs` / `*_manifest_tests.rs`) asserting rendered program/argv.
//! 4. Must keep ALL process/argv construction (`Command::new`, `NativeProcess::new`,
//!    `CommandSpec::Argv`, `CommandSpec::Shell`, `.arg(`, `.args(`) and raw argv
//!    escape hatches (`extra_args`, `raw_args`, or `fn run/exec/execute/invoke(..., &[&str])`)
//!    strictly inside `manifest.rs` or `*_manifest.rs`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn forbidden_ctors() -> [&'static str; 6] {
    [
        concat!("Command", "::new("),
        "NativeProcess::new(",
        "CommandSpec::Argv(",
        "CommandSpec::Shell(",
        "ManagedSubprocess::start(",
        "ManagedSubprocess::start_separate(",
    ]
}

fn skip_block_comment(bytes: &[u8], start: usize, out: &mut String) -> usize {
    let len = bytes.len();
    let mut depth = 1usize;
    out.push_str("  ");
    let mut i = start + 2;
    while i < len && depth > 0 {
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            depth += 1;
            out.push_str("  ");
            i += 2;
        } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
            depth -= 1;
            out.push_str("  ");
            i += 2;
        } else {
            out.push(if bytes[i] == b'\n' { '\n' } else { ' ' });
            i += 1;
        }
    }
    i
}

fn skip_quoted_string(bytes: &[u8], start: usize, out: &mut String) -> usize {
    let len = bytes.len();
    out.push(' ');
    let mut i = start + 1;
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len {
            out.push(' ');
            out.push(if bytes[i + 1] == b'\n' { '\n' } else { ' ' });
            i += 2;
            continue;
        }
        let b = bytes[i];
        out.push(if b == b'\n' { '\n' } else { ' ' });
        i += 1;
        if b == b'"' {
            break;
        }
    }
    i
}

fn mask_comments_and_strings(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i = skip_block_comment(bytes, i, &mut out);
            continue;
        }
        if bytes[i] == b'"' {
            i = skip_quoted_string(bytes, i, &mut out);
            continue;
        }
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_cfg_test_items(source: &str) -> String {
    let lines: Vec<&str> = source.lines().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim().starts_with("#[cfg(test)]") {
            let end = skip_cfg_test_item(&lines, i);
            for _ in i..end {
                out.push('\n');
            }
            i = end;
        } else {
            out.push_str(lines[i]);
            out.push('\n');
            i += 1;
        }
    }
    out
}

fn skip_cfg_test_item(lines: &[&str], start: usize) -> usize {
    let mut j = start + 1;
    while j < lines.len() {
        let trimmed = lines[j].trim();
        if trimmed.is_empty() || trimmed.starts_with("#[") || trimmed.starts_with("//") {
            j += 1;
            continue;
        }
        break;
    }
    let mut depth = 0i32;
    let mut saw_brace = false;
    while j < lines.len() {
        let code = lines[j].split("//").next().unwrap_or("");
        for ch in code.chars() {
            if ch == '{' {
                depth += 1;
                saw_brace = true;
            } else if ch == '}' {
                depth -= 1;
            }
        }
        j += 1;
        if (saw_brace && depth <= 0) || (!saw_brace && code.contains(';')) {
            break;
        }
    }
    j
}

fn is_manifest_file_name(file_name: &str) -> bool {
    file_name == "manifest.rs"
        || file_name.ends_with("_manifest.rs")
        || file_name == "manifest_tests.rs"
        || file_name.ends_with("_manifest_tests.rs")
}

fn parse_declared_tool_mods(mod_rs_source: &str) -> BTreeSet<String> {
    let masked = mask_comments_and_strings(mod_rs_source);
    let mut mods = BTreeSet::new();
    for line in masked.lines() {
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix("pub mod ")
            .or_else(|| trimmed.strip_prefix("pub(crate) mod "))
            .or_else(|| trimmed.strip_prefix("pub(super) mod "))
            .or_else(|| trimmed.strip_prefix("mod "));
        if let Some(ident) = rest
            .and_then(|after| after.strip_suffix(';'))
            .map(str::trim)
        {
            if !ident.is_empty()
                && ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                mods.insert(ident.to_owned());
            }
        }
    }
    mods
}

fn contains_standalone_token(line: &str, token: &str) -> bool {
    let mut rest = line;
    while let Some(pos) = rest.find(token) {
        let abs = line.len() - rest.len() + pos;
        let before = line[..abs].chars().next_back();
        if !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            return true;
        }
        rest = &rest[pos + token.len()..];
    }
    false
}

fn contains_ident(line: &str, ident: &str) -> bool {
    let mut rest = line;
    while let Some(pos) = rest.find(ident) {
        let abs = line.len() - rest.len() + pos;
        let before = line[..abs].chars().next_back();
        let after = line[abs + ident.len()..].chars().next();
        let left_ok = !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let right_ok = !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if left_ok && right_ok {
            return true;
        }
        rest = &rest[pos + ident.len()..];
    }
    false
}

fn has_raw_argv_exec_signature(line: &str) -> bool {
    let trimmed = line.trim();
    let is_exec_fn = ["fn run(", "fn exec(", "fn execute(", "fn invoke("]
        .iter()
        .any(|sig| trimmed.contains(sig));
    is_exec_fn
        && (trimmed.contains("&[&str]")
            || trimmed.contains("&[&'a str]")
            || trimmed.contains("&[OsString]")
            || trimmed.contains("&[&OsStr]"))
}

fn audit_client_source(rel_path: &str, raw_source: &str) -> Vec<String> {
    let scoped = strip_cfg_test_items(raw_source);
    let masked = mask_comments_and_strings(&scoped);
    let mut violations = Vec::new();
    let ctors = forbidden_ctors();

    for (idx, line) in masked.lines().enumerate() {
        let lineno = idx + 1;
        for token in ctors {
            if contains_standalone_token(line, token) {
                violations.push(format!(
                    "{rel_path}:{lineno}: process construction `{token}` is forbidden outside \
                     `manifest.rs` / `*_manifest.rs` (#3554)"
                ));
            }
        }
        for method in [".arg(", ".args("] {
            if line.contains(method) {
                violations.push(format!(
                    "{rel_path}:{lineno}: ad-hoc argv assembly `{method}` is forbidden outside \
                     `manifest.rs` / `*_manifest.rs` (#3554)"
                ));
            }
        }
        for escape in ["extra_args", "raw_args"] {
            if contains_ident(line, escape) {
                violations.push(format!(
                    "{rel_path}:{lineno}: raw argv escape hatch `{escape}` is forbidden in typed \
                     tool clients (#3554)"
                ));
            }
        }
        if has_raw_argv_exec_signature(line) {
            violations.push(format!(
                "{rel_path}:{lineno}: client execution method accepting raw `&[&str]` / \
                 `&[OsString]` argv is forbidden; accept a typed request enum instead (#3554)"
            ));
        }
    }
    violations
}

fn check_manifest_file(tool_name: &str, tool_dir: &Path) -> Vec<String> {
    let mut violations = Vec::new();
    let manifest_path = tool_dir.join("manifest.rs");
    let Ok(manifest_text) = std::fs::read_to_string(&manifest_path) else {
        violations.push(format!(
            "tools/{tool_name}: missing required `manifest.rs` implementing `ToolManifest` (#3554)"
        ));
        return violations;
    };
    let masked = mask_comments_and_strings(&manifest_text);
    if !masked.contains("ToolManifest for ") || !masked.contains("fn render(") {
        violations.push(format!(
            "tools/{tool_name}/manifest.rs: must implement `ToolManifest` with `fn render(...)` (#3554)"
        ));
    }
    let mut test_corpus = manifest_text;
    if let Ok(entries) = std::fs::read_dir(tool_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "manifest_tests.rs" || name.ends_with("_manifest_tests.rs") {
                if let Ok(extra) = std::fs::read_to_string(&path) {
                    test_corpus.push('\n');
                    test_corpus.push_str(&extra);
                }
            }
        }
    }
    let has_golden = test_corpus.contains("#[test]")
        && (test_corpus.contains(".render(") || test_corpus.contains("render_"))
        && (test_corpus.contains("get_args")
            || test_corpus.contains("args_of")
            || test_corpus.contains("get_program"));
    if !has_golden {
        violations.push(format!(
            "tools/{tool_name}/manifest.rs: must include golden argv unit tests (`#[test]` \
             asserting `.render(...)` + `get_args()`/`get_program()`) (#3554)"
        ));
    }
    violations
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn rel_posix(base: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(base).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn audit_tools_root(tools_root: &Path) -> Vec<String> {
    let mut violations = Vec::new();
    let mod_rs = tools_root.join("mod.rs");
    let Ok(mod_source) = std::fs::read_to_string(&mod_rs) else {
        violations.push(format!("{}: missing tools/mod.rs", tools_root.display()));
        return violations;
    };
    let declared = parse_declared_tool_mods(&mod_source);
    let mut actual_dirs = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(tools_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    actual_dirs.insert(name.to_owned());
                }
            }
        }
    }
    for dir_name in &actual_dirs {
        if !declared.contains(dir_name) {
            violations.push(format!(
                "tools/{dir_name}: orphaned tool directory is not declared in `tools/mod.rs` (#3554)"
            ));
        }
    }
    for mod_name in &declared {
        if !tools_root.join(mod_name).is_dir()
            && !tools_root.join(format!("{mod_name}.rs")).is_file()
        {
            violations.push(format!(
                "tools/mod.rs: declares `mod {mod_name};` but no matching module exists (#3554)"
            ));
        }
    }
    for tool_name in &actual_dirs {
        let tool_dir = tools_root.join(tool_name);
        violations.extend(check_manifest_file(tool_name, &tool_dir));
        let mut rs_files = Vec::new();
        collect_rs_files(&tool_dir, &mut rs_files);
        rs_files.sort();
        for path in rs_files {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if is_manifest_file_name(name) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                violations.extend(audit_client_source(
                    &format!("tools/{}", rel_posix(tools_root, &path)),
                    &text,
                ));
            }
        }
    }
    violations
}

#[test]
fn typed_tools_enforce_manifest_boundary_and_golden_tests() {
    let tools_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/tools");
    if !tools_root.is_dir() {
        return;
    }
    let violations = audit_tools_root(&tools_root);
    assert!(
        violations.is_empty(),
        "ToolManifest boundary guard failed (#3554):\n  - {}",
        violations.join("\n  - ")
    );
}

#[test]
fn red_to_green_rejects_raw_argv_and_process_construction_in_client_files() {
    let bad_client = concat!(
        "pub struct BadClient;\n",
        "impl BadClient {\n",
        "    pub fn status(&self) {\n",
        "        let mut c = Command",
        "::new(\"git\");\n",
        "        c.arg(\"-c\").args([\"status\"]);\n",
        "        let _ = NativeProcess::new(cfg);\n",
        "    }\n",
        "    fn run(&self, args: &[&str]) -> Option<String> { let _ = args; None }\n",
        "}\n",
        "pub struct BadOpts { pub extra_args: Vec<String> }\n",
    );
    let violations = audit_client_source("tools/git/mod.rs", bad_client);
    assert!(violations.iter().any(|v| v.contains("::new(")));
    assert!(violations.iter().any(|v| v.contains("NativeProcess::new(")));
    assert!(violations.iter().any(|v| v.contains(".arg(")));
    assert!(violations.iter().any(|v| v.contains(".args(")));
    assert!(violations.iter().any(|v| v.contains("extra_args")));
    assert!(violations.iter().any(|v| v.contains("raw `&[&str]`")));
}

#[test]
fn red_to_green_rejects_missing_manifest_orphan_dir_and_missing_golden_tests() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let tools_root = tmp.path();
    std::fs::create_dir_all(tools_root.join("orphan")).unwrap();
    std::fs::create_dir_all(tools_root.join("notest")).unwrap();
    std::fs::write(
        tools_root.join("mod.rs"),
        "pub mod notest;\npub mod ghost;\n",
    )
    .unwrap();
    std::fs::write(
        tools_root.join("notest/manifest.rs"),
        "impl ToolManifest for M { fn render(&self, _: ()) -> ToolInvocation { todo!() } }\n",
    )
    .unwrap();

    let violations = audit_tools_root(tools_root);
    assert!(violations
        .iter()
        .any(|v| v.contains("tools/orphan") && v.contains("orphaned")));
    assert!(violations
        .iter()
        .any(|v| v.contains("mod ghost") && v.contains("exists")));
    assert!(violations
        .iter()
        .any(|v| v.contains("tools/orphan") && v.contains("missing required `manifest.rs`")));
    assert!(violations
        .iter()
        .any(|v| v.contains("tools/notest/manifest.rs") && v.contains("golden argv")));
}
