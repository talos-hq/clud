use std::path::{Path, PathBuf};

use crate::args::{Args, Command};
use crate::backend::{
    Backend, HarnessSelection, LaunchMode, ModelProvider, PreferenceSource, ResolvedLaunchTarget,
};
use crate::codex_model::ModelSpec;
use crate::graphics::GraphicsConfig;
use crate::loop_spec::git_root_from;
use crate::provider_catalog;

use super::loop_task::{launch_markers, marker_contract, resolve_loop_task, resolve_marker_paths};
use super::prompts::{
    build_claude_do_goal, build_do_prompt, build_fix_prompt, build_grind_prompt, build_up_prompt,
    do_procedure, push_prompt, push_prompt_interactive, REBASE_PROMPT,
};
use super::types::{HeadlessSession, HeadlessTurnRequest, LaunchPlan, LoopMarkers, RepeatSchedule};

/// #1847 / DD-162: route Codex approval requests to its auto-review subagent
/// instead of the user. It only matters when approvals are not bypassed
/// (`--safe`); YOLO launches raise no approval requests.
const CODEX_APPROVALS_REVIEWER_KEY: &str = "approvals_reviewer";
const CODEX_AUTO_REVIEW_CONFIG: &str = r#"approvals_reviewer="auto_review""#;
const CODEX_PROJECT_DOC_FALLBACK_KEY: &str = "project_doc_fallback_filenames";
const CODEX_MD_PROJECT_DOC_FALLBACK_CONFIG: &str = r#"project_doc_fallback_filenames=["CODEX.md"]"#;
const CLAUDE_MD_PROJECT_DOC_FALLBACK_CONFIG: &str =
    r#"project_doc_fallback_filenames=["CLAUDE.md"]"#;

/// Return a launch error when `grind` cannot honor its interactive-harness
/// contract. Claude is the only harness with the Workflow tool and native `/loop`
/// that the `/grind` router skill needs.
///
/// #1803: `clud grind reconcile` is **not** a launch. It parses as
/// `Command::Grind` but runs the feature-branch repair pass (`grind_reconcile.rs`),
/// which reads GitHub through `gh` and exits with its own status — it never
/// spawns a harness, never opens a `/loop`, and never loads the `/grind` skill.
/// Gating it here read the *resolved* harness, which comes from the saved
/// global preference, so a user whose `~/.clud/settings.json` named a
/// non-Claude default was refused with "requires the Claude harness" from
/// inside a session that really was Claude. Its siblings (`grind-facts`,
/// `grind-scripts`, `clud tool run`) were unaffected because
/// `dispatch_fast_path_command` handles them before any backend is resolved,
/// which is exactly how the `grind` family came to disagree with itself.
///
/// The exemption is deliberately keyed on `args::is_reconcile` — the same
/// predicate `main.rs` dispatches on — so the gate and the dispatch can never
/// drift apart again.
pub fn grind_launch_error(args: &Args, target: ResolvedLaunchTarget) -> Option<&'static str> {
    if matches!(args.command, Some(Command::Do { .. })) && args.do_meta {
        if !matches!(
            target.effective_harness,
            Backend::Claude | Backend::Antigravity
        ) {
            return Some("meta-issue `clud do` requires the Claude or Antigravity harness; use `--harness claude` or `--harness agy`");
        }
        if args.subprocess || args.detach || args.detachable {
            return Some("meta-issue `clud do` requires a foreground interactive PTY; remove `--subprocess`, `--detach` or `--detachable`");
        }
        return None;
    }
    let Some(Command::Grind { url }) = &args.command else {
        return None;
    };
    if crate::args::is_reconcile(url.as_deref()) {
        return None;
    }
    if !matches!(
        target.effective_harness,
        Backend::Claude | Backend::Antigravity
    ) {
        // Name the harness that was actually resolved, and where it came from:
        // a refusal that cannot be diagnosed from the message alone is the
        // failure mode #1803 was reported as.
        return Some(match target.harness_source {
            crate::backend::PreferenceSource::Cli => "`clud grind` requires the Claude or Antigravity harness; use `--harness claude` or `--harness agy`",
            _ => "`clud grind` requires the Claude or Antigravity harness, but the resolved harness is not supported; use `--harness claude` or `--harness agy`",
        });
    }
    if args.subprocess {
        return Some("`clud grind` requires an interactive PTY; remove `--subprocess`");
    }
    if args.detach || args.detachable {
        return Some("`clud grind` requires a foreground interactive PTY; remove `--detach` or `--detachable`");
    }
    None
}

/// `clud video` (#1851) loads video-use as a session-only skill (Claude Code's
/// `--plugin-dir`, or Antigravity's temporary `--add-dir` overlay), and needs
/// an interactive session for the skill's propose-then-approve flow.
pub fn video_launch_error(args: &Args, target: ResolvedLaunchTarget) -> Option<&'static str> {
    if !matches!(args.command, Some(Command::Video(_))) {
        return None;
    }
    if !matches!(
        target.effective_harness,
        Backend::Claude | Backend::Antigravity
    ) {
        return Some("`clud video` requires the Claude or Antigravity harness for session-only skill loading; use `--harness claude` or `--harness agy`");
    }
    if args.subprocess {
        return Some("`clud video` requires an interactive PTY; remove `--subprocess`");
    }
    None
}

/// Returns true when this harness consumes the launch prompt headlessly.
///
/// `loop` and explicit `-p` prompts are orchestrated/unattended for every
/// harness. `grind` is always an interactive Claude-harness session, validated
/// by [`grind_launch_error`], with harness-owned `/loop` repetition.
pub fn interactive_builtin_resume_error(args: &Args, backend: Backend) -> Option<&'static str> {
    let is_builtin = matches!(
        args.command,
        Some(Command::Up { .. })
            | Some(Command::Rebase)
            | Some(Command::Fix { .. })
            | Some(Command::Do { .. })
    );
    (matches!(backend, Backend::Codex) && is_builtin && matches!(args.resume, Some(None)))
        .then_some(
            "`--resume` without a session cannot seed an interactive Codex built-in; \
         use `--continue`, pass `--resume=<session>`, or omit `--resume`",
        )
}

/// Validate continuation flags (`-c N`, `--last`, `--resume`, `--resume-mode`)
/// against the resolved effective harness and subcommand (#3373, #3374).
pub fn continuation_launch_error(args: &Args, target: ResolvedLaunchTarget) -> Option<String> {
    let backend = target.effective_harness;
    let wants_any = args.continue_session || args.last || args.resume.is_some();
    if wants_any && matches!(args.command, Some(Command::Loop(_))) {
        return Some(
            "`clud loop` runs fresh iterations and cannot be combined with `--continue`, `--last`, or `--resume`"
                .to_string(),
        );
    }
    if args.resume_mode != crate::session_history::recover::ResumeMode::Auto
        && backend != Backend::Claude
    {
        return Some(format!(
            "`--resume-mode` applies only to the Claude harness, not {}",
            backend.settings_name()
        ));
    }
    if let Some(index) = args.continue_index.filter(|&index| index > 0) {
        match backend {
            Backend::Codex | Backend::OpenCode | Backend::Crush => {
                return Some(format!(
                    "`-c {index}` is not supported on the {} harness; use `-c` / `--last` for the most recent session or `--resume=<session>`",
                    backend.settings_name()
                ));
            }
            Backend::Claude
                if args.prompt.is_some()
                    || args.message.is_some()
                    || !matches!(args.command, None | Some(Command::Run)) =>
            {
                return Some(format!(
                    "`-c {index}` with an index > 0 is only supported for interactive `clud -c N`; use `-c` / `--last` or `--resume=<session>`"
                ));
            }
            Backend::Claude | Backend::DeepSeek | Backend::Antigravity => {}
        }
    }
    if matches!(backend, Backend::Antigravity)
        && args.command.is_some()
        && (wants_continue_last(args) || args.resume.is_some())
    {
        return Some(
            "Antigravity cannot combine `-c` / `--last` / `--resume` with a clud workflow subcommand"
                .to_string(),
        );
    }
    if matches!(backend, Backend::Claude)
        && matches!(args.resume, Some(None))
        && (args.prompt.is_some()
            || matches!(
                args.command,
                Some(
                    Command::Do { .. }
                        | Command::Grind { .. }
                        | Command::Up { .. }
                        | Command::Rebase
                        | Command::Fix { .. }
                        | Command::Video(_)
                )
            ))
    {
        return Some(
            "`--resume` without a session cannot be combined with `-p` or a built-in prompt subcommand on Claude; use `--continue` / `--last` or pass `--resume=<session>`"
                .to_string(),
        );
    }
    if matches!(backend, Backend::Codex)
        && has_noninteractive_prompt(args, backend)
        && matches!(args.resume, Some(None))
    {
        return Some(
            "`--resume` without a session cannot run headlessly with Codex; use `--continue` / `--last` or pass `--resume=<session>`"
                .to_string(),
        );
    }
    None
}

fn wants_continue_last(args: &Args) -> bool {
    args.continue_session || args.last
}

fn push_claude_continuation_args(cmd: &mut Vec<String>, args: &Args) {
    let eligible = matches!(
        args.command,
        None | Some(
            Command::Run
                | Command::Do { .. }
                | Command::Up { .. }
                | Command::Rebase
                | Command::Fix { .. }
                | Command::Grind { .. }
                | Command::Video(_)
        )
    );
    if !eligible {
        return;
    }
    if wants_continue_last(args) {
        cmd.push("--continue".to_string());
    }
    if let Some(ref resume) = args.resume {
        cmd.push("--resume".to_string());
        if let Some(ref term) = resume {
            cmd.push(term.clone());
        }
    }
}

pub fn has_noninteractive_prompt(args: &Args, backend: Backend) -> bool {
    if args.prompt.is_some() {
        return true;
    }
    match &args.command {
        Some(Command::Loop(_)) => true,
        Some(Command::Grind { .. }) | Some(Command::Video(_)) => false,
        Some(Command::Do { target }) => {
            target
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
                && matches!(
                    backend,
                    Backend::DeepSeek | Backend::OpenCode | Backend::Crush
                )
        }
        Some(Command::Up { .. }) | Some(Command::Rebase) | Some(Command::Fix { .. }) => {
            !matches!(backend, Backend::Codex)
        }
        Some(Command::Run) | None if backend == Backend::Antigravity => {
            !crate::antigravity_cli::is_interactive_session_command(args)
        }
        _ => false,
    }
}

/// True when this launch routes a non-Claude model provider through the Claude
/// harness. Codex and DeepSeek both fit this pattern: the model driving the
/// harness is not Claude, and the harness offers it an `EnterPlanMode` tool
/// whose description instructs it to reach for plan mode *proactively* on any
/// non-trivial implementation ask. The result is unrequested planning sessions
/// in the middle of ordinary questions, so plan mode is stripped here
/// regardless of `--unattended` — the interactive case is precisely where it
/// was biting.
///
/// Deliberately narrow: a plain `clud` (Claude provider, Claude harness) keeps
/// plan mode, and `AskUserQuestion` is never touched by this rule.
///
/// Kimi (#937 Phase 3) is deliberately **not** listed here. #936's
/// "Decisions" section is explicit: "Do not copy DeepSeek-specific plan-mode
/// suppression without Kimi-specific failing evidence." `matches!` is not
/// compiler-exhaustive over `ModelProvider`, so adding a new provider here
/// is a silent choice, not a forced one -- see
/// `command::tests::test_kimi_bridge_does_not_suppress_plan_mode`, which
/// pins this omission as deliberate rather than an oversight.
fn is_non_claude_claude_harness_bridge(target: ResolvedLaunchTarget) -> bool {
    target.routing_mode == crate::backend::RoutingMode::Direct
        && matches!(
            target.model_provider,
            ModelProvider::Codex | ModelProvider::DeepSeek
        )
        && matches!(target.effective_harness, Backend::Claude)
}

