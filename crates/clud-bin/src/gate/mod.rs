//! Compact delegated lint/test gate (#2601). Tool output belongs in logs, never stdout.
use running_process::ReadStatus;
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum Lane {
    Lint,
    Test,
    Both,
}
impl Lane {
    fn name(self) -> &'static str {
        match self {
            Self::Lint => "lint",
            Self::Test => "test",
            Self::Both => "both",
        }
    }

    fn selects(self, kind: ElementKind) -> bool {
        match self {
            Self::Lint => kind == ElementKind::Lint,
            Self::Test => kind == ElementKind::Test,
            Self::Both => true,
        }
    }
}

/// Which lane an element belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ElementKind {
    Lint,
    Test,
}

/// How an element, or the whole run, came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum GateStatus {
    Pass,
    Fail,
}

impl GateStatus {
    const fn new(failed: bool) -> Self {
        if failed {
            Self::Fail
        } else {
            Self::Pass
        }
    }
}

/// One gate run: the JSON line it prints and the status its exit code follows.
#[derive(Debug)]
struct Report {
    status: GateStatus,
    payload: Value,
}

#[derive(Debug)]
struct Element {
    id: &'static str,
    kind: ElementKind,
    argv: Vec<String>,
}
fn element(id: &'static str, kind: ElementKind, argv: &[&str]) -> Element {
    Element {
        id,
        kind,
        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
    }
}

/// The repo's own `soldr lint` table, looked up as soldr does: package metadata
/// counts only when the workspace has no soldr table.
fn soldr_lint_table(repo: &Path) -> Option<toml_edit::Item> {
    let text = fs::read_to_string(repo.join("Cargo.toml")).ok()?;
    let manifest: toml_edit::DocumentMut = text.parse().ok()?;
    ["workspace", "package"]
        .iter()
        .find_map(|table| manifest.get(table)?.get("metadata")?.get("soldr"))?
        .get("lint")
        .cloned()
}

/// Without a lint table soldr would add Dylint, Python and shell steps the repo
/// never asked for. With one, the steps are the repo's own choice.
/// `--host-only` leaves out Clippy on declared cross targets.
fn rust_lint_argv(has_table: bool) -> Vec<String> {
    crate::tools::soldr::SoldrClient::ambient()
        .render(crate::tools::soldr::SoldrRequest::LintRustHostOnly {
            has_lint_table: has_table,
        })
        .to_argv()
}

/// Whether `soldr lint rust` already runs `ruff check` under this lint table.
/// A declared Ruff command replaces soldr's built-in Ruff checks.
fn table_runs_ruff_check(table: &toml_edit::Item) -> bool {
    let ruff_commands: Vec<Vec<&str>> = table
        .get("extra")
        .and_then(toml_edit::Item::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml_edit::Value::as_array)
        .map(|argv| argv.iter().filter_map(toml_edit::Value::as_str).collect())
        .filter(|argv: &Vec<&str>| argv.iter().any(|arg| names_ruff(arg)))
        .collect();
    if !ruff_commands.is_empty() {
        return ruff_commands.iter().any(|argv| argv.contains(&"check"));
    }
    let has_python_step = table
        .get("steps")
        .and_then(toml_edit::Item::as_array)
        .is_none_or(|steps| steps.iter().any(|step| step.as_str() == Some("python")));
    let python = table.get("python");
    let ruff_check = python
        .and_then(|python| python.get("ruff")?.get("check")?.as_bool())
        .unwrap_or(true);
    has_python_step && ruff_check && python.and_then(toml_edit::Item::as_bool) != Some(false)
}

/// `ruff`, a path to it, or a pinned `ruff==1.2.3` / `ruff@1.2.3`.
fn names_ruff(arg: &str) -> bool {
    let name = arg.rsplit(['/', '\\']).next().unwrap_or(arg);
    matches!(name, "ruff" | "ruff.exe") || name.starts_with("ruff==") || name.starts_with("ruff@")
}

fn detect(repo: &Path) -> Vec<Element> {
    let mut items = Vec::new();
    let lint_table = soldr_lint_table(repo);
    if repo.join("Cargo.toml").is_file() {
        let soldr = crate::tools::soldr::SoldrClient::ambient();
        let lint_argv = rust_lint_argv(lint_table.is_some());
        let lint_refs: Vec<&str> = lint_argv.iter().map(String::as_str).collect();
        items.push(element("soldr-lint", ElementKind::Lint, &lint_refs));
        items.push(if which::which("cargo-nextest").is_ok() {
            let argv = soldr
                .render(crate::tools::soldr::SoldrRequest::CargoNextestWorkspace)
                .to_argv();
            let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            element("nextest", ElementKind::Test, &refs)
        } else {
            let argv = soldr
                .render(crate::tools::soldr::SoldrRequest::CargoTestWorkspaceQuiet)
                .to_argv();
            let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            element("cargo-test", ElementKind::Test, &refs)
        });
    }
    if repo.join("pyproject.toml").is_file() {
        // Not `soldr lint python`: a Python repo need not have soldr, and that
        // command also enforces formatting, import order and basedpyright.
        if !lint_table.as_ref().is_some_and(table_runs_ruff_check) {
            let argv = &["ruff", "check", "."]; // ci-lint: allow GEN-039 runs in users' repos
            items.push(element("ruff", ElementKind::Lint, argv));
        }
        items.push(element("pytest", ElementKind::Test, &["pytest", "-q"]));
    }
    if let Ok(text) = fs::read_to_string(repo.join("package.json")) {
        if let Ok(package) = serde_json::from_str::<Value>(&text) {
            for (id, kind, args) in [
                ("eslint", ElementKind::Lint, vec!["."]),
                ("vitest", ElementKind::Test, vec!["run"]),
                ("jest", ElementKind::Test, vec!["--runInBand"]),
            ] {
                if ["dependencies", "devDependencies"]
                    .iter()
                    .any(|key| package[key].get(id).is_some())
                {
                    let local = repo.join("node_modules/.bin");
                    let program = which::which_in(id, Some(local.as_os_str()), repo).map_or_else(
                        |_| id.to_owned(),
                        |path| path.to_string_lossy().into_owned(),
                    );
                    let mut item = element(id, kind, &args);
                    item.argv.insert(0, program);
                    items.push(item);
                }
            }
        }
    }
    // Complete the lint lane before running any tests, including mixed-language repos.
    items.sort_by_key(|item| item.kind != ElementKind::Lint);
    items
}