/// True when this is the Codex-provider / Claude-harness bridge specifically.
fn is_codex_claude_bridge(target: ResolvedLaunchTarget) -> bool {
    target.routing_mode == crate::backend::RoutingMode::Direct
        && matches!(target.model_provider, ModelProvider::Codex)
        && matches!(target.effective_harness, Backend::Claude)
}

/// Claude launches get clud's MCP bridge so the agent can spawn Codex
/// sub-agents. The Codex->Claude bridge is excluded: it already runs on Codex.
fn claude_mcp_bridge_arg(
    backend: Backend,
    target: ResolvedLaunchTarget,
    dry_run: bool,
) -> Option<String> {
    if backend != Backend::Claude || is_codex_claude_bridge(target) {
        return None;
    }
    super::mcp_config::claude_mcp_config_arg(&super::mcp_config::current_exe_dir()?, dry_run)
}

/// The `--mcp-config` tokens of a Claude launch, each server's directive
/// appended to `instructions`.
fn claude_mcp_servers(
    args: &Args,
    target: ResolvedLaunchTarget,
    instructions: &mut String,
) -> Vec<String> {
    let backend = target.effective_harness;
    let mut tokens = Vec::new();
    if let Some(bridge) = claude_mcp_bridge_arg(backend, target, args.dry_run) {
        append_instructions(instructions, super::mcp_config::BOARD_DIRECTIVE);
        tokens.push(bridge);
    }
    let secrets_catalog = (args.allow_secrets && matches!(backend, Backend::Claude))
        .then(crate::secrets_catalog::claude_mcp_config_arg)
        .flatten();
    if let Some(catalog) = secrets_catalog {
        append_instructions(instructions, crate::secrets_catalog::DIRECTIVE);
        tokens.push(catalog);
    }
    if let Some(exe) = computer_use_exe() {
        tokens.extend(computer_use_claude_tokens(args, target, &exe, instructions));
    }
    tokens
}

/// The running `clud`, which serves computer use (`clud computer-use mcp`).
/// `None` in unit tests, which pin exact argv; see `mcp_config::bridge_host`.
fn computer_use_exe() -> Option<std::path::PathBuf> {
    if cfg!(test) {
        return None;
    }
    std::env::current_exe().ok()
}

/// Computer use is on by default only where Claude Code's tool search is
/// certain to defer its tool schemas (the Claude harness on Anthropic's API),
/// and not for a headless one-shot turn: `claude -p` waits for every pending
/// MCP server before its first turn, and a one-shot has no desktop task.
fn computer_use_default_on(args: &Args, target: ResolvedLaunchTarget) -> bool {
    let backend = target.effective_harness;
    let headless_one_shot = has_noninteractive_prompt(args, backend)
        && !matches!(
            args.command,
            Some(Command::Loop(_)) | Some(Command::Grind { .. })
        );
    backend == Backend::Claude
        && target.routing_mode == crate::backend::RoutingMode::Direct
        && target.model_provider == ModelProvider::Claude
        && !headless_one_shot
}

/// Whether this launch registers the `cua` MCP server at all, for the
/// launch-time driver preflight (DD-249). Mirrors
/// [`computer_use_claude_tokens`] and [`computer_use_codex_overrides`].
pub fn computer_use_registered(args: &Args, target: ResolvedLaunchTarget) -> bool {
    match target.effective_harness {
        Backend::Claude => crate::computer_use::registered_for(
            computer_use_default_on(args, target),
            args.computer_use,
            args.no_computer_use,
        ),
        Backend::Codex => {
            crate::computer_use::registered_for(false, args.computer_use, args.no_computer_use)
        }
        _ => false,
    }
}

/// The `cua` server and its allow rule for a Claude launch (DD-233).
pub(super) fn computer_use_claude_tokens(
    args: &Args,
    target: ResolvedLaunchTarget,
    exe: &Path,
    instructions: &mut String,
) -> Vec<String> {
    let wanted = crate::computer_use::registered_for(
        computer_use_default_on(args, target),
        args.computer_use,
        args.no_computer_use,
    );
    if target.effective_harness != Backend::Claude || !wanted {
        return Vec::new();
    }
    append_instructions(instructions, crate::computer_use::DIRECTIVE);
    let mode = crate::computer_use::PermissionMode::for_launch(args.safe);
    vec![
        crate::computer_use::claude_mcp_config_arg(exe, mode),
        crate::computer_use::claude_allowed_tools_arg(),
    ]
}

/// `-c` overrides registering the `cua` server on a Codex launch; only on
/// request (`--computer-use`), since Codex loads every tool schema.
pub(super) fn computer_use_codex_overrides(
    args: &Args,
    exe: Option<&Path>,
    instructions: &mut String,
) -> Vec<String> {
    let Some(exe) = exe else {
        return Vec::new();
    };
    if !crate::computer_use::registered_for(false, args.computer_use, args.no_computer_use) {
        return Vec::new();
    }
    let mode = crate::computer_use::PermissionMode::for_launch(args.safe);
    append_instructions(instructions, crate::computer_use::DIRECTIVE);
    crate::computer_use::codex_config_overrides(exe, mode)
        .into_iter()
        .flat_map(|value| ["-c".to_string(), value])
        .collect()
}

/// The [`super::mcp_config::bridge_missing_notice`] for a Claude or Antigravity
/// launch that would otherwise register the bridge.
pub fn mcp_bridge_missing_notice(backend: Backend, target: ResolvedLaunchTarget) -> Option<String> {
    if backend == Backend::Antigravity {
        return crate::antigravity_cli::mcp::host_bridge_missing_notice();
    }
    if backend != Backend::Claude || is_codex_claude_bridge(target) {
        return None;
    }
    super::mcp_config::bridge_missing_notice(&super::mcp_config::current_exe_dir()?)
}

pub fn bridge_suppresses_plan_mode(args: &Args, target: ResolvedLaunchTarget) -> bool {
    !args.allow_plan_mode && is_non_claude_claude_harness_bridge(target)
}

/// Green, stderr, TTY-only notice announcing the [`bridge_suppresses_plan_mode`]
/// suppression and how to undo it. Mirrors
/// [`crate::backend::saved_harness_override_notice`]: suppressed when stderr is
/// not a terminal or the caller wants structured output, so machine-readable
/// stderr stays clean.
pub fn plan_mode_suppression_notice(
    args: &Args,
    target: ResolvedLaunchTarget,
    stderr_is_terminal: bool,
    structured_output: bool,
) -> Option<String> {
    if structured_output || !stderr_is_terminal || !bridge_suppresses_plan_mode(args, target) {
        return None;
    }
    Some(
        "\x1b[32m[clud] Plan mode disabled on the non-Claude bridge \
         (the model can otherwise enter it unprompted). \
         Override with --allow-plan-mode\x1b[0m"
            .to_string(),
    )
}

pub fn build_launch_plan(args: &Args, backend: Backend, backend_path: &str) -> LaunchPlan {
    let target = ResolvedLaunchTarget {
        routing_mode: crate::backend::RoutingMode::Direct,
        model_provider: backend.as_model_provider(),
        requested_harness: HarnessSelection::Default,
        effective_harness: backend,
        provider_source: PreferenceSource::BuiltInDefault,
        harness_source: PreferenceSource::BuiltInDefault,
    };
    build_launch_plan_for_target(args, target, backend_path)
}

pub fn build_launch_plan_for_target(
    args: &Args,
    target: ResolvedLaunchTarget,
    backend_path: &str,
) -> LaunchPlan {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut plan = build_launch_plan_for_target_at(args, target, backend_path, &cwd);
    if let Some(verification) = plan
        .loop_markers
        .as_mut()
        .and_then(|markers| markers.verification.as_mut())
    {
        verification.command = build_loop_verifier_command(args, target, backend_path, &cwd);
    }
    plan
}

fn build_loop_verifier_command(
    args: &Args,
    target: ResolvedLaunchTarget,
    backend_path: &str,
    cwd: &Path,
) -> Vec<String> {
    let mut judge = args.clone();
    judge.command = None;
    judge.prompt = Some(String::new());
    judge.message = None;
    judge.continue_session = false;
    judge.last = false;
    judge.continue_index = None;
    judge.resume = None;
    judge.session_recovery_file = None;
    judge.pty = false;
    judge.subprocess = true;
    judge.passthrough.clear();
    judge.no_land = true;
    judge.safe = true;
    judge.unattended = true;
    judge.allow_secrets = false;
    judge.computer_use = false;
    judge.no_computer_use = true;
    let mut plan = build_launch_plan_for_target_at(&judge, target, backend_path, cwd);
    if plan.backend == Backend::Antigravity {
        // `runner_loop_verification::verify_claim` replaces `command.last_mut()`
        // when it is empty; place `--output-format stream-json` before `--print ""`
        // so the empty prompt slot stays at the tail of argv.
        if let Some(print_pos) = plan.command.iter().position(|arg| arg == "--print") {
            let prompt_empty = plan
                .command
                .get(print_pos + 1)
                .is_some_and(String::is_empty);
            if prompt_empty {
                plan.command.drain(print_pos..print_pos + 2);
                plan.command.push("--print".to_string());
                plan.command.push(String::new());
            }
        }
        return plan.command;
    }
    if !plan.prompt_summary {
        crate::prompt_output::configure_command(&mut plan.command, plan.backend, &[]);
    }
    let extra: &[&str] = match plan.backend {
        Backend::Codex => &["--sandbox", "read-only"],
        Backend::DeepSeek => &["--json"],
        Backend::Claude | Backend::OpenCode | Backend::Antigravity | Backend::Crush => &[],
    };
    let index = plan.command.len() - 1;
    plan.command
        .splice(index..index, extra.iter().map(|arg| (*arg).to_owned()));
    plan.command
}

fn add_loop_stream_flags(cmd: &mut Vec<String>, markers: Option<&mut LoopMarkers>) {
    let Some(index) = cmd.iter().position(|arg| arg == "-p") else {
        return;
    };
    let flags = ["--output-format", "stream-json", "--verbose"];
    if let Some(verification) = markers.and_then(|markers| markers.verification.as_mut()) {
        verification.worker_prompt_index += flags.len();
    }
    cmd.splice(index..index, flags.map(str::to_owned));
}

/// Build one daemon-owned headless turn through the canonical launch builder.
/// Codex's interactive `resume` and headless `exec resume` grammars differ,
/// so this cannot be represented by CLI `--resume` alone.
pub(crate) fn build_headless_turn_plan(
    args: &Args,
    target: ResolvedLaunchTarget,
    backend_path: &str,
    request: &HeadlessTurnRequest,
) -> Result<LaunchPlan, String> {
    if !request.cwd.is_absolute() {
        return Err("headless turn cwd must be absolute".to_string());
    }
    let backend = target.effective_harness;
    if !matches!(backend, Backend::Claude | Backend::Codex) {
        return Err(format!(
            "headless sessions support only Claude or Codex, not {}",
            backend.executable_name()
        ));
    }
    let mut turn_args = args.clone();
    turn_args.command = None;
    turn_args.prompt = Some(request.message.clone());
    turn_args.message = None;
    turn_args.continue_session = false;
    turn_args.last = false;
    turn_args.continue_index = None;
    turn_args.resume = None;
    turn_args.session_recovery_file = None;
    turn_args.pty = false;
    turn_args.subprocess = true;
    turn_args.passthrough.clear();

    let mut plan = build_launch_plan_for_target_at(&turn_args, target, backend_path, &request.cwd);
    if plan.prompt_summary {
        crate::prompt_output::remove_auto_flags(&mut plan.command, backend);
    }
    if backend == Backend::Claude {
        // A subagent inside this turn needs clud's SubagentStart line to get
        // its own board id; the foreground launch adds it through its settings
        // file, which a daemon turn never builds (#3123).
        let fragment = crate::clud_hooks_compile::subagent_board_hooks_fragment();
        insert_before_prompt(
            &mut plan.command,
            ["--settings".to_string(), fragment.to_string()],
        )?;
    }
    match (backend, &request.session) {
        (Backend::Claude, HeadlessSession::Initial { claude_session_id }) => {
            let id = claude_session_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| "initial Claude turn requires a session id".to_string())?;
            insert_claude_headless_flags(&mut plan.command, "--session-id", id)?;
        }
        (
            Backend::Claude,
            HeadlessSession::Resume {
                provider_session_id,
            },
        ) => {
            require_provider_id(provider_session_id)?;
            insert_claude_headless_flags(&mut plan.command, "--resume", provider_session_id)?;
        }
        (Backend::Codex, HeadlessSession::Initial { claude_session_id }) => {
            if claude_session_id.is_some() {
                return Err("initial Codex turn must not carry a Claude session id".to_string());
            }
            insert_codex_headless_flags(&mut plan.command, None)?;
        }
        (
            Backend::Codex,
            HeadlessSession::Resume {
                provider_session_id,
            },
        ) => {
            require_provider_id(provider_session_id)?;
            insert_codex_headless_flags(&mut plan.command, Some(provider_session_id))?;
        }
        _ => unreachable!("only Claude and Codex were accepted above"),
    }
    // This flag means the foreground renderer owns the stream; daemon callers
    // keep raw JSONL for event storage instead.
    plan.stream_json_progress = false;
    plan.prompt_summary = false;
    plan.launch_mode = LaunchMode::Subprocess;
    // Daemon-managed headless turns must never inherit an ambient
    // CLUD_RESURRECT_TOKEN from the daemon process environment (#3301).
    plan.resurrect_token = args
        .resurrect_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    Ok(plan)
}