/// Rank all candidates, so log headers and early pointers cannot hide a compiler error.
fn first_error(text: &str) -> Option<String> {
    let patterns = [
        r"^error\[E\d+\]",
        r"^error:",
        r"^-->\s+.+:\d+:\d+",
        r"^(?:[A-Za-z]:)?[^\s:]+\.[A-Za-z0-9]+:\d+:\d+(?:\s|:|$)",
        r"^(?:[A-Za-z]:)?[^\s:]+\.py:\d+:\s+.+",
    ];
    for pattern in patterns {
        let re = regex::Regex::new(pattern).expect("constant diagnostic regex");
        if let Some(line) = text.lines().map(str::trim).find(|line| re.is_match(line)) {
            return Some(line.chars().take(240).collect());
        }
    }
    None
}

fn execute(item: &Element, repo: &Path, log: &Path) -> io::Result<(i32, String)> {
    let mut file = File::create(log)?;
    let result = crate::subprocess::ManagedSubprocess::start_inheriting_env(
        item.argv.clone(),
        Some(repo.to_owned()),
        true,
        None,
    );
    let process = match result {
        Ok(process) => process,
        Err(error) => {
            writeln!(file, "{error}")?;
            return Ok((1, error));
        }
    };
    let mut output = String::new();
    loop {
        match process.read_stdout(Some(std::time::Duration::from_millis(100))) {
            ReadStatus::Line(bytes) => {
                file.write_all(&bytes)?;
                output.push_str(&String::from_utf8_lossy(&bytes));
            }
            ReadStatus::Eof => break,
            ReadStatus::Timeout => {
                process.poll().map_err(io::Error::other)?;
            }
        }
    }
    let code = process.wait(None).map_err(io::Error::other)?;
    Ok((code, output))
}

fn evaluate(
    lane: Lane,
    no_fast_fail: bool,
    repo: &Path,
    log_dir: &Path,
    run_id: &str,
    selected: &[Element],
) -> io::Result<Report> {
    fs::create_dir_all(log_dir)?;
    let started = Instant::now();
    let fast_fail = matches!(lane, Lane::Both) && !no_fast_fail;
    let mut elements = Vec::new();
    let mut passed = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = false;
    for item in selected.iter().filter(|item| lane.selects(item.kind)) {
        if failed && fast_fail {
            skipped.push(json!({"id": item.id, "reason": "fast_fail: previous element failed"}));
            continue;
        }
        let log_path = log_dir.join(format!("{}.log", item.id));
        let begin = Instant::now();
        let (code, output) = execute(item, repo, &log_path)?;
        let mut record = json!({"id": item.id, "kind": item.kind, "status": GateStatus::new(code != 0), "ms": begin.elapsed().as_millis(), "log_path": log_path});
        if code == 0 {
            passed.push(item.id);
        } else {
            failed = true;
            if let Some(error) = first_error(&output) {
                record["first_error"] = json!(error);
            }
        }
        elements.push(record);
    }
    if !failed {
        elements.clear();
    }
    let status = GateStatus::new(failed);
    Ok(Report {
        status,
        payload: json!({"lane": lane.name(), "fast_fail": fast_fail, "run_id": run_id, "status": status, "duration_ms": started.elapsed().as_millis(), "elements": elements, "passed_elements": passed, "skipped": skipped}),
    })
}

pub fn run(lane: Lane, repo: &Path, no_fast_fail: bool) -> i32 {
    let result = (|| {
        let repo = repo.canonicalize()?;
        let home = crate::home::user_home()
            .ok_or_else(|| io::Error::other("home directory unavailable"))?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let run_id = format!("{stamp}-{}", std::process::id());
        evaluate(
            lane,
            no_fast_fail,
            &repo,
            &home.join(".clud/gate").join(&run_id),
            &run_id,
            &detect(&repo),
        )
    })();
    match result {
        Ok(report) => {
            println!("{}", report.payload);
            i32::from(report.status == GateStatus::Fail)
        }
        Err(error) => {
            eprintln!("clud gate: {error}");
            2
        }
    }
}

#[cfg(test)]
mod tests;