/// Insert `args` just before the `-p` prompt flag.
fn insert_before_prompt<const N: usize>(
    command: &mut Vec<String>,
    args: [String; N],
) -> Result<(), String> {
    let prompt_index = command
        .iter()
        .position(|arg| arg == "-p")
        .ok_or_else(|| "Claude headless plan is missing -p".to_string())?;
    command.splice(prompt_index..prompt_index, args);
    Ok(())
}

fn require_provider_id(id: &str) -> Result<(), String> {
    (!id.is_empty())
        .then_some(())
        .ok_or_else(|| "resumed headless turn requires a provider session id".to_string())
}

fn insert_claude_headless_flags(
    command: &mut Vec<String>,
    identity_flag: &str,
    session_id: &str,
) -> Result<(), String> {
    let prompt_index = command
        .iter()
        .position(|arg| arg == "-p")
        .ok_or_else(|| "Claude headless plan is missing -p".to_string())?;
    command.splice(
        prompt_index..prompt_index,
        [
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
            identity_flag.to_string(),
            session_id.to_string(),
        ],
    );
    Ok(())
}

fn insert_codex_headless_flags(
    command: &mut Vec<String>,
    session_id: Option<&str>,
) -> Result<(), String> {
    let exec_index = command
        .iter()
        .position(|arg| arg == "exec")
        .ok_or_else(|| "Codex headless plan is missing exec".to_string())?;
    let mut flags = Vec::new();
    if session_id.is_some() {
        flags.push("resume".to_string());
    }
    flags.push("--json".to_string());
    if let Some(id) = session_id {
        flags.push(id.to_string());
    }
    command.splice(exec_index + 1..exec_index + 1, flags);
    Ok(())
}

#[cfg(test)]
pub(crate) fn build_launch_plan_at(
    args: &Args,
    backend: Backend,
    backend_path: &str,
    cwd: &Path,
) -> LaunchPlan {
    let target = ResolvedLaunchTarget {
        routing_mode: crate::backend::RoutingMode::Direct,
        model_provider: backend.as_model_provider(),
        requested_harness: HarnessSelection::Default,
        effective_harness: backend,
        provider_source: PreferenceSource::BuiltInDefault,
        harness_source: PreferenceSource::BuiltInDefault,
    };
    build_launch_plan_for_target_at(args, target, backend_path, cwd)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LandBias {
    Merge,
    Pr,
    Off,
}

/// #2570: when the land bias resolves to Merge, [`land_instructions`] already
/// appends [`super::do_prompt::LAND_CONTRACT`] to the appended system prompt.
/// `do_procedure` embeds the same contract text, so this drops that copy
/// (with the blank line that separated it) instead of shipping ~1.6 KB twice
/// on every request of the session. Pr and Off biases append different, or no,
/// text, so the procedure's copy stays.
fn strip_duplicate_land_contract(procedure: String, land: &str) -> String {
    if land != super::do_prompt::LAND_CONTRACT {
        return procedure;
    }
    let separated = format!("{}\n\n", super::do_prompt::LAND_CONTRACT);
    match procedure.contains(&separated) {
        true => procedure.replace(&separated, ""),
        false => procedure.replace(super::do_prompt::LAND_CONTRACT, ""),
    }
}

fn resolve_land_bias(no_land: bool, env: Option<&str>, setting: Option<&str>) -> LandBias {
    if no_land {
        return LandBias::Off;
    }
    match env.or(setting).unwrap_or("merge") {
        "merge" => LandBias::Merge,
        "pr" => LandBias::Pr,
        _ => LandBias::Off,
    }
}

fn land_instructions(args: &Args) -> &'static str {
    let setting = crate::home::user_home()
        .map(|home| crate::clud_settings::load_land_bias_at(&home))
        .unwrap_or(Ok(None))
        .unwrap_or_else(|_| Some(String::new()));
    let env =
        std::env::var_os("CLUD_LAND_BIAS").map(|value| value.into_string().unwrap_or_default());
    land_instructions_for(resolve_land_bias(
        args.no_land,
        env.as_deref(),
        setting.as_deref(),
    ))
}

fn land_instructions_for(bias: LandBias) -> &'static str {
    match bias {
        LandBias::Merge => super::do_prompt::LAND_CONTRACT,
        LandBias::Pr => super::do_prompt::PR_CONTRACT,
        LandBias::Off => "",
    }
}

/// Claude Code's artifact family. `Artifact` alone is 58.7 KiB of the 122.8 KiB
/// per-request tool payload (21.6 KiB description plus a 37.1 KiB schema that
/// repeats it) and its two companions add another 30 KiB when Claude offers
/// them; the fleet called `Artifact` six times in seven days and neither
/// companion once. `--artifact-tool` restores the family (#2233).
pub(super) const CLAUDE_ARTIFACT_TOOLS: &[&str] = &["Artifact", "ArtifactData", "ArtifactComments"];

/// Claude Code tools that serve its own product surfaces rather than the task:
/// feedback to Anthropic, code-review findings for its host UI, the design
/// canvas, phone push, and remote control. Each one rides on EVERY request as a
/// full tool definition, and each measured zero calls across 603 local sessions
/// / 7 days of transcripts (feedback: 19 calls, the rest: none) — a pure
/// per-request schema tax on a fleet that cannot use them. `--product-tools`
/// restores them. Deliberately NOT here: `Workflow` and `ScheduleWakeup`, which
/// `clud grind` and `clud loop` drive, and `ListAgents`, which names the peers
/// `SendMessage` addresses.
pub(super) const CLAUDE_PRODUCT_TOOLS: &[&str] = &[
    "SendFeedback",
    "ReportFindings",
    "DesignSync",
    "PushNotification",
    "RemoteTrigger",
];

/// Claude Code tools that only mean something inside a harness-driven loop.
/// `ScheduleWakeup` exists to pace `/loop` dynamic mode, and `Workflow` may only
/// be called after the user explicitly opts into multi-agent orchestration
/// ("ultracode"). A headless one-shot turn (`clud -p …`) has neither: no
/// `/loop` exists to pace and no user is present to opt in, so both are 17.2 KiB
/// of tool definition on every request with no reachable behaviour — the
/// measured shape of 30 of 50 recent one-shot sessions. `clud loop` and
/// `clud grind` keep them; they are the runs that drive `/loop` and `/grind`.
pub(super) const CLAUDE_HEADLESS_UNUSED_TOOLS: &[&str] = &["Workflow", "ScheduleWakeup"];

/// Claude Code's built-in `general-purpose` subagent is the second-largest
/// tool payload clud sends: 27,930 B per subagent request after the artifact
/// and product strips (#2660, #2666), of which `Agent` is 8,763 B and
/// `ListAgents` 2,081 B. `Agent` is the subagent's own handle for spawning a
/// nested subagent, and over 7 days of local transcripts 702 subagent
/// sidechains made ~22,000 tool calls and reached for it 19 times (0.09 %),
/// while 6,594 subagent requests in the last 24 h each re-sent the definition.
/// `ListAgents` names the peers `SendMessage` addresses, and `SendMessage` is
/// not in the subagent payload at all, so in a subagent it is dead weight.
///
/// `--disallowedTools` cannot reach this: Claude Code builds a subagent's list
/// from its agent definition, not from the parent's strip, which is why
/// `Artifact`-free parents still paid 83,800 B per subagent request before
/// #2660. `--agents` replaces the built-in definition, so clud declares its own
/// `general-purpose` here: Read, Bash, Edit, Write, Skill, plus `ToolSearch` so
/// the deferred WebFetch/WebSearch/TaskStop tools stay reachable. `TaskStop` is
/// how a subagent stops a task it started with `Bash`'s `run_in_background`
/// (#3704). An explicit `tools`
/// list also bounds what `ToolSearch` can find, so MCP tools are reachable only
/// when named here. The agent board tools (`mcp__clud__board_*`) are, so a
/// subagent can claim its worktree and talk to its parent (#3123). Measured through clud 2.1.319: 27,930 B -> 17,082 B
/// per subagent request (−38.8 %), and 83,800 B -> 17,082 B (−79.6 %) for the
/// sessions still running a pre-#2660 build. `--builtin-subagents` keeps
/// Claude Code's definition, including nested `Agent` (#2233).
pub(super) const CLAUDE_WORKER_AGENT: &str = concat!(
    r#"{"general-purpose":{"description":"General-purpose agent for researching complex "#,
    r#"questions, searching for code, and executing multi-step tasks.","prompt":"You are an "#,
    r#"agent for Claude Code. Given the task, use the tools available to complete it fully: "#,
    r#"search broadly when you do not know where something lives and use Read for a known "#,
    r#"path, prefer editing an existing file over creating one, do not create documentation "#,
    r#"unless asked. Report a concise result to the caller: what was done, the file:line "#,
    r#"evidence, and what remains.","tools":["Read","Bash","Edit","Write","Skill","ToolSearch","#,
    r#""WebFetch","WebSearch","TaskStop","mcp__clud__board_whoami","mcp__clud__board_status","#,
    r#""mcp__clud__board_read","mcp__clud__board_post","mcp__clud__board_repos","#,
    r#""mcp__clud__board_agents"]}}"#,
);

/// The patterns clud's command hooks refuse most often, stated before the
/// agent tries them: a refused call still costs a full round trip (#2354).
/// The last sentence makes the masked prompt the one way any agent gets a
/// password; the `sudo-prompt` rule refuses plain `sudo`
/// (`docs/architecture/secret-catalog.md#sudo`).
pub(super) const TOOL_CALL_RULES: &str = "Tool-call rules clud enforces (a refused call is a wasted round trip): never wait with a while/until/sleep loop, `watch` or `tail -f`, in Bash or Monitor; use run_in_background and its completion notification, or a tool with its own deadline (pr_merge_watch, clud ci). Prefer `(cd DIR && CMD)` or absolute paths over a bare `cd`. Run one GitHub mutation (push, PR create, merge, issue or API write) per call. Passwords: when a command needs sudo, run `clud sudo -- <cmd>` (masked desktop prompt, same call; plain `sudo` is refused); for any other password or token use `clud secret`. Never ask for a password in chat or tell the user to run the command themselves.";

/// Codex-native counterpart of [`TOOL_CALL_RULES`] (#3276): names Codex's
/// `exec_command` + `write_stdin` instead of Claude-only `Monitor` /
/// `run_in_background`.
pub(super) const CODEX_TOOL_CALL_RULES: &str = "Tool-call rules clud enforces (a refused call is a wasted round trip): never wait with a while/until/sleep loop, `watch` or `tail -f`; use a persistent `exec_command` session polled via `write_stdin` with empty input, or a tool with its own deadline (pr_merge_watch, clud ci). Prefer `(cd DIR && CMD)` or absolute paths over a bare `cd`. Run one GitHub mutation (push, PR create, merge, issue or API write) per call. Passwords: when a command needs sudo, run `clud sudo -- <cmd>` (masked desktop prompt, same call; plain `sudo` is refused); for any other password or token use `clud secret`. Never ask for a password in chat or tell the user to run the command themselves.";

/// Bounded diagnostics for the two reads agents repeat most: whole GitHub
/// threads and whole noisy test logs. Both bundled tools keep the complete
/// data in a private artifact and print a byte-capped view, so the same
/// guidance applies to every backend and to both loop and one-shot runs
/// (#2233). Before this it reached only `--codex loop`, so a Claude agent
/// looking at a busy issue fell back to `gh issue view --json body,comments`
/// and paid for every comment body in raw JSON (#2413).
pub(super) const BOUNDED_DIAGNOSTIC_ROUTING: &str = "For large GitHub issue discussions, use `clud tool run github/issue_context.py -- --repo OWNER/REPO --issue N`; for a pull request with many reviews or review comments, use `clud tool run github/pr_context.py -- --repo OWNER/REPO --pr N` instead of `gh pr view --json reviews,comments` or `gh issue view --json body,comments`; follow each snapshot's continuation and refresh explicitly. If unavailable, use a bounded read and preserve access to the full issue. For noisy local test runs, use `clud tool run diagnostics/test_report.py -- -- <test command>` to keep a bounded report and private full-output artifact; inspect the artifact with its continuation. If unavailable, retain a bounded failure-focused fallback and preserve the command status.";

/// Read-hunting is the probe's largest remaining context cost: agents `cat` or
/// `sed -n`-slice a file they have not mapped, miss the symbol, and slice again.
/// `code/outline.py` and `code/ast_grep.py` already ship in BUNDLED_TOOLS but
/// only the `/grind` agent docs mention them, so plain `clud -p` and `clud loop`
/// never learn they exist (#2233).
pub(super) const BOUNDED_READ_ROUTING: &str = "Before reading a source file you have not mapped, outline it with `clud tool run code/outline.py -- <file>` (every definition and heading with its line range; ~2.7 KB for a 2,100-line Python file) and then read only that range in one call with `clud tool run code/slice.py <file> --lines A-B [--lines C-D]` (line-numbered, merged overlaps, byte-capped, with a footer naming the line to continue from); never re-read a range you already have. Use `clud tool run code/ast_grep.py --` for a structural search. Do not `cat` a large file whole, and do not hunt one symbol through repeated `sed -n` slices or offset reads: each miss is a round trip that every later request re-sends. Read a file whole only when it is small or every line matters.";

/// The fleet's most repeated probe is a git-state poll. Over seven days of
/// local transcripts the fleet made 25,182 git-probe calls that returned
/// 35.6 MB of results (`git log`/`show` 55 %, `git status` 21 %, a
/// `fetch`+`status`/`log` chain 13 %, a bare `fetch`/`pull` 11 %), and only 56
/// of them (0.1 %) went through the bundled `git/state.py` that already
/// answers the whole question in one call — the tool was documented in the
/// `/grind` agent docs only, so plain `clud -p` and `clud loop` agents never
/// learned it existed (#2233). `git` is the probe's largest category (16.4 % of
/// 928 MB of exposure on 2026-11-07). The guidance is one-shot/grind only: an
/// interactive session keeps the shorter prompt and decides for itself.
pub(super) const GIT_STATE_ROUTING: &str = "To learn a checkout's git state make ONE call to `clud tool run git/state.py` — branch, upstream ahead/behind, changed paths, recent commits, stashes and worktrees, every list bounded — instead of chaining `git status`, `git branch`, `git log`, `git stash list` or `git worktree list`; run `git fetch -q` first when the question is what landed upstream, and add `--all` only when a full list matters. For a review, pin the range with `clud tool run git/review_range.py` before reading any file, then `git show --stat <sha>`, never `git log -p`.";

/// One bounded line per pull request (#2233). A status sweep is otherwise a
/// shell loop of `gh pr view --json state,mergeStateStatus` plus
/// `gh pr checks | grep fail` for every PR, and the JSON rollup of even a
/// passing PR is thousands of bytes that every later request re-sends.
pub(super) const PR_STATUS_ROUTING: &str = "For the state and CI of one or more pull requests make ONE call to `clud tool run github/pr_status.py -- --repo OWNER/REPO --pr 42 43 44`: one bounded line per PR with state, draft, merge state, review decision, green/total checks and the NAMES of the failing ones, never a `statusCheckRollup` body. Use it instead of a `for p in ...; do gh pr view $p --json state,mergeStateStatus; gh pr checks $p | grep fail; done` sweep, which spends two `gh` calls per PR per sweep, and instead of `gh pr view --json statusCheckRollup`. It reads once and does not poll: waiting on a PR is still `github/pr_merge_watch.py`.";

fn append_instructions(target: &mut String, text: &str) {
    if !text.is_empty() {
        if !target.is_empty() {
            // Literal newlines break argv forwarding through Windows .cmd wrappers.
            target.push(' ');
        }
        target.push_str(text);
    }
}

fn merge_claude_append_prompt(args: &Args) -> (String, Vec<String>) {
    let passthrough = &args.passthrough;
    let mut prompt = if args.unsafe_mode {
        String::new()
    } else {
        crate::deletion_rules::generated().instructions
    };
    if let Some(reference) = &args.optional_context {
        append_instructions(&mut prompt, reference);
    }
    let mut remaining = Vec::new();
    let mut index = 0;
    while index < passthrough.len() {
        let argument = &passthrough[index];
        let value = if argument == "--append-system-prompt" {
            passthrough.get(index + 1).map(String::as_str)
        } else {
            argument.strip_prefix("--append-system-prompt=")
        };
        if let Some(value) = value {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(value);
            index += if argument == "--append-system-prompt" {
                2
            } else {
                1
            };
        } else {
            remaining.push(argument.clone());
            index += 1;
        }
    }
    (prompt, remaining)
}

fn take_codex_developer_instructions(passthrough: &mut Vec<String>) -> Option<String> {
    let parse = |value: &str| {
        value
            .strip_prefix("developer_instructions=")
            .and_then(parse_codex_instruction_override)
    };
    let mut found = None;
    let mut index = 0;
    while index < passthrough.len() {
        // Codex takes `-c <kv>`, `--config <kv>` and `--config=<kv>` (#1901).
        let (value, width) = match passthrough[index].as_str() {
            "-c" | "--config" => (passthrough.get(index + 1).and_then(|v| parse(v)), 2),
            arg => (arg.strip_prefix("--config=").and_then(parse), 1),
        };
        if let Some(value) = value {
            found = Some(value);
            passthrough.drain(index..index + width);
        } else {
            index += 1;
        }
    }
    found
}

fn configured_codex_instructions(
    args: &Args,
    cwd: &Path,
    explicit: Option<String>,
) -> (String, bool) {
    let existing = explicit.or_else(|| existing_codex_instructions(args, cwd));
    let has_existing = existing.is_some();
    let mut instructions = existing.unwrap_or_default();
    if let Some(reference) = &args.optional_context {
        append_instructions(&mut instructions, reference);
    }
    (instructions, has_existing)
}

fn parse_codex_instruction_override(raw: &str) -> Option<String> {
    crate::toml_value::parse_value(raw)
        .as_ref()
        .and_then(crate::toml_value::as_str)
        .map(str::to_string)
}

struct AntigravityCommandSpec {
    cmd: Vec<String>,
    iterations: u32,
    repeat_schedule: Option<RepeatSchedule>,
    loop_interval_secs: Option<u64>,
    task_summary: Option<String>,
    loop_markers: Option<LoopMarkers>,
}

fn build_antigravity_loop_spec(
    args: &Args,
    options: &crate::args::LoopArgs,
    backend_path: &str,
    cwd: &Path,
) -> AntigravityCommandSpec {
    let git_root = git_root_from(cwd);
    let repeat_interval_secs = options
        .repeat
        .as_deref()
        .map(parse_repeat_interval)
        .transpose()
        .unwrap_or_else(|err| {
            eprintln!("error: invalid --repeat value: {err}");
            std::process::exit(1);
        });
    let repeat_schedule =
        repeat_interval_secs.map(|interval_secs| RepeatSchedule { interval_secs });
    let loop_interval_secs = crate::loop_interval::parse_or_exit(options.interval.as_deref());
    let use_done_markers =
        options.done.is_some() || (!options.no_done && repeat_schedule.is_none());
    let marker_paths =
        use_done_markers.then(|| resolve_marker_paths(cwd, &git_root, options.done.as_deref()));
    let (cmd, task_summary, loop_markers) = if let Some(ref t) = options.task {
        let prompt_text = resolve_loop_task(t, &git_root, options.refresh);
        let task_summary = Some(summarize_task_name(&prompt_text, 50));
        let done_contract = marker_paths.as_ref().map_or_else(String::new, |markers| {
            marker_contract(markers, options.min_iterations)
        });
        let message_contract = if marker_paths.is_some() || repeat_schedule.is_none() {
            crate::loop_spec::next_message_contract(&crate::loop_artifacts::next_message_path(
                &git_root,
            ))
        } else {
            String::new()
        };
        let pace = crate::loop_interval::contract_for(loop_interval_secs);
        let final_prompt = format!("{prompt_text}{done_contract}{message_contract}{pace}");
        let argv = crate::antigravity_cli::launch_argv_with_prompt(
            args,
            backend_path,
            Some(&final_prompt),
            None,
        );
        let prompt_index = argv
            .iter()
            .position(|arg| arg == "--print")
            .map(|idx| idx + 1)
            .unwrap_or_else(|| argv.len().saturating_sub(1));
        let loop_markers = marker_paths.map(|paths| {
            launch_markers(
                paths,
                options.min_iterations,
                prompt_text,
                git_root,
                prompt_index,
            )
        });
        (argv, task_summary, loop_markers)
    } else {
        (
            crate::antigravity_cli::launch_argv_for_plan(args, backend_path),
            None,
            None,
        )
    };
    AntigravityCommandSpec {
        cmd,
        iterations: options.loop_count,
        repeat_schedule,
        loop_interval_secs,
        task_summary,
        loop_markers,
    }
}

fn build_antigravity_command_spec(
    args: &Args,
    backend_path: &str,
    cwd: &Path,
) -> AntigravityCommandSpec {
    if let Some(Command::Loop(options)) = &args.command {
        return build_antigravity_loop_spec(args, options, backend_path, cwd);
    }
    let mut task_summary = None;
    let cmd = match &args.command {
        Some(Command::Do { target }) if target.is_some() => {
            let prompt = build_do_prompt(args.do_rendered_prompt.as_deref());
            crate::antigravity_cli::launch_argv_with_prompt(args, backend_path, None, Some(&prompt))
        }
        Some(Command::Grind { url }) => {
            let url = url.as_deref().unwrap_or("");
            task_summary = Some(format!("grind {url}"));
            let prompt = build_grind_prompt(url);
            crate::antigravity_cli::launch_argv_with_prompt(args, backend_path, None, Some(&prompt))
        }
        Some(Command::Fix { url }) => {
            let prompt = build_fix_prompt(url.as_deref());
            crate::antigravity_cli::launch_argv_with_prompt(args, backend_path, Some(&prompt), None)
        }
        Some(Command::Up { message, publish }) => {
            let prompt = build_up_prompt(message.as_deref(), *publish);
            crate::antigravity_cli::launch_argv_with_prompt(args, backend_path, Some(&prompt), None)
        }
        Some(Command::Rebase) => crate::antigravity_cli::launch_argv_with_prompt(
            args,
            backend_path,
            Some(REBASE_PROMPT),
            None,
        ),
        Some(Command::Video(_)) => {
            let home = crate::home::user_home().unwrap_or_default();
            let checkout = crate::video::checkout_dir(&home);
            task_summary = Some("video".to_string());
            let prompt = crate::video::seed_prompt(&checkout);
            crate::antigravity_cli::launch_argv_with_prompt(args, backend_path, None, Some(&prompt))
        }
        _ => crate::antigravity_cli::launch_argv_for_plan(args, backend_path),
    };
    AntigravityCommandSpec {
        cmd,
        iterations: 1,
        repeat_schedule: None,
        loop_interval_secs: None,
        task_summary,
        loop_markers: None,
    }
}

fn build_antigravity_launch_plan(
    args: &Args,
    target: ResolvedLaunchTarget,
    backend_path: &str,
    cwd: &Path,
) -> LaunchPlan {
    let spec = build_antigravity_command_spec(args, backend_path, cwd);
    let headless = has_noninteractive_prompt(args, Backend::Antigravity);
    let launch_mode = crate::backend::resolve_launch_mode(
        args.pty,
        args.subprocess,
        headless,
        crate::session::terminals_are_interactive(),
    );
    let skip_setup = crate::antigravity_cli::skips_launch_setup(&args.passthrough);
    let active_soul = (!skip_setup)
        .then(|| crate::soul::resolve_for_host_launch(Some(cwd), args.no_soul, args.dry_run))
        .flatten();
    let antigravity_overlay =
        (!skip_setup).then(|| crate::antigravity_cli::AntigravityOverlaySpec::from_args(args));
    let mut plan = LaunchPlan {
        unsafe_mode: args.unsafe_mode,
        allow_plan_mode: args.allow_plan_mode,
        command: spec.cmd,
        iterations: spec.iterations,
        backend: Backend::Antigravity,
        routing_mode: target.routing_mode,
        model_provider: Some(target.model_provider),
        requested_harness: Some(target.requested_harness),
        effective_harness: Some(target.effective_harness),
        provider_source: Some(target.provider_source),
        harness_source: Some(target.harness_source),
        launch_mode,
        cwd: Some(cwd.to_string_lossy().to_string()),
        graphics: GraphicsConfig {
            mode: args.graphics,
            image_path: args.graphics_image.clone(),
        },
        repeat_schedule: spec.repeat_schedule,
        loop_interval_secs: spec.loop_interval_secs,
        task_summary: spec.task_summary,
        loop_markers: spec.loop_markers,
        stream_json_progress: false,
        prompt_summary: false,
        soul_env: active_soul
            .as_ref()
            .map(crate::soul::ActiveSoulBundle::env_vars)
            .unwrap_or_default(),
        soul_notice: active_soul.as_ref().map(|s| s.format_notice(false)),
        soul_notice_colored: active_soul.as_ref().map(|s| s.format_notice(true)),
        soul: active_soul
            .as_ref()
            .map(crate::soul::ActiveSoulBundle::summary),
        codex_model: None,
        model_selection: None,
        failover: None,
        failover_allow_metered: false,
        allowed_models: Vec::new(),
        provider_only: Vec::new(),
        zdr: false,
        no_data_collection: false,
        redact_secrets: None,
        coauthor: crate::attribution::resolve_from_env(args.coauthor.as_deref()),
        pinned_from_previous_selection: false,
        route: None,
        antigravity_overlay,
        resurrect_token: crate::resurrect::active_token(args),
        session_recovery_file: None,
    };
    plan.route = Some(crate::route_plan::resolve(
        &plan,
        &crate::route_plan::Ambient::from_process(),
    ));
    plan
}

#[expect(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
)]
fn build_launch_plan_for_target_at(
    args: &Args,
    target: ResolvedLaunchTarget,
    backend_path: &str,
    cwd: &Path,
) -> LaunchPlan {
    let backend = target.effective_harness;
    if backend == Backend::Antigravity {
        return build_antigravity_launch_plan(args, target, backend_path, cwd);
    }
    let mut cmd = vec![backend_path.to_string()];
    let (mut deletion_instructions, mut passthrough) = if backend == Backend::Claude {
        merge_claude_append_prompt(args)
    } else {
        (String::new(), args.passthrough.clone())
    };
    let land = land_instructions(args);
    // Routing toward the bounded diagnostics tools is an agent-mode
    // instruction: a human in an interactive session keeps the shorter
    // prompt and decides for themselves.
    let agent_mode = has_noninteractive_prompt(args, backend)
        || matches!(args.command, Some(Command::Grind { .. }));
    if backend == Backend::Claude {
        append_instructions(&mut deletion_instructions, land);
        append_instructions(&mut deletion_instructions, TOOL_CALL_RULES);
        if agent_mode {
            append_instructions(&mut deletion_instructions, BOUNDED_DIAGNOSTIC_ROUTING);
            append_instructions(&mut deletion_instructions, BOUNDED_READ_ROUTING);
            append_instructions(&mut deletion_instructions, GIT_STATE_ROUTING);
            append_instructions(&mut deletion_instructions, PR_STATUS_ROUTING);
        }
    }
    let codex_passthrough_instructions = (backend == Backend::Codex)
        .then(|| take_codex_developer_instructions(&mut passthrough))
        .flatten();
    let mut iterations = 1u32;
    let mut repeat_schedule: Option<RepeatSchedule> = None;
    let mut loop_interval_secs: Option<u64> = None;
    let mut task_summary: Option<String> = None;
    let model_selection = args.resolved_model_selection.clone().or_else(|| {
        provider_catalog::resolve(
            Some(target.model_provider),
            args.model.as_deref(),
            args.effort.as_deref(),
            args.context_window.as_deref(),
        )
        .ok()
        .flatten()
    });

    let redact_secrets = if args.redact_secrets {
        Some(true)
    } else if args.no_redact_secrets {
        Some(false)
    } else {
        None
    };
    let redaction = crate::secret_redaction::policy::Policy::resolve(
        target.model_provider,
        model_selection
            .as_ref()
            .and_then(|selection| selection.wire_model.as_deref()),
        redact_secrets,
        false,
    );
    let mut target = target;
    if redaction.enabled && backend == Backend::Claude {
        target.routing_mode = crate::backend::RoutingMode::Unified;
    }

    let codex_uses_exec =
        matches!(backend, Backend::Codex) && has_noninteractive_prompt(args, backend);
    let codex_exec_resume =
        codex_uses_exec && (wants_continue_last(args) || matches!(args.resume, Some(Some(_))));
    let codex_uses_resume = matches!(backend, Backend::Codex)
        && !codex_uses_exec
        && (wants_continue_last(args) || args.resume.is_some());
    // A bare `--resume` opens Codex's session picker. It cannot also carry a
    // generated prompt because Codex would parse that first positional as the
    // session id. `main` rejects the combination; this guard keeps direct plan
    // callers safe by preserving the picker and withholding the prompt.
    let seed_interactive_builtin = !(codex_uses_resume && matches!(args.resume, Some(None)));

    crate::opencode_harness::append_launch_args(args, target, model_selection.as_ref(), &mut cmd);
    crate::crush_harness::append_launch_args(args, target, &mut cmd);
    if matches!(backend, Backend::DeepSeek) {
        if has_noninteractive_prompt(args, backend) {
            cmd.extend(["--profile".to_string(), "headless".to_string()]);
        } else if args.passthrough.is_empty() {
            cmd.push("web".to_string());
        }
        // #1829: an OpenRouter launch selects dsh's OpenRouter route through
        // a clud-owned overlay; the runtime writes the file before spawn.
        if let Some(patch) = crate::dsh_harness::plan_patch_path(
            target.model_provider,
            crate::dsh_harness::openrouter_model(model_selection.as_ref()),
        ) {
            cmd.extend(["--patch".to_string(), patch.to_string_lossy().into_owned()]);
        }
    }

    if backend.settings_surface() == crate::backend::SettingsSurface::CodexConfigOverrides {
        for override_value in &args.codex_config_overrides {
            cmd.push("-c".to_string());
            cmd.push(override_value.clone());
        }
        if !codex_reviewer_already_chosen(&args.codex_config_overrides, &passthrough) {
            cmd.push("-c".to_string());
            cmd.push(CODEX_AUTO_REVIEW_CONFIG.to_string());
        }
        if !has_codex_project_doc_fallback_override(&args.codex_config_overrides) {
            if let Some(fallback_config) = codex_project_doc_fallback_config(cwd) {
                cmd.push("-c".to_string());
                cmd.push(fallback_config.to_string());
            }
        }
        if let Some(effort) = model_selection
            .as_ref()
            .and_then(|selection| selection.effort)
        {
            cmd.push("-c".to_string());
            cmd.push(format!("model_reasoning_effort=\"{}\"", effort.as_str()));
        }
    }

    if let (Backend::Claude, Some(Command::Do { target: Some(_) }), true) =
        (backend, &args.command, seed_interactive_builtin)
    {
        // Claude caps the `/goal` condition at 4000 chars (#2372); the full
        // rendered procedure rides in the appended system prompt instead.
        if !deletion_instructions.is_empty() {
            deletion_instructions.push_str("\n\n");
        }
        // #2570: `land` is already in the appended instructions when the bias
        // resolves to Merge. The rendered procedure carries the same contract
        // text, so strip that copy instead of shipping 1.6 KB twice.
        let procedure = strip_duplicate_land_contract(
            do_procedure(args.do_rendered_prompt.as_deref()).to_string(),
            land,
        );
        deletion_instructions.push_str(&procedure);
    }

    let mcp_servers = claude_mcp_servers(args, target, &mut deletion_instructions);
    let active_soul = crate::soul::resolve_for_host_launch(Some(cwd), args.no_soul, args.dry_run);
    let soul_directive = active_soul
        .as_ref()
        .map(crate::soul::ActiveSoulBundle::directive);

    if matches!(backend, Backend::Claude) {
        apply_claude_soul_and_instructions(
            &mut cmd,
            &mut deletion_instructions,
            active_soul.as_ref(),
            soul_directive.as_deref(),
        );
    }

    if codex_uses_exec {
        cmd.push("exec".to_string());
        if codex_exec_resume {
            cmd.push("resume".to_string());
        }
    } else if codex_uses_resume {
        cmd.push("resume".to_string());
    }

    if matches!(backend, Backend::Codex) {
        // Codex resolves session-flag hook trust from the subcommand's config
        // layer. Skip injecting the duplicate `-c hooks.PreToolUse` /
        // `-c hooks.state` overrides when global `CODEX_HOME/hooks.json` +
        // `config.toml` already has an active trusted catch-all `clud-cmd-scan`
        // entry (#3274); keep the `-c` fallback whenever opted out, missing, or
        // untrusted.
        if !crate::codex_cmd_scan_install::has_active_trusted_global_cmd_scan() {
            let scan = "clud-cmd-scan";
            let matcher = CODEX_HOOK_MATCHER;
            cmd.extend(["-c".into(), format!("hooks.PreToolUse=[{{matcher=\"{matcher}\",hooks=[{{type=\"command\",command=\"{scan}\"}}]}}]")]);
            cmd.extend(["-c".into(), format!("hooks.state={{\"/<session-flags>/config.toml:pre_tool_use:0:0\"={{trusted_hash=\"{}\"}}}}", codex_hook_hash(scan))]);
        }
        let (mut instructions, has_user_instructions) =
            configured_codex_instructions(args, cwd, codex_passthrough_instructions);
        cmd.extend(computer_use_codex_overrides(
            args,
            computer_use_exe().as_deref(),
            &mut instructions,
        ));
        // The board bridge, as Claude launches get it (agent-board.md). Not
        // through a Windows batch wrapper (npm's `codex.cmd`): cmd.exe caps
        // a command line at 8191 chars, and the ~1.5 KB of overrides and
        // directive pushed codex's trailing flags past it.
        let board_bridge = if crate::subprocess::argv_is_batch_wrapped(&cmd[..1]) {
            Vec::new()
        } else {
            super::mcp_config::codex_bridge_overrides(args.dry_run)
        };
        let board_registered = !board_bridge.is_empty();
        cmd.extend(board_bridge);
        if board_registered {
            append_instructions(&mut instructions, super::mcp_config::BOARD_DIRECTIVE);
        }
        if let Some(ref directive) = soul_directive {
            append_instructions(&mut instructions, directive);
        }
        if !args.unsafe_mode {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(&crate::deletion_rules::generated().instructions);
        }
        append_instructions(&mut instructions, land);
        append_instructions(&mut instructions, CODEX_TOOL_CALL_RULES);
        if agent_mode {
            append_instructions(&mut instructions, BOUNDED_DIAGNOSTIC_ROUTING);
            append_instructions(&mut instructions, BOUNDED_READ_ROUTING);
            append_instructions(&mut instructions, GIT_STATE_ROUTING);
            append_instructions(&mut instructions, PR_STATUS_ROUTING);
        }
        if !instructions.is_empty() || has_user_instructions {
            cmd.extend([
                "-c".into(),
                format!(
                    "developer_instructions={}",
                    kernal_api::config::quote_toml_string(&instructions)
                ),
            ]);
        }
    }

    if !args.safe {
        match backend {
            Backend::Claude | Backend::Antigravity => {
                cmd.push("--dangerously-skip-permissions".to_string())
            }
            Backend::Codex => cmd.push("--dangerously-bypass-approvals-and-sandbox".to_string()),
            Backend::DeepSeek | Backend::OpenCode | Backend::Crush => {}
        }
    }

    // Four independent rules feed one `--disallowedTools` token:
    //
    // 1. `clud loop` is unattended by definition; `--unattended` extends the
    //    same policy to any other launch. Strip both tools that park a run on
    //    a human. `--dangerously-skip-permissions` does not cover these; the
    //    model reaches for them on its own, most often at the top of a `/loop`
    //    iteration.
    // 2. Every Claude launch drops the client's product surface: the
    //    artifact family (48% of the tool payload on every request) and the
    //    feedback/design/push/remote tools, none of which the fleet calls.
    // 3. Limit Codex subscription spend on unattended and headless runs.
    //    Interactive sessions need Task (now Agent) for /grind, even when the
    //    user types it after launch. Plan suppression is independent.
    //
    // Emitted as one `=`-bound, comma-separated token on purpose. `claude`
    // declares `--disallowedTools <tools...>` as variadic, so the
    // space-separated spelling eats whatever argv token follows it — including
    // a later `-p <prompt>`, which makes claude exit 0 with no output and no
    // diagnostic. A single token cannot swallow anything, so this stays correct
    // wherever it lands relative to the prompt and to unknown-flag passthrough.
    let is_unattended = args.unattended || matches!(args.command, Some(Command::Loop(_)));
    let has_claude_passthrough_print = matches!(backend, Backend::Claude)
        && passthrough
            .iter()
            .any(|arg| arg == "-p" || arg == "--print");
    let block_subagents = is_codex_claude_bridge(target)
        && (is_unattended
            || has_noninteractive_prompt(args, backend)
            || has_claude_passthrough_print);
    let mut disallowed: Vec<&str> = Vec::new();
    if matches!(backend, Backend::Claude) {
        // Order matters only for stability of the emitted token, which the
        // tests assert on literally.
        if is_unattended || bridge_suppresses_plan_mode(args, target) {
            disallowed.push("EnterPlanMode");
        }
        if block_subagents {
            disallowed.push("Task");
            disallowed.push("Agent");
        }
        if is_unattended {
            disallowed.push("AskUserQuestion");
        }
        // Claude Code's `Artifact` tool costs 58.7 KiB of the 122.8 KiB tool
        // payload on every request (#2233): its description alone is 21.6 KiB
        // and its input schema 37.1 KiB, because the schema repeats the
        // description. Measured over 24 h of local transcripts, Artifact was
        // present in 81 of 105 recorded sessions and the model called it three
        // times. It publishes a page to the Claude account, which no
        // forge-ci fleet run wants. `--artifact-tool` restores the family.
        if !args.artifact_tool {
            disallowed.extend_from_slice(CLAUDE_ARTIFACT_TOOLS);
        }
        // The rest of the product surface (see `CLAUDE_PRODUCT_TOOLS`).
        // Between them these five are another 12.1 KiB of the payload on every
        // request for tools the fleet never calls. `--product-tools` restores
        // them.
        if !args.product_tools {
            disallowed.extend_from_slice(CLAUDE_PRODUCT_TOOLS);
        }
        // A headless one-shot turn has no `/loop` and no user to opt into
        // orchestration, so the tools that serve those (see
        // `CLAUDE_HEADLESS_UNUSED_TOOLS`) are unreachable there. Interactive,
        // `clud loop` and `clud grind` launches keep both.
        let headless_one_shot = agent_mode
            && !matches!(args.command, Some(Command::Loop(_)))
            && !matches!(args.command, Some(Command::Grind { .. }));
        if headless_one_shot {
            disallowed.extend_from_slice(CLAUDE_HEADLESS_UNUSED_TOOLS);
        }
    }
    if !disallowed.is_empty() {
        cmd.push(format!("--disallowedTools={}", disallowed.join(",")));
    }
    // `--disallowedTools` reaches the top-level tool list only: Claude Code
    // builds a subagent's list from its agent definition, so a
    // `general-purpose` subagent kept paying 83.8 KiB of schema per request
    // even while its parent's `Artifact` was stripped above (27.9 KiB once
    // #2660 reached the installed build). Declaring the definition ourselves is
    // the only lever clud has over that payload (see `CLAUDE_WORKER_AGENT`).
    if matches!(backend, Backend::Claude) && !args.builtin_subagents && !block_subagents {
        cmd.push(format!("--agents={}", CLAUDE_WORKER_AGENT));
    }
    cmd.extend(mcp_servers);

    // A Claude-harness gateway must receive its catalog discovery id, not the
    // provider wire id. Claude Code sees and classifies this value before the
    // bridge can rewrite it; handing it `gpt-5.6-sol@low` makes the
    // harness treat a valid 1M model as an unknown 200K model. The bridge owns
    // the `clud-claude-*` namespace and translates it to the wire id at the
    // request boundary.
    let codex_model = codex_model_selection(args, target, model_selection.as_ref());
    let codex_discovery_route = target.model_provider == ModelProvider::Codex
        && target.effective_harness == Backend::Claude;
    let mut emitted_model =
        if target.routing_mode == crate::backend::RoutingMode::Unified || codex_discovery_route {
            gateway_model_selection(model_selection.as_ref()).or_else(|| args.model.clone())
        } else {
            codex_model.clone().or_else(|| {
                model_selection
                    .as_ref()
                    .and_then(|selection| selection.wire_model.clone())
                    .or_else(|| args.model.clone())
            })
        };
    // Claude Code's session effort flag does not accept `none`. Preserve that
    // one provider-native value on the discovery id; the bridge strips it
    // before sending the real model id and effort to OpenAI.
    if codex_discovery_route
        && model_selection
            .as_ref()
            .and_then(|selection| selection.effort)
            == Some(crate::provider_catalog::EffortLevel::None)
    {
        if let Some(model) = emitted_model.as_mut() {
            model.push_str("@none");
        }
    }
    if let Some(emitted) = emitted_model {
        match backend {
            Backend::Claude => {
                cmd.push("--model".to_string());
                cmd.push(emitted);
            }
            Backend::Codex => {
                cmd.push("-m".to_string());
                cmd.push(emitted);
            }
            Backend::DeepSeek | Backend::OpenCode | Backend::Antigravity | Backend::Crush => {}
        }
    }
    // Effort is harness-owned session state and travels independently from
    // the discovered model id. (`none` is the sole exception above because it
    // is not a Claude Code CLI value.)
    if matches!(backend, Backend::Claude) {
        if let Some(effort) = model_selection
            .as_ref()
            .and_then(|selection| selection.effort)
            .filter(|effort| *effort != crate::provider_catalog::EffortLevel::None)
        {
            cmd.push("--effort".to_string());
            cmd.push(effort.as_str().to_string());
        }
    }

    // Codex `resume` selection must precede a generated built-in or exec prompt:
    // `[exec] resume [SESSION_ID] [PROMPT]`. Otherwise Codex mistakes the prompt
    // for the session id. `-c` / `--last` use the explicit `--last` selector.
    if codex_uses_resume || codex_exec_resume {
        if wants_continue_last(args) {
            cmd.push("--last".to_string());
        } else if let Some(Some(session_id)) = &args.resume {
            cmd.push(session_id.clone());
        }
    } else if matches!(backend, Backend::Claude) {
        push_claude_continuation_args(&mut cmd, args);
    }

    let mut loop_markers: Option<LoopMarkers> = None;
    match &args.command {
        Some(Command::Loop(options)) => {
            iterations = options.loop_count;
            let git_root = git_root_from(cwd);
            let repeat_interval_secs = options
                .repeat
                .as_deref()
                .map(parse_repeat_interval)
                .transpose()
                .unwrap_or_else(|err| {
                    eprintln!("error: invalid --repeat value: {err}");
                    std::process::exit(1);
                });
            repeat_schedule =
                repeat_interval_secs.map(|interval_secs| RepeatSchedule { interval_secs });
            loop_interval_secs = crate::loop_interval::parse_or_exit(options.interval.as_deref());
            let use_done_markers =
                options.done.is_some() || (!options.no_done && repeat_schedule.is_none());
            let marker_paths = if use_done_markers {
                Some(resolve_marker_paths(
                    cwd,
                    &git_root,
                    options.done.as_deref(),
                ))
            } else {
                None
            };
            if let Some(ref t) = options.task {
                let prompt_text = resolve_loop_task(t, &git_root, options.refresh);
                task_summary = Some(summarize_task_name(&prompt_text, 50));
                let done_contract = marker_paths.as_ref().map_or_else(String::new, |markers| {
                    marker_contract(markers, options.min_iterations)
                });
                let message_contract = if marker_paths.is_some() || repeat_schedule.is_none() {
                    crate::loop_spec::next_message_contract(
                        &crate::loop_artifacts::next_message_path(&git_root),
                    )
                } else {
                    String::new()
                };
                let pace = crate::loop_interval::contract_for(loop_interval_secs);
                let final_prompt = format!("{prompt_text}{done_contract}{message_contract}{pace}");
                push_prompt(&mut cmd, backend, final_prompt);
                loop_markers = marker_paths.map(|paths| {
                    launch_markers(
                        paths,
                        options.min_iterations,
                        prompt_text,
                        git_root,
                        cmd.len() - 1,
                    )
                });
            }
        }
        Some(Command::Up { message, publish }) => {
            if seed_interactive_builtin {
                let prompt = build_up_prompt(message.as_deref(), *publish);
                push_prompt(&mut cmd, backend, prompt);
            }
        }
        Some(Command::Rebase) => {
            if seed_interactive_builtin {
                push_prompt(&mut cmd, backend, REBASE_PROMPT.to_string());
            }
        }
        Some(Command::Fix { url }) => {
            if seed_interactive_builtin {
                let prompt = build_fix_prompt(url.as_deref());
                push_prompt(&mut cmd, backend, prompt);
            }
        }
        Some(Command::Do { target }) => {
            // `do` runs the `/goal` contract, which drives a long interactive
            // Stop-hook loop. Headless execution hides progress and prevents
            // follow-up input, so both Claude and Codex seed an interactive
            // session. `main` resolves the optional target before plan building.
            if seed_interactive_builtin && target.is_some() {
                let prompt = match (backend, target.as_deref(), args.do_goal.as_deref()) {
                    (Backend::Claude, Some(_), Some(goal)) => format!("/goal {goal}"),
                    (Backend::Claude, Some(target), None) => build_claude_do_goal(
                        target,
                        args.do_rendered_prompt
                            .as_deref()
                            .is_some_and(|text| !text.trim().is_empty()),
                    ),
                    (Backend::OpenCode | Backend::Crush, _, _) => {
                        do_procedure(args.do_rendered_prompt.as_deref()).to_string()
                    }
                    _ => build_do_prompt(args.do_rendered_prompt.as_deref()),
                };
                if backend == Backend::Crush {
                    cmd.push("--".to_string());
                }
                push_prompt_interactive(&mut cmd, prompt);
            }
        }
        Some(Command::Gate(_)) => {
            unreachable!("gate is handled directly in main")
        }
        Some(Command::Wasm { .. }) => {
            unreachable!("wasm execution is handled directly in main")
        }
        Some(Command::Workflow(_)) => {
            unreachable!("workflow execution is handled directly in main")
        }
        Some(Command::DoPrompt { .. }) => {
            unreachable!("do-prompt is handled directly in main")
        }
        Some(Command::GrindScripts) => {
            unreachable!("grind-scripts is handled directly in main")
        }
        Some(Command::GrindFacts { .. }) => {
            unreachable!("grind-facts is handled directly in main")
        }
        Some(Command::SafeRm { .. }) => {
            unreachable!("safe-rm are handled directly in main")
        }
        Some(Command::InstallAssets { .. }) => {
            unreachable!("install-assets is handled directly in main")
        }
        Some(Command::Install(_)) => {
            unreachable!("install is handled directly in main")
        }
        Some(Command::Grind { url }) => {
            // `main` rejects harnesses without native interactive `/loop`
            // support. Keep this plan free of every clud loop mechanism: the
            // harness owns all continuation and completion decisions.
            let url = url.as_deref().unwrap_or("");
            task_summary = Some(format!("grind {url}"));
            push_prompt_interactive(&mut cmd, build_grind_prompt(url));
        }
        Some(Command::Video(_)) => {
            // Session-scoped plugin: never a global skill install (DD-163).
            let home = crate::home::user_home().unwrap_or_default();
            task_summary = Some("video".to_string());
            cmd.push("--plugin-dir".to_string());
            cmd.push(
                crate::video::plugin_dir(&home)
                    .to_string_lossy()
                    .into_owned(),
            );
            if seed_interactive_builtin {
                let checkout = crate::video::checkout_dir(&home);
                push_prompt_interactive(&mut cmd, crate::video::seed_prompt(&checkout));
            }
        }
        Some(Command::SetSoul(_))
        | Some(Command::Remote { .. } | Command::CludBot)
        | Some(Command::Connect { .. })
        | Some(Command::Serve(_))
        | Some(Command::Mcp { .. })
        | Some(Command::Secret(_))
        | Some(Command::Sudo(_))
        | Some(Command::SecretsMcp)
        | Some(Command::SecretsDaemon)
        | Some(Command::SecretsLokr { .. })
        | Some(Command::ComputerUse { .. })
        | Some(Command::Auth { .. })
        | Some(Command::Env { .. })
        | Some(Command::Models { .. })
        | Some(Command::CodexUpdate)
        | Some(Command::DshUpdate)
        | Some(Command::Doctor { .. })
        | Some(Command::PrCheck)
        | Some(Command::Setup { .. })
        | Some(Command::Ci(_))
        | Some(Command::CodexAuth { .. })
        | Some(Command::DeepseekAuth { .. })
        | Some(Command::Attach { .. })
        | Some(Command::Kill { .. })
        | Some(Command::Slay)
        | Some(Command::List { .. })
        | Some(Command::Claim { .. })
        | Some(Command::Top { .. })
        | Some(Command::Logs(_))
        | Some(Command::Log { .. })
        | Some(Command::Gc { .. })
        | Some(Command::Config { .. })
        | Some(Command::Ui { .. })
        | Some(Command::Trash { .. })
        | Some(Command::Tool { .. })
        | Some(Command::Optimize { .. })
        | Some(Command::Symbols { .. })
        | Some(Command::Resurrect { .. })
        | Some(Command::Test { .. })
        | Some(Command::Settings { .. })
        | Some(Command::Extern { .. })
        | Some(Command::Daemon { .. })
        | Some(Command::Board(_))
        | Some(Command::Inject { .. })
        | Some(Command::InternalStartCmd)
        | Some(Command::InternalOpenAiChatTranslate(_))
        | Some(Command::InternalOpenAiCompletionsTranslate(_))
        | Some(Command::InternalGeminiClientTranslate(_))
        | Some(Command::InternalClaudeGeminiTranslate(_))
        | Some(Command::InternalApplyPayloadRules { .. })
        | Some(Command::InternalOpenAiResponsesTranslate(_))
        | Some(Command::InternalKimiDeviceLogin { .. })
        | Some(Command::InternalMetaDeviceLogin { .. })
        | Some(Command::InternalXaiDeviceLogin(_))
        | Some(Command::InternalDaemon { .. })
        | Some(Command::Statusline(_))
        | Some(Command::Session { .. })
        | Some(Command::SessionHook(_))
        | Some(Command::InternalWorker(_)) => {}
        Some(Command::Run) | None => {
            if let Some(ref prompt) = args.prompt {
                push_prompt(&mut cmd, backend, prompt.clone());
            }
            if let Some(ref message) = args.message {
                // -m has no codex equivalent (codex's -m is --model, handled above).
                // Pass through to claude; drop for codex to avoid clobbering --model.
                if matches!(backend, Backend::Claude) {
                    cmd.push("-m".to_string());
                    cmd.push(message.clone());
                }
            }
        }
    }

    // Crush takes its native passthrough in `crush_harness::append_launch_args`,
    // before the `--` that precedes the prompt.
    if backend != Backend::Crush {
        cmd.extend(passthrough);
    }

    let is_loop_cmd = matches!(&args.command, Some(Command::Loop(_)));
    // Headless: Claude print, Codex exec, dsh headless, or OpenCode run.
    let headless = match backend {
        Backend::Claude => cmd.iter().any(|a| a == "-p" || a == "--print"),
        Backend::Codex => codex_uses_exec,
        Backend::DeepSeek | Backend::OpenCode | Backend::Antigravity | Backend::Crush => {
            has_noninteractive_prompt(args, backend)
        }
    };
    let launch_mode = crate::backend::resolve_launch_mode(
        args.pty,
        args.subprocess,
        headless,
        crate::session::terminals_are_interactive(),
    );

    // The loop renderer keeps its existing contract. Ordinary foreground
    // print turns opt into the shared compact renderer unless native output
    // was requested explicitly.
    let stream_json_progress =
        matches!(backend, Backend::Claude) && is_loop_cmd && launch_mode == LaunchMode::Subprocess;
    let prompt_summary = !crate::daemon::experimental_enabled(args)
        && !is_loop_cmd
        && headless
        && launch_mode == LaunchMode::Subprocess
        && crate::prompt_output::configure_command(&mut cmd, backend, &args.passthrough);
    if stream_json_progress {
        // For Claude, `push_prompt` emits `-p` then the prompt body. Find that
        // `-p` and slot the stream-json flags in just before it. This keeps
        // any earlier args (yolo, --model, etc.) and the prompt anchored at
        // the tail of the command.
        add_loop_stream_flags(&mut cmd, loop_markers.as_mut());
    }

    let mut plan = LaunchPlan {
        unsafe_mode: args.unsafe_mode,
        allow_plan_mode: args.allow_plan_mode,
        command: cmd,
        iterations,
        backend,
        routing_mode: target.routing_mode,
        model_provider: Some(target.model_provider),
        requested_harness: Some(target.requested_harness),
        effective_harness: Some(target.effective_harness),
        provider_source: Some(target.provider_source),
        harness_source: Some(target.harness_source),
        launch_mode,
        cwd: Some(cwd.to_string_lossy().to_string()),
        graphics: GraphicsConfig {
            mode: args.graphics,
            image_path: args.graphics_image.clone(),
        },
        repeat_schedule,
        loop_interval_secs,
        task_summary,
        loop_markers,
        stream_json_progress,
        prompt_summary,
        soul_env: active_soul
            .as_ref()
            .map(crate::soul::ActiveSoulBundle::env_vars)
            .unwrap_or_default(),
        soul_notice: active_soul.as_ref().map(|s| s.format_notice(false)),
        soul_notice_colored: active_soul.as_ref().map(|s| s.format_notice(true)),
        soul: active_soul
            .as_ref()
            .map(crate::soul::ActiveSoulBundle::summary),
        codex_model,
        model_selection,
        failover: args.failover.clone(),
        failover_allow_metered: args.failover_allow_metered,
        allowed_models: args.model_allowlist(),
        provider_only: args.provider_only.clone(),
        zdr: crate::openrouter_routing::effective_zdr(args, target.model_provider),
        no_data_collection: args.no_data_collection,
        redact_secrets,
        coauthor: crate::attribution::resolve_from_env(args.coauthor.as_deref()),
        pinned_from_previous_selection: args.model_pin_is_from_previous_selection(),
        route: None,
        antigravity_overlay: None,
        resurrect_token: crate::resurrect::active_token(args),
        session_recovery_file: args.session_recovery_file.clone(),
    };
    // Resolve once for every runtime renderer and dry run.
    plan.route = Some(crate::route_plan::resolve(
        &plan,
        &crate::route_plan::Ambient::from_process(),
    ));
    plan
}

fn apply_claude_soul_and_instructions(
    cmd: &mut Vec<String>,
    instructions: &mut String,
    active_soul: Option<&crate::soul::ActiveSoulBundle>,
    soul_directive: Option<&str>,
) {
    if crate::remote_connect::proxy::active() {
        append_instructions(
            instructions,
            crate::remote_connect::proxy::REMOTE_SESSION_DIRECTIVE,
        );
    }
    if let Some(directive) = soul_directive {
        append_instructions(instructions, directive);
    }
    if !instructions.is_empty() {
        cmd.push("--append-system-prompt".into());
        cmd.push(std::mem::take(instructions));
    }
    if let Some(plugin_dir) = active_soul.and_then(|s| s.claude_plugin_dir.as_deref()) {
        cmd.push("--plugin-dir".into());
        cmd.push(plugin_dir.to_string_lossy().into_owned());
    }
}

/// Codex's session-flag PreToolUse matcher: every tool, as this repo's own
/// `.codex/hooks.json` registers it. A `Bash`-only matcher left every rule
/// for another tool dead under Codex, as it was under Claude before #1954.
const CODEX_HOOK_MATCHER: &str = "*";

fn codex_hook_hash(command: &str) -> String {
    crate::codex_cmd_scan_install::codex_hook_trust_hash(CODEX_HOOK_MATCHER, command, 600)
}

fn existing_codex_instructions(args: &Args, cwd: &Path) -> Option<String> {
    if let Some(value) = args.codex_config_overrides.iter().rev().find_map(|value| {
        let raw = value.strip_prefix("developer_instructions=")?;
        parse_codex_instruction_override(raw)
    }) {
        return Some(value);
    }
    let config_dir = crate::home::user_home()
        .map(|home| crate::home::codex_home_dir(&home))
        .or_else(|| {
            std::env::var_os("CODEX_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })?;
    let user_config = std::fs::read_to_string(config_dir.join("config.toml"))
        .ok()
        .and_then(|text| crate::toml_value::parse(&text).ok());
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let root = git_root_from(&cwd);
    let trusted =
        crate::hook_health::codex_project_trusted_in_config(&root, &config_dir.join("config.toml"));
    if trusted {
        let mut directory = cwd.as_path();
        loop {
            let project_config = directory.join(".codex").join("config.toml");
            if let Some(instructions) = std::fs::read_to_string(project_config)
                .ok()
                .and_then(|text| crate::toml_value::parse(&text).ok())
                .and_then(|config| {
                    crate::toml_value::get(&config, "developer_instructions")
                        .and_then(crate::toml_value::as_str)
                        .map(str::to_string)
                })
            {
                return Some(instructions);
            }
            if directory == root {
                break;
            }
            let Some(parent) = directory.parent() else {
                break;
            };
            directory = parent;
        }
    }
    crate::toml_value::get(&user_config?, "developer_instructions")
        .and_then(crate::toml_value::as_str)
        .map(str::to_string)
}

/// Canonicalize `--model` for a Codex-provider / Claude-harness launch.
///
/// `None` when this is not that cross-route or neither model nor effort was
/// selected. Model-less effort pins the bridge's reviewed catalog default. A
/// parse failure remains bridge-owned and does not substitute another model.
fn codex_model_selection(
    args: &Args,
    target: ResolvedLaunchTarget,
    selection: Option<&provider_catalog::ResolvedModelSelection>,
) -> Option<String> {
    if target.routing_mode != crate::backend::RoutingMode::Direct
        || target.model_provider != ModelProvider::Codex
        || target.effective_harness != Backend::Claude
    {
        return None;
    }
    if let Some(selection) = selection {
        let mut value = selection.wire_model.clone().or_else(|| {
            selection
                .effort
                .map(|_| crate::codex_runtime::active_choice().default_model.clone())
        })?;
        if let Some(effort) = selection.effort {
            value.push('@');
            value.push_str(effort.as_str());
        }
        return Some(value);
    }
    let requested = args.model.as_deref()?;
    ModelSpec::parse(requested).ok().map(|spec| spec.display())
}

/// Translate a normalized initial selection into the ID Claude Code must send
/// back to a discovery gateway. Provider wire IDs are not safe here:
/// an unrecognized `gpt-*` would look like an ordinary native Claude ID and
/// could be proxied to Anthropic.
fn gateway_model_selection(
    selection: Option<&provider_catalog::ResolvedModelSelection>,
) -> Option<String> {
    let selection = selection?;
    if selection.provider == ModelProvider::Claude {
        return selection.wire_model.clone();
    }
    let model = match selection.model.as_deref() {
        Some(model) => provider_catalog::model_by_cli_id(model)
            .or_else(|| provider_catalog::non_claude_model_by_any_id(model)),
        None if selection.provider == ModelProvider::Codex => {
            let choice = crate::codex_runtime::active_choice();
            choice
                .cli_id_for_wire_id(&choice.default_model)
                .and_then(provider_catalog::model_by_cli_id)
                .or_else(|| provider_catalog::reviewed_default_model(selection.provider))
        }
        None => provider_catalog::reviewed_default_model(selection.provider),
    }?;
    model.discovery_id.map(str::to_string)
}

fn has_codex_project_doc_fallback_override(overrides: &[String]) -> bool {
    overrides
        .iter()
        .any(|value| codex_override_sets_key(value, CODEX_PROJECT_DOC_FALLBACK_KEY))
}

fn codex_override_sets_key(value: &str, key: &str) -> bool {
    value
        .trim_start()
        .strip_prefix(key)
        .is_some_and(|rest| rest.trim_start().starts_with('='))
}

/// #1847: the user already picked a Codex approvals reviewer, through clud's
/// `config_overrides` or backend passthrough (`-c`/`--config` with the key,
/// or Codex's `--approve-for-me` / `--not-so-yolo`), so clud's auto-review
/// default must not override it.
fn codex_reviewer_already_chosen(overrides: &[String], passthrough: &[String]) -> bool {
    let sets_reviewer = |value: &str| codex_override_sets_key(value, CODEX_APPROVALS_REVIEWER_KEY);
    overrides.iter().any(|value| sets_reviewer(value))
        || passthrough.iter().enumerate().any(|(index, arg)| {
            matches!(arg.as_str(), "--approve-for-me" | "--not-so-yolo")
                || arg.strip_prefix("--config=").is_some_and(sets_reviewer)
                || (matches!(arg.as_str(), "-c" | "--config")
                    && passthrough
                        .get(index + 1)
                        .is_some_and(|value| sets_reviewer(value)))
        })
}

fn codex_project_doc_fallback_config(cwd: &Path) -> Option<&'static str> {
    let repo_root = git_root_from(cwd);
    if repo_root.join("AGENTS.md").is_file() {
        return None;
    }
    if repo_root.join("CODEX.md").is_file() {
        return Some(CODEX_MD_PROJECT_DOC_FALLBACK_CONFIG);
    }
    if repo_root.join("CLAUDE.md").is_file() {
        return Some(CLAUDE_MD_PROJECT_DOC_FALLBACK_CONFIG);
    }
    None
}

/// Parse a `--repeat` duration string into seconds.
///
/// Accepted forms (issue #61): `30s`, `5m`, `1h`, `24h`. The unit is the
/// only recognized suffix; anything more elaborate (compound durations,
/// fractional units, ISO-8601 etc.) is intentionally out of scope.
///
/// Errors when:
/// - input is empty or whitespace-only
/// - integer part is missing (e.g. `s`)
/// - unit part is missing (e.g. `30`)
/// - integer is `0` (a zero interval would busy-loop)
/// - fractional values (`1.5h`) — the `.` makes integer parsing fail
/// - negative values (`-1h`) — the leading `-` is treated as the unit
///   start, which fails the empty-integer check
/// - unsupported units (`30d`, `1y`)
/// - the multiplied result would overflow `u64` seconds
pub(crate) fn parse_repeat_interval(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("duration cannot be empty".to_string());
    }
    let split_at = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| "duration must include a unit like s, m, or h".to_string())?;
    if split_at == 0 {
        return Err("duration must start with a positive integer".to_string());
    }
    let (num_part, unit_part) = trimmed.split_at(split_at);
    let n: u64 = num_part
        .parse()
        .map_err(|_| format!("invalid duration value: {num_part}"))?;
    if n == 0 {
        return Err("duration must be greater than zero".to_string());
    }
    let unit = unit_part.trim().to_ascii_lowercase();
    let multiplier = match unit.as_str() {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        _ => return Err(format!("unsupported duration unit: {unit_part}")),
    };
    n.checked_mul(multiplier)
        .ok_or_else(|| "duration is too large".to_string())
}

/// Decide whether `clud loop` flags imply that done-marker injection should
/// be disabled for this invocation. Issue #61.
///
/// Truth table (`repeat`, `no_done`, `done`):
/// - (Some, false, None)  → warn + disable (the `--repeat` implies `--no-done` case)
/// - (Some, true,  None)  → user already passed `--no-done`, no warning
/// - (Some, _,    Some)   → `--done <path>` overrides; no warning, contract on
/// - (None, _,    _)      → no `--repeat`, no warning emitted by this helper
///
/// Returns `Some(message)` to be printed to stderr when the warning should
/// fire, otherwise `None`.
pub fn repeat_implies_no_done_warning(
    repeat: Option<&str>,
    no_done: bool,
    done: Option<&str>,
) -> Option<&'static str> {
    if repeat.is_some() && !no_done && done.is_none() {
        Some(
            "[clud] warning: `--repeat` implies `--no-done`; \
             DONE marker injection/checking is disabled.",
        )
    } else {
        None
    }
}

/// Compute the wall-clock millis at which the next repeat run should fire,
/// given the millis at which the previous run *completed*. Issue #61.
///
/// This is the load-bearing "no-overlap" invariant: the next run is
/// scheduled **after the previous run completes**, not after the previous
/// run started. So a run that takes longer than the repeat interval simply
/// pushes the next run further into the future — runs serialize, never
/// overlap.
///
/// Saturates at `u64::MAX` rather than panicking, mirroring the daemon's
/// `saturating_mul` on the seconds→millis conversion.
pub fn next_run_at_millis(completed_at_millis: u64, interval_secs: u64) -> u64 {
    completed_at_millis.saturating_add(interval_secs.saturating_mul(1000))
}

pub fn summarize_task_name(input: &str, max_chars: usize) -> String {
    let normalized = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() || normalized.chars().count() <= max_chars {
        return normalized;
    }
    let keep = max_chars.saturating_sub(3);
    let prefix: String = normalized.chars().take(keep).collect();
    format!("{prefix}...")
}

#[cfg(test)]
mod codex_hook_hash_tests {
    use super::codex_hook_hash;

    #[test]
    fn canonical_hook_hash_golden_vectors() {
        assert_eq!(
            codex_hook_hash("clud-cmd-scan"),
            "sha256:de4254a10d700c90ae0152fb911cf432a7e284fe4a94659452c1cab80d9f05b3"
        );
        assert_eq!(
            codex_hook_hash("/tmp/clud cmd-scan --event PreToolUse"),
            "sha256:f1e8926650feac924e61dd910ad96a3fc22466eedd26e245743f739989ca27b5"
        );
    }
}

#[cfg(test)]
mod land_contract_tests {
    use super::super::do_prompt::LAND_CONTRACT;
    use super::strip_duplicate_land_contract;

    /// A real procedure for a single-issue target, as `clud do` renders it.
    fn rendered_procedure() -> String {
        crate::command::do_prompt::render(
            "https://github.com/zackees/clud/issues/900",
            &Ok(crate::command::do_kind::DoKind::Single),
            &Ok(crate::command::do_prompt::BranchFacts {
                branch: Some("main".into()),
                default_branch: "main".into(),
                ..Default::default()
            }),
        )
    }

    #[test]
    fn merge_bias_drops_the_second_copy_from_the_rendered_procedure() {
        let procedure = rendered_procedure();
        assert_eq!(procedure.matches("Land the work").count(), 1);
        let out = strip_duplicate_land_contract(procedure, LAND_CONTRACT);
        assert_eq!(out.matches("Land the work").count(), 0);
        // The rest of the procedure survives, and no blank-line run is left
        // where the contract used to be.
        assert!(out.contains("## Starting point"));
        assert!(out.contains("## What to do"));
        assert!(out.contains("## Finish"));
        assert!(!out.contains("\n\n\n\n"));
    }

    #[test]
    fn pr_bias_keeps_the_procedure_copy() {
        let procedure = rendered_procedure();
        let shorter = "Land the work: deliver a validated and pushed PR.";
        let out = strip_duplicate_land_contract(procedure, shorter);
        assert_eq!(out.matches("Land the work").count(), 1);
    }

    #[test]
    fn empty_land_keeps_the_procedure_copy() {
        let procedure = rendered_procedure();
        let out = strip_duplicate_land_contract(procedure, "");
        assert_eq!(out.matches("Land the work").count(), 1);
    }
}

#[cfg(test)]
mod land_bias_tests {
    use super::{land_instructions_for, resolve_land_bias, LandBias};

    #[test]
    fn pr_only_bias_loads_handoff_skill_without_authorizing_merge() {
        let instructions = land_instructions_for(LandBias::Pr);
        assert!(instructions.contains("load the bundled clud-git skill"));
        assert!(instructions.contains("Do not merge unless the user requests it."));
        assert!(land_instructions_for(LandBias::Off).is_empty());
    }

    #[test]
    fn admin_merge_requires_scoped_operator_authorization() {
        let skill = include_str!("../../assets/skills/clud-git/SKILL.md");
        for text in [
            land_instructions_for(LandBias::Merge),
            land_instructions_for(LandBias::Pr),
            skill,
        ] {
            for requirement in [
                "ordinary push or merge",
                "operator explicitly requests",
                "specific PR",
                "PR content",
                "without asking again",
                "bypass rights",
                "independent review",
                "--safe",
                "attestation",
                "--admin",
                "--match-head-commit",
                "head changes",
                "outstanding checks",
                "queue-only coverage",
                "verify and report",
            ] {
                assert!(text.contains(requirement), "missing {requirement}");
            }
            assert!(!text.contains("never bypass protections"));
        }
    }

    #[test]
    fn preference_precedence_and_invalid_values() {
        assert_eq!(resolve_land_bias(false, None, None), LandBias::Merge);
        assert_eq!(resolve_land_bias(false, None, Some("pr")), LandBias::Pr);
        assert_eq!(
            resolve_land_bias(false, Some("merge"), Some("pr")),
            LandBias::Merge
        );
        assert_eq!(
            resolve_land_bias(false, Some("off"), Some("merge")),
            LandBias::Off
        );
        assert_eq!(
            resolve_land_bias(true, Some("merge"), Some("merge")),
            LandBias::Off
        );
        assert_eq!(
            resolve_land_bias(false, Some("invalid"), None),
            LandBias::Off
        );
    }
}
