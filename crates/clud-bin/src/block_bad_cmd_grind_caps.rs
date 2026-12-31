//! Per-role shell caps for the `/grind` workflow's agents.
//!
//! Claude Code puts `agent_type` in a subagent's PreToolUse payload. When it
//! names one of the bundled `grind-*` roles, the role's shell allowlist (or,
//! for the integrator, denylist) decides the call. Every other caller —
//! the primary session, other subagents — is untouched, except that while
//! the run facts record a feature branch the router caps ([`router_reason`])
//! apply to it: the main-session router carries no agent type to key on.
//!
//! The agent definitions' `tools:` frontmatter is the hard limit on *which
//! tools* a role has (workers and reviewers get a shell only for read-only
//! `gh`); this module
//! is the second layer for the one tool frontmatter cannot narrow. See
//! [`docs/architecture/grind.md`](../../../docs/architecture/grind.md).
//!
//! Run-scoped facts come from the run-facts file the `/grind` router writes
//! before the workflow starts, `~/.clud/tmp/grind/<session_id>.json`
//! ([`crate::grind_facts`], #1337). The hook reads the file for the payload's
//! `session_id`, which a workflow agent shares with its parent session, so
//! concurrent runs never see each other's facts. The facts are `mode`
//! (`parallel` permits the planner's `git worktree add`) and `ci` (permits the
//! integrator's `bosn ci run`), plus the optional `scripts: {lint, test}` the router
//! detected. Workers and reviewers may never run the repo's lint/test
//! scripts; the integrator runs them before every push. During the read-only
//! planning pass the router also writes `"phase": "plan"`, which puts the
//! planner in plan-only mode (no worktrees, no file writes); the router
//! removes it before the real run. With no facts for the session, the
//! defaults (sequential, no CI) are the strictest caps.

use std::path::Path;

use serde_json::Value;

use super::block_bad_cmd_gate::statement_words;

use GrindRole::{
    Chaperone, Editor, Gate, Integrator, Lander, Orchestrator, Planner, Prework, Reviewer, Worker,
};

/// A capped `/grind` agent. The hook decodes `agent_type` once with
/// [`GrindRole::from_agent_type`]; every rule then matches on the variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrindRole {
    Planner,
    Editor,
    Reviewer,
    Integrator,
    Lander,
    Prework,
    Orchestrator,
    Gate,
    Chaperone,
    /// One worker per goal (#2873): plans, edits, runs local CI and pushes, so
    /// it builds under the integrator's denylist and may add its own worktree
    /// in parallel mode, as the planner did for it.
    Worker,
}

impl GrindRole {
    const ALL: [Self; 10] = [
        Planner,
        Editor,
        Reviewer,
        Integrator,
        Lander,
        Prework,
        Orchestrator,
        Gate,
        Chaperone,
        Worker,
    ];

    /// The role a harness `agent_type` names. Any other text, such as a user's
    /// own agent or a role from a newer clud, is not capped by these rules.
    pub(crate) fn from_agent_type(agent_type: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|role| role.agent_type() == agent_type)
    }

    /// The bundled agent's name.
    pub(crate) const fn agent_type(self) -> &'static str {
        match self {
            Planner => "grind-planner",
            Editor => "grind-editor",
            Reviewer => "grind-reviewer",
            Integrator => "grind-integrator",
            Lander => "grind-lander",
            Prework => "grind-prework",
            Orchestrator => "grind-orchestrator",
            Gate => "grind-gate",
            Chaperone => "grind-chaperone",
            Worker => "grind-worker",
        }
    }
}

impl std::fmt::Display for GrindRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(self.agent_type())
    }
}

/// Who a feature-branch rule speaks to: a capped role, or the main session's
/// router, which carries no agent type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeatureActor {
    Role(GrindRole),
    Router,
}

impl std::fmt::Display for FeatureActor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Role(role) => role.fmt(f),
            Self::Router => f.pad("the /grind router"),
        }
    }
}

/// Read-only inspection commands every shell-holding role may run, subject
/// to [`inspect_ok`].
const INSPECT: &[&str] = &[
    "ls", "cat", "head", "tail", "wc", "find", "grep", "rg", "pwd", "echo", "test", "true",
];

const GIT_READ: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "rev-parse",
    "ls-files",
    "fetch",
    "merge-base",
    "describe",
    "cat-file",
    "rev-list",
    "blame",
    "grep",
];

/// `find -exec`/`-delete` run or remove things, and `tail -f` never exits.
/// A path-qualified program (`./test`, `bin/ls`) is never the builtin or the
/// system tool, so it is not inspection.
fn inspect_ok(program: &str, words: &[String]) -> bool {
    if !INSPECT.contains(&program) || words[0].contains(['/', '\\']) {
        return false;
    }
    let args = &words[1..];
    match program {
        "find" => !args.iter().any(|w| {
            matches!(
                w.as_str(),
                "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete"
            ) || w.starts_with("-fprint")
                || w.starts_with("-fls")
        }),
        "tail" => !args.iter().any(|w| {
            w == "--follow"
                || w.starts_with("--follow=")
                || (w.starts_with('-')
                    && !w.starts_with("--")
                    && (w.contains('f') || w.contains('F')))
        }),
        _ => true,
    }
}

/// The run facts the router recorded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RunFacts {
    pub parallel: bool,
    pub ci: bool,
    /// `"phase": "plan"`: the router's read-only planning pass.
    pub plan_only: bool,
    /// The repo's lint/test scripts the router detected and the user agreed
    /// to run (`scripts: {lint, test}`); `None` when absent or not a string.
    pub scripts: RunScripts,
    /// The meta issue number (`meta`, a JSON number or string, `#` stripped):
    /// the one issue `grind-prework` may comment on.
    pub meta: Option<String>,
    /// In a multi-repository run (#1422), the `meta` of every `repos` entry:
    /// each sister lane's tracker, which its `grind-prework` comments on even
    /// when the hook's `cwd` resolves to another entry or none (#2468).
    pub lane_metas: Vec<String>,
    /// Feature-branch mode (`feature: {branch, pr, worktree}`); `None` when
    /// absent, which keeps every cap exactly as in a plain run.
    pub feature: Option<FeatureFacts>,
    /// What happens to the feature PR once every goal PR has landed.
    pub feature_merge: FeatureMerge,
    /// Worker tasks the planner recorded (`clud grind-facts task`): the
    /// deletion roots of a worker or reviewer in that checkout (#1340).
    pub tasks: Vec<TaskFacts>,
    /// Draft PR numbers created by `/grind` PR stacking (`stack_drafts`),
    /// which `grind-chaperone` may promote (tail-of-1 `gh pr ready`) or close
    /// after the rollup PR merges (#3163).
    pub stack_drafts: Vec<String>,
    /// Stacked rollup PR numbers (`stack_rollups`), which `grind-chaperone`
    /// may ready (`gh pr ready`) (#3163).
    pub stack_rollups: Vec<String>,
    /// Held stack branches (`stack_branches`) that `grind-chaperone` may
    /// delete on `origin` after a rollup PR merges (#3163).
    pub stack_branches: Vec<String>,
}

/// One recorded worker task: its checkout and the files it owns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct TaskFacts {
    pub worktree: std::path::PathBuf,
    pub files: Vec<String>,
}

/// The feature branch a feature-branch-mode run lands its goal PRs into.
///
/// The main-session router keeps a single feature worktree (`worktree`);
/// [`router_reason`] refuses any other `git worktree add` from a caller that
/// is not a `grind-*` role while the feature is recorded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct FeatureFacts {
    pub branch: String,
    /// The draft feature PR number (`#` or URL stripped). While the run facts
    /// records the feature, its PR is treated as open.
    pub pr: Option<String>,
    pub worktree: Option<String>,
}

/// `feature_merge` in the run facts: whether the lander may merge the feature PR.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum FeatureMerge {
    /// The lander readies and merges the feature PR (merge commit only).
    Auto,
    /// Leave the PR for the user to decide.
    #[default]
    DecideLater,
    /// Comment on the PR only; the user merges it.
    CommentOnly,
}

/// The `meta` issue number of one facts object (a JSON number or string,
/// `#` stripped).
fn meta_number(value: &Value) -> Option<String> {
    value.get("meta").and_then(|m| match m {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => {
            let s = s.trim();
            let s = s.strip_prefix('#').unwrap_or(s).trim();
            (!s.is_empty()).then(|| s.to_string())
        }
        _ => None,
    })
}

/// Every `repos` entry's meta in a multi-repository facts file (#2468);
/// empty for a single-repository file.
pub(super) fn lane_metas(facts: &Value) -> Vec<String> {
    facts
        .get("repos")
        .and_then(Value::as_array)
        .map(|repos| repos.iter().filter_map(meta_number).collect())
        .unwrap_or_default()
}

/// A PR number from a JSON number, `#n`, `n`, or a URL ending in the number.
fn pr_number(value: &Value) -> Option<String> {
    match value {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => number_word(s),
        _ => None,
    }
}

fn number_word(word: &str) -> Option<String> {
    let bare = word
        .trim()
        .trim_matches(&['\'', '"'][..])
        .trim_end_matches('/');
    let tail = bare.rsplit('/').next().unwrap_or(bare);
    let num = tail.strip_prefix('#').unwrap_or(tail).trim();
    (!num.is_empty() && num.chars().all(|c| c.is_ascii_digit())).then(|| num.to_string())
}

fn pr_number_list(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(pr_number).collect())
        .unwrap_or_default()
}

/// The repo scripts recorded in the run facts' optional `scripts` object.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RunScripts {
    pub lint: Option<String>,
    pub test: Option<String>,
}

impl RunFacts {
    pub(super) fn from_json(value: &Value) -> Self {
        let script = |name: &str| {
            value
                .get("scripts")
                .and_then(|s| s.get(name))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Self {
            parallel: value.get("mode").and_then(Value::as_str) == Some("parallel"),
            ci: value.get("ci").and_then(Value::as_bool).unwrap_or(false),
            plan_only: value.get("phase").and_then(Value::as_str) == Some("plan"),
            scripts: RunScripts {
                lint: script("lint"),
                test: script("test"),
            },
            meta: meta_number(value),
            lane_metas: Vec::new(),
            feature: value.get("feature").and_then(|f| {
                let branch = f.get("branch")?.as_str()?.trim();
                (!branch.is_empty()).then(|| FeatureFacts {
                    branch: branch.to_string(),
                    pr: f.get("pr").and_then(pr_number),
                    worktree: f
                        .get("worktree")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                })
            }),
            feature_merge: match value.get("feature_merge").and_then(Value::as_str) {
                Some("auto") => FeatureMerge::Auto,
                Some("comment_only" | "comment") => FeatureMerge::CommentOnly,
                _ => FeatureMerge::DecideLater,
            },
            tasks: value
                .get("tasks")
                .and_then(Value::as_array)
                .map(|tasks| {
                    tasks
                        .iter()
                        .filter_map(|task| {
                            let worktree = task.get("worktree")?.as_str()?;
                            let files = task
                                .get("files")?
                                .as_array()?
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect();
                            Some(TaskFacts {
                                worktree: worktree.into(),
                                files,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            stack_drafts: pr_number_list(value, "stack_drafts"),
            stack_rollups: pr_number_list(value, "stack_rollups"),
            stack_branches: value
                .get("stack_branches")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// The directories of the files recorded for tasks in `checkout`, or
    /// `None` when the planner recorded none there.
    fn task_dirs(&self, checkout: &Path) -> Option<Vec<std::path::PathBuf>> {
        let dirs: Vec<std::path::PathBuf> = self
            .tasks
            .iter()
            .filter(|task| normalize(&task.worktree) == checkout)
            .flat_map(|task| {
                task.files.iter().filter_map(|file| {
                    normalize(&task.worktree.join(file))
                        .parent()
                        .map(Path::to_path_buf)
                })
            })
            .collect();
        (!dirs.is_empty()).then_some(dirs)
    }

    /// The feature PR number, when a feature run records one.
    fn feature_pr(&self) -> Option<&str> {
        self.feature.as_ref()?.pr.as_deref()
    }

    /// The facts of the run that `session_id` belongs to (#1337), read from
    /// `~/.clud/tmp/grind/<session_id>.json` and narrowed to the repository
    /// `cwd` is in (#1422). With none (no id, no file, a stale or unreadable
    /// one, or no single matching repository) the defaults apply, which are
    /// the strictest caps, and the second value says why for the hook log.
    pub(super) fn for_session(session_id: Option<&str>, cwd: &Path) -> (Self, Option<String>) {
        let whole = crate::grind_facts::lookup(session_id);
        let lane_metas = whole.facts().map(lane_metas).unwrap_or_default();
        let (mut run, warning) = Self::from_lookup(&crate::grind_facts::narrow(whole, cwd));
        run.lane_metas = lane_metas;
        (run, warning)
    }

    /// Whether `target` is an issue `grind-prework` may comment on: the
    /// run's meta, or in a multi-repository run any lane's meta (#2468).
    fn is_comment_host(&self, target: &str) -> bool {
        self.meta.as_deref() == Some(target) || self.lane_metas.iter().any(|m| m == target)
    }

    pub(super) fn from_lookup(lookup: &crate::grind_facts::Lookup) -> (Self, Option<String>) {
        (
            lookup.facts().map(Self::from_json).unwrap_or_default(),
            lookup.warning(),
        )
    }
}

/// Set to `1` to let an `Agent` call start a `grind-*` agent type directly,
/// for testing one role by hand.
pub(super) const ALLOW_GRIND_AGENTS_ENV: &str = "CLUD_ALLOW_GRIND_AGENTS";

/// The denial for an `Agent` call that names a `grind-*` agent type, or
/// `None` to allow. The workflow never uses the `Agent` tool (its `agent()`
/// calls emit no tool event), so this only ever stops the model delegating
/// to a grind role on its own.
pub(super) fn agent_spawn_reason(
    tool_name: &str,
    tool_input: Option<&Value>,
    allow_env: Option<&str>,
) -> Option<String> {
    if !super::creates_subagent(tool_name) || allow_env == Some("1") {
        return None;
    }
    // Codex's `spawn_agent` names the role `agent_type` (#1954).
    let requested = ["subagent_type", "subagentType", "agent_type"]
        .iter()
        .find_map(|key| tool_input?.get(*key))?
        .as_str()?;
    let role = GrindRole::from_agent_type(requested)?;
    (role != Orchestrator).then(|| {
        format!(
            "Blocked: `{role}` is an internal /grind role, started only by the \
             `grind-run` workflow. Use /grind to run the workflow, or do the work \
             yourself. To start this role by hand for testing, set \
             {ALLOW_GRIND_AGENTS_ENV}=1."
        )
    })
}

/// The denial reason for a shell `command` from `role`, or `None` to allow.
pub(super) fn shell_reason(role: GrindRole, command: &str, run: &RunFacts) -> Option<String> {
    if role == Gate {
        return Some(format!(
            "{Gate} requires one approved check bound to its native agent identity"
        ));
    }
    if role == Orchestrator {
        return orchestrator_shell_reason(command);
    }
    if matches!(role, Editor | Reviewer) {
        if let Some(reason) = search_shell_reason(role, command) {
            return Some(reason);
        }
    }
    let statements = match statement_words(command) {
        Ok(statements) => statements,
        Err(construct) => return Some(format!("{role} may not use {construct}")),
    };
    if statements.iter().any(|words| touches_directives(words)) {
        return Some(format!(
            "{role} may not record or list run directives: `clud grind-facts directive` belongs \
             to the main session, which records the rules the user adds mid-run (#2996)"
        ));
    }
    if role == Chaperone {
        return statements
            .iter()
            .map(|words| strip_gh_repo_flag(words))
            .find_map(|words| {
                admin_merge_reason(Chaperone, &words).or_else(|| chaperone_reason(&words, run))
            });
    }
    if builds(role) && is_script_retry_loop(&statements) {
        return Some(format!(
            "{role} may not rerun lint or test in a shell loop: read the failing tests first, and \
             rerun unchanged only an infrastructure error, at most twice (#1425)"
        ));
    }
    statements
        .iter()
        .map(|words| strip_gh_repo_flag(words))
        .find_map(|words| {
            admin_merge_reason(role, &words)
                .or_else(|| integrator_stash_reason(role, &words))
                .or_else(|| worker_pr_push_reason(role, &words))
                .or_else(|| statement_reason(role, &words, run))
        })
}

/// #3163 / DD-241: `--admin` merge is banned universally across every grind
/// role; PRs and stacked rollups land through normal CI and the merge queue.
/// Scans across transparent wrappers (`env gh ...`) and rejects `--admin=*`.
fn admin_merge_reason(role: GrindRole, words: &[String]) -> Option<String> {
    let gh_pos = words.iter().position(|w| program_name(w) == "gh")?;
    let tail = &words[gh_pos + 1..];
    let pr_pos = tail.iter().position(|w| w == "pr")?;
    if tail.get(pr_pos + 1).map(String::as_str) != Some("merge") {
        return None;
    }
    let has_admin = tail.iter().any(|w| {
        w == "--admin"
            || w.strip_prefix("--admin=")
                .is_some_and(|v| !v.eq_ignore_ascii_case("false"))
    });
    has_admin.then(|| {
        format!(
            "{role} may never run `gh pr merge --admin`; land through normal CI and the merge \
             queue (#3163, DD-241)"
        )
    })
}

fn is_bare_force_push_flag(w: &str) -> bool {
    w == "--force"
        || w == "--mirror"
        || w.starts_with('+')
        || (w.starts_with('-') && !w.starts_with("--") && w[1..].contains('f'))
}

/// #3163: `grind-worker` owns central-checkout implementation and assembly,
/// never PR lifecycle transitions (`merge`/`ready`/`close`) or bare force push.
fn worker_pr_push_reason(role: GrindRole, words: &[String]) -> Option<String> {
    if role != Worker {
        return None;
    }
    if let Some(gh_pos) = words.iter().position(|w| program_name(w) == "gh") {
        let tail = &words[gh_pos + 1..];
        if let Some(pr_pos) = tail.iter().position(|w| w == "pr") {
            if let Some(sub) = tail.get(pr_pos + 1).map(String::as_str) {
                if matches!(sub, "merge" | "ready" | "close") {
                    return Some(format!(
                        "{Worker} never runs `gh pr {sub}`; `grind-chaperone` owns PR lifecycle \
                         transitions (#3163)"
                    ));
                }
            }
        }
    }
    if let Some(git_pos) = words.iter().position(|w| program_name(w) == "git") {
        let sub = git_subcommand(&words[git_pos..])?;
        if sub.first().map(String::as_str) == Some("push")
            && sub[1..].iter().any(|w| is_bare_force_push_flag(w))
        {
            return Some(format!(
                "{Worker} may not bare force-push; use `--force-with-lease` (#3163)"
            ));
        }
    }
    None
}

/// Integrators resolve formatter output locally, never in the shared stash stack (#2451).
/// `clud grind-facts directive|directives`: the main session's mid-run
/// rule channel (#2996). No grind role writes or reads it; a role is shown
/// its directives by the hook.
fn touches_directives(words: &[String]) -> bool {
    words.first().is_some_and(|word| is_clud(word))
        && words.get(1).is_some_and(|w| w == "grind-facts")
        && words
            .get(2)
            .is_some_and(|w| matches!(w.as_str(), "directive" | "directives"))
}

fn integrator_stash_reason(role: GrindRole, words: &[String]) -> Option<String> {
    if !matches!(role, Integrator | Worker) {
        return None;
    }
    // Like the build denylist, look through transparent wrappers. Nested
    // shells have already been decomposed by statement_words.
    let git = words.iter().position(|w| program_name(w) == "git")?;
    let tail = &words[git..];
    let sub = git_subcommand(tail);
    let stash = sub
        .as_ref()
        .is_some_and(|s| s.first().is_some_and(|w| w == "stash"));
    let hidden_stash = sub.is_none() && tail.iter().any(|w| w == "stash");
    if !stash && !hidden_stash {
        return None;
    }
    let read_only = sub.as_ref().is_some_and(|s| {
        s.first().is_some_and(|w| w == "stash") && s.get(1).is_some_and(|w| w == "list")
    });
    (!read_only).then(|| {
        format!(
            "{role} may only run `git stash list`: commit goal formatting or restore \
             verified formatter-only paths; never mutate preflight, carry or unrelated stashes"
        )
    })
}

/// The roles that build, so they share the integrator's shell denylist and
/// deletion scope.
fn builds(role: GrindRole) -> bool {
    matches!(role, Integrator | Chaperone | Worker)
}

/// Whether `path` is a slot of the fixup pool: `.clud/worktrees/<repo>-wt-grind-fixup-<n>`.
fn is_fixup_slot(path: &str) -> bool {
    // A home-expanded path on Windows uses backslashes.
    let path = crate::path_norm::display_slash(Path::new(path));
    let path = path.trim_end_matches('/');
    let Some((parent, name)) = path.rsplit_once('/') else {
        return false;
    };
    parent.ends_with(".clud/worktrees")
        && name
            .rsplit_once("-wt-grind-fixup-")
            .is_some_and(|(repo, n)| {
                !repo.is_empty() && !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
            })
}

/// What a chaperone may do to worktrees, branches and history (DD-205): fix one
/// PR in a pool slot. Slots only, detached only, and never a bare force push.
fn chaperone_git_reason(sub: &[String], run: &RunFacts) -> Option<String> {
    match sub.first().map(String::as_str) {
        Some("worktree") => match sub.get(1).map(String::as_str) {
            Some("list" | "prune") => None,
            Some("add") if !sub.iter().any(|w| w == "--detach") => Some(format!(
                "{Chaperone} adds fixup worktrees with `--detach` only"
            )),
            Some("add" | "remove") if worktree_add_path(&sub[2..]).as_deref().is_some_and(is_fixup_slot) => None,
            _ => Some(format!(
                "{Chaperone} may touch only its fixup pool worktrees, `.clud/worktrees/<repo>-wt-grind-fixup-<n>`"
            )),
        },
        Some("push") => {
            if is_recorded_stack_branch_delete(&sub[1..], run) {
                return None;
            }
            if sub[1..].iter().any(|w| {
                is_bare_force_push_flag(w)
                    || w == "--delete"
                    || w == "-d"
                    || w.starts_with(':')
            }) {
                return Some(format!(
                    "{Chaperone} pushes with `--force-with-lease=<branch>:<head>` only, and deletes only recorded stack branches"
                ));
            }
            None
        }
        Some("reset") if sub.iter().any(|w| w == "--hard") => Some(format!(
            "{Chaperone} recycles a slot with `git switch --detach --discard-changes`, not `git reset --hard`"
        )),
        Some("clean") if sub[1..].iter().any(|w| w.starts_with('-') && !w.starts_with("--") && w.contains(['x', 'X'])) => Some(format!(
            "{Chaperone} keeps ignored build caches: `git clean -fd`, never `-x`"
        )),
        _ => None,
    }
}

fn is_recorded_stack_branch_delete(args: &[String], run: &RunFacts) -> bool {
    if run.feature.is_some() || run.stack_branches.is_empty() {
        return false;
    }
    let has_delete = args.iter().any(|w| w == "--delete" || w == "-d");
    if !has_delete || args.iter().any(|w| is_bare_force_push_flag(w)) {
        return false;
    }
    let positionals: Vec<&str> = args
        .iter()
        .filter(|w| !w.starts_with('-'))
        .map(String::as_str)
        .collect();
    positionals.len() >= 2
        && positionals[1..]
            .iter()
            .all(|b| run.stack_branches.iter().any(|rec| rec == b))
}

/// What a chaperone may do on GitHub: read, rerun failed jobs and, in a feature
/// stage, merge its goal PR into the queue-less feature branch and record that.
/// The final feature PR stays the lander's, and `pr_merge.py` is the only way
/// into a merge queue, so a direct `gh pr merge` is refused everywhere else.
fn chaperone_gh_reason(words: &[String], run: &RunFacts) -> Option<String> {
    if is_gh_read(words) {
        return None;
    }
    if let Some(verdict) = lander_records_landing(Chaperone, words, run) {
        return verdict;
    }
    let sub = (
        words.get(1).map(String::as_str),
        words.get(2).map(String::as_str),
    );
    match sub {
        (Some("run"), Some("rerun")) if words.iter().any(|w| w == "--failed") => None,
        (Some("pr"), Some("ready")) => {
            let target = single_pr_target(&words[3..]);
            let undo = words[3..].iter().any(|w| w == "--undo");
            let allowed_target = target.as_deref().is_some_and(|t| {
                run.stack_drafts.iter().any(|p| p == t)
                    || run.stack_rollups.iter().any(|p| p == t)
                    // #3331: in a feature stage the chaperone merges goal PRs
                    // into the queue-less feature branch itself, so it readies
                    // one a draft-opening `./push` left as a draft. The
                    // feature PR stays the lander's.
                    || run.feature_pr().is_some_and(|feature| feature != t)
            });
            (undo || !allowed_target).then(|| {
                format!(
                    "{Chaperone} may run `gh pr ready` only on a recorded stack draft or rollup \
                     PR (#3163) or, in a feature stage, a goal PR (#3331); a goal PR into a \
                     merge queue is readied by `github/pr_merge.py --ready`"
                )
            })
        }
        (Some("pr"), Some("edit")) => {
            let target = single_pr_target(&words[3..]);
            let is_recorded_draft = target
                .as_deref()
                .is_some_and(|t| run.stack_drafts.iter().any(|p| p == t));
            let body_only = words[3..]
                .iter()
                .any(|w| matches!(w.as_str(), "-b" | "--body" | "-F" | "--body-file"))
                && !words[3..].iter().any(|w| {
                    matches!(
                        w.as_str(),
                        "--add-label" | "--remove-label" | "--base" | "-B"
                    )
                });
            (!(is_recorded_draft && body_only)).then(|| {
                format!("{Chaperone} may edit only the body of a recorded stack draft PR (#3163)")
            })
        }
        (Some("pr"), Some("close")) => {
            let target = single_pr_target(&words[3..]);
            let allowed_target = target
                .as_deref()
                .is_some_and(|t| run.stack_drafts.iter().any(|p| p == t));
            (!allowed_target).then(|| {
                format!(
                    "{Chaperone} may run `gh pr close` only on a recorded superseded stack draft \
                     PR (#3163)"
                )
            })
        }
        (Some("pr"), Some("merge")) => {
            let has = |flag: &str| words[3..].iter().any(|w| w == flag);
            if has("--admin") {
                return Some(format!(
                    "{Chaperone} may never run `gh pr merge --admin`; land through normal CI and \
                     the merge queue (#3163, DD-241)"
                ));
            }
            let goal_pr = run
                .feature_pr()
                .is_some_and(|pr| merge_targets_feature(&words[3..], run, pr) == Some(false));
            // `pr_merge.py`'s own no-queue path: pinned to the head, no `--admin`.
            let is_feature_pr = run
                .feature_pr()
                .is_some_and(|pr| merge_targets_feature(&words[3..], run, pr) == Some(true));
            let pinned = has("--match-head-commit") && !is_feature_pr;
            (!goal_pr && !pinned).then(|| {
                format!(
                    "{Chaperone} merges only pinned to the head without `--admin` \
                     (`github/pr_merge.py`), or a goal PR into its feature branch"
                )
            })
        }
        _ => Some(format!(
            "{Chaperone} may read `gh`, run `gh run rerun <id> --failed` and, in a feature stage, \
             record a landing; it never creates PRs or issues"
        )),
    }
}

/// The chaperone (DD-205, superseding #2467's checkout-free role) owns one PR
/// from push to merge and fixes it up itself, so it builds like the integrator
/// but with narrower git and GitHub reach.
fn chaperone_reason(words: &[String], run: &RunFacts) -> Option<String> {
    if creates_issue(words) || closes_issue(words) {
        return Some(format!(
            "{Chaperone} never files or closes issues; report in your structured output"
        ));
    }
    if let Some(reason) = feature_reason(FeatureActor::Role(Chaperone), words, run)
        .or_else(|| remote_ci_reason(Chaperone, words))
        .or_else(|| native_watch_reason(Chaperone, words))
    {
        return Some(reason);
    }
    let program = program_name(&words[0]);
    if program == "gh" {
        return chaperone_gh_reason(words, run);
    }
    if program == "git" {
        let Some(sub) = git_subcommand(words) else {
            return Some(format!(
                "{Chaperone} may not pass git global options other than -C"
            ));
        };
        return chaperone_git_reason(&sub, run);
    }
    statement_reason(Chaperone, words, run)
}

/// Unlike a planner, the run orchestrator never fetches or creates a worktree.
/// Keep redirections and command-local environment overrides visible: the
/// shared statement view deliberately omits those for other roles.
pub(super) fn orchestrator_shell_reason(command: &str) -> Option<String> {
    use crate::shell_ast::{parse, BaseEnv, Dialect};
    let script = parse(command, Dialect::Posix, &BaseEnv::default());
    let invalid = script.has_error
        || script.depth_capped
        || !script.constructs.is_empty()
        || script.invocations.is_empty();
    if invalid {
        return Some(format!("{Orchestrator} requires simple read-only commands"));
    }
    for invocation in script.invocations {
        if !invocation.env.is_empty()
            || invocation.redirects.iter().any(|r| r.writes_file())
            || invocation.words.iter().any(|w| w.is_unknown())
        {
            return Some(format!(
                "{Orchestrator} may not write files or override command environment"
            ));
        }
        let words: Vec<String> = invocation
            .words
            .iter()
            .map(|w| w.text().to_string())
            .collect();
        if !orchestrator_read(&strip_gh_repo_flag(&words)) {
            return Some(format!(
                "{Orchestrator} permits read-only inspection, not `{}`",
                words.join(" ")
            ));
        }
    }
    None
}

fn orchestrator_read(words: &[String]) -> bool {
    let Some(program) = words.first() else {
        return false;
    };
    let inspection = [
        "ls", "cat", "head", "tail", "wc", "grep", "pwd", "echo", "test", "true",
    ];
    if inspection.contains(&program.as_str()) && inspect_ok(program, words) {
        return true;
    }
    if program == "gh" {
        return orchestrator_gh_read(words);
    }
    if program != "git" {
        return false;
    }
    let Some(sub) = git_subcommand(words) else {
        return false;
    };
    let forbidden = [
        "--output",
        "--ext-diff",
        "--textconv",
        "--filters",
        "--upload-pack",
        "--exec",
    ];
    if sub.iter().any(|w| {
        let option = w.split('=').next().unwrap_or(w);
        option.len() > 2
            && forbidden
                .iter()
                .any(|flag| option.starts_with(flag) || flag.starts_with(option))
    }) {
        return false;
    }
    match sub.first().map(String::as_str) {
        Some("fetch") | None => false,
        Some("ls-remote") => !sub
            .iter()
            .any(|word| word.starts_with("-u") || word.contains("::")),
        Some("worktree") => sub.get(1).is_some_and(|w| w == "list"),
        _ => is_git_read(&sub),
    }
}

fn orchestrator_gh_read(words: &[String]) -> bool {
    if words.iter().any(|w| w == "--watch" || w == "--web") {
        return false;
    }
    if words.get(1).is_some_and(|w| w == "api") {
        return words[2..].iter().all(|w| {
            !w.starts_with("-f")
                && !w.starts_with("-F")
                && !w.starts_with("--field")
                && !w.starts_with("--raw-field")
                && !w.starts_with("--input")
                && !w.starts_with("--method")
                && !w.starts_with("-X")
                && w != "graphql"
        });
    }
    is_gh_read(words)
        || (words.get(1).is_some_and(|w| w == "release")
            && words.get(2).is_some_and(|w| w == "view" || w == "list"))
}

/// Markers in a commit message, PR title or body that make GitHub skip every
/// workflow for the commit (compared case-insensitively).
const SKIP_CI_MARKERS: &[&str] = &[
    "[skip ci]",
    "[ci skip]",
    "[no ci]",
    "[skip actions]",
    "[actions skip]",
    "skip-checks: true",
    "skip-checks:true",
];

/// Labels that add a CI lane; removing one would reduce remote testing.
const CI_LANE_LABELS: &[&str] = &["ci-test", "ci-full", "ci:full", "ci-windows"];

/// Grind only ever adds remote testing (#1429): a command that would
/// suppress remote CI is refused for every grind role. The "skip CI" choice
/// in a run controls local `bosn` only, so a marker in a commit or PR text, a
/// removed CI-lane label or a disabled workflow is always the model
/// misreading it. Adding a lane label stays allowed.
fn remote_ci_reason(role: GrindRole, words: &[String]) -> Option<String> {
    let program = program_name(&words[0]);
    let lower: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
    let has = |word: &str| lower.iter().skip(1).any(|w| w == word);
    let marker = lower
        .iter()
        .skip(1)
        .find_map(|w| SKIP_CI_MARKERS.iter().find(|m| w.contains(**m)));
    let rule = |what: &str| {
        Some(format!(
            "{role} may not {what}: grind only adds remote CI, never removes or skips it. \
             The run's CI choice controls local `bosn` only (#1429)"
        ))
    };
    match program.as_str() {
        "git" => {
            let rewrites = [
                "commit",
                "rebase",
                "merge",
                "tag",
                "revert",
                "cherry-pick",
                "notes",
            ]
            .iter()
            .any(|sub| has(sub));
            match marker {
                Some(m) if rewrites => rule(&format!("put `{m}` in a git message")),
                _ => None,
            }
        }
        "gh" => {
            let pr = |sub: &str| has("pr") && has(sub);
            if let Some(m) = marker {
                if pr("create") || pr("edit") || pr("merge") {
                    return rule(&format!("put `{m}` in a PR title, body or merge message"));
                }
            }
            if pr("edit") {
                let removed = lower.iter().enumerate().any(|(i, w)| {
                    let value = if let Some(v) = w.strip_prefix("--remove-label=") {
                        Some(v)
                    } else if w == "--remove-label" {
                        lower.get(i + 1).map(String::as_str)
                    } else {
                        None
                    };
                    value.is_some_and(|v| {
                        v.split(',')
                            .any(|label| CI_LANE_LABELS.contains(&label.trim()))
                    })
                });
                if removed {
                    return rule("remove a CI-lane label");
                }
            }
            if has("workflow") && has("disable") {
                return rule("disable a workflow");
            }
            None
        }
        _ => None,
    }
}

/// #1339 item 8: the lander and integrator wait on CI only through
/// `pr_merge_watch`, which judges the newest run per workflow and has a
/// deadline; `gh run watch` and `gh pr checks --watch` have neither.
fn native_watch_reason(role: GrindRole, words: &[String]) -> Option<String> {
    if !matches!(role, Lander | Integrator | Chaperone | Worker) || program_name(&words[0]) != "gh"
    {
        return None;
    }
    let stripped = strip_gh_repo_flag(words);
    let args = &stripped[1..];
    let sub = (
        args.first().map(String::as_str),
        args.get(1).map(String::as_str),
    );
    let watch_flag = args
        .iter()
        .any(|w| w == "--watch" || w.starts_with("--watch="));
    let watcher = match sub {
        (Some("run"), Some("watch")) => "gh run watch",
        (Some("pr"), Some("checks")) if watch_flag => "gh pr checks --watch",
        (Some("run"), Some("view")) if watch_flag => "gh run view --watch",
        _ => return None,
    };
    Some(format!(
        "{role} may not run `{watcher}`: wait on CI with \
         `\"$CLUD_EXE\" tool run github/pr_merge_watch.py <PR>` (run_in_background) instead (#1339)"
    ))
}

/// Inspect structured redirections and command-local environment before flattening.
fn search_shell_reason(role: GrindRole, command: &str) -> Option<String> {
    use crate::shell_ast::{parse, BaseEnv, Dialect};
    let script = parse(command, Dialect::Posix, &BaseEnv::default());
    script
        .invocations
        .iter()
        .any(|invocation| {
            matches!(
                invocation.words.first().map(|w| w.text()),
                Some("rg" | "git")
            ) && (!invocation.env.is_empty()
                || invocation.redirects.iter().any(|r| r.writes_file()))
        })
        .then(|| {
            format!("{role} code searches may not write files or override command environment")
        })
}

/// Shell search fallback for runtimes without native Grep/Glob (#2451 item 2).
/// Reject options that execute preprocessors, pagers or textconv helpers.
fn editor_read(words: &[String]) -> bool {
    if is_gh_read(words) {
        return true;
    }
    match words[0].as_str() {
        "rg" => {
            words.get(1).is_some_and(|w| w == "--no-config")
                && !words
                    .iter()
                    .any(|w| matches!(w.split('=').next(), Some("--pre" | "--hostname-bin")))
        }
        "git" => {
            let Some(sub) = git_subcommand(words) else {
                return false;
            };
            sub.first().is_some_and(|w| w == "grep")
                && !sub.iter().skip(1).any(|w| {
                    let flag = w.split('=').next().unwrap_or(w);
                    (flag.starts_with('-') && !flag.starts_with("--") && flag.contains('O'))
                        || (flag.len() > 2
                            && flag.starts_with("--")
                            && ["--open-files-in-pager", "--textconv", "--help"]
                                .iter()
                                .any(|blocked| {
                                    blocked.starts_with(flag) || flag.starts_with(blocked)
                                }))
                })
        }
        _ => false,
    }
}

/// #1339 item 9: a shell `grep -r` or `find` walks ignored trees (`target/`
/// holds gigabytes); the Grep and Glob tools use ripgrep and respect
/// `.gitignore`. A depth-bounded `find` lists a directory and stays open.
fn shell_search_reason(role: GrindRole, program: &str, words: &[String]) -> Option<String> {
    if words[0].contains(['/', '\\']) {
        return None;
    }
    let args = &words[1..];
    let (what, tool) = match program {
        "grep" if args.iter().any(|w| is_recursive_grep_flag(w)) => ("grep -r", "Grep"),
        "find" if !args.iter().any(|w| w == "-maxdepth") => ("find", "Glob"),
        _ => return None,
    };
    Some(format!(
        "{role} may not run `{what}` over the tree: use the {tool} tool, which respects \
         .gitignore, or `git grep` (#1339)"
    ))
}

fn is_recursive_grep_flag(word: &str) -> bool {
    match word.strip_prefix("--") {
        Some(long) => {
            matches!(
                long,
                "recursive" | "dereference-recursive" | "directories=recurse"
            )
        }
        None => word.len() > 1 && word.starts_with('-') && word[1..].contains(['r', 'R']),
    }
}

/// Whether a command is a shell loop that runs the repo's lint or test script
/// (`for i in 1 2 3; do bash test; done`, `until ./test; do :; done`), which
/// reruns a deterministic failure instead of reading it (#1425). The flat
/// scanner splits the loop into statements, so a loop keyword heading one
/// statement plus a script in any statement is enough. A wait loop on a
/// marker file (`until [ -f test.exit ]; do sleep 5; done`) runs no script.
fn is_script_retry_loop(statements: &[Vec<String>]) -> bool {
    let looped = statements.iter().any(|words| {
        words
            .first()
            .is_some_and(|w| matches!(w.as_str(), "for" | "while" | "until"))
    });
    looped
        && statements
            .iter()
            .any(|words| runs_repo_script(words.as_slice()))
}

/// The denial reason for a non-shell tool call from `role`, or `None` to
/// allow. No role may call `AskUserQuestion`: /grind asks every question up
/// front, in one round before prework. The planner never writes files, in
/// either phase, and neither does the prework agent.
pub(super) fn tool_reason(role: GrindRole, tool_name: &str, run: &RunFacts) -> Option<String> {
    if role == Gate && !matches!(tool_name, "Bash" | "StructuredOutput") {
        return Some(format!(
            "{Gate} may only execute its bound check and report the result"
        ));
    }
    // Codex reports its file edits as `apply_patch` even where a matcher
    // reaches them through the `Edit`/`Write` aliases (#1954).
    const WRITE_TOOLS: &[&str] = &["Write", "Edit", "MultiEdit", "NotebookEdit", "apply_patch"];
    if tool_name.eq_ignore_ascii_case("AskUserQuestion") {
        return Some(format!(
            "{role} may not ask the user: /grind asks every question up front, in one round \
             before prework; follow the rule recorded in the plan instead"
        ));
    }
    if !matches!(role, Planner | Prework | Orchestrator)
        || !WRITE_TOOLS
            .iter()
            .any(|t| t.eq_ignore_ascii_case(tool_name))
    {
        return None;
    }
    let mode = if run.plan_only && role == Planner {
        " (plan-only mode)"
    } else {
        ""
    };
    Some(format!("{role} may not write files{mode}"))
}

/// The integrator's bosn allowance (#2432): only the bounded `bosn ci` verbs
/// that drive a run of its own, and `run` only when the router turned local
/// CI on. `init`, daemon control and everything else stay refused.
fn bosn_denial(role: GrindRole, rest: &[String], ci_on: bool) -> Option<String> {
    let verb = (
        rest.first().map(String::as_str),
        rest.get(1).map(String::as_str),
    );
    match verb {
        (Some("ci"), Some("run")) if !ci_on => {
            Some("local CI (bosn) is disabled for this grind run".to_string())
        }
        (Some("ci"), Some("run" | "show" | "report" | "logs" | "cancel" | "runners")) => None,
        _ => Some(format!(
            "{role} may run only `bosn ci run|show|report|logs|cancel|runners`"
        )),
    }
}

#[expect(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
)]
fn statement_reason(role: GrindRole, words: &[String], run: &RunFacts) -> Option<String> {
    let program = program_name(&words[0]);
    let deny = |what: &str| Some(format!("{role} may not run `{what}`"));
    if let Some(reason) = feature_reason(FeatureActor::Role(role), words, run) {
        return Some(reason);
    }
    if creates_issue(words) {
        return Some(format!(
            "{role} may not run `gh issue create`: the /grind router files problems; report \
             them in your structured output instead"
        ));
    }
    if closes_issue(words) {
        return Some(
            "grind roles never close issues; the feature PR or `clud grind reconcile` closes \
             them (#1393)"
                .to_string(),
        );
    }
    if let Some(reason) = remote_ci_reason(role, words)
        .or_else(|| native_watch_reason(role, words))
        .or_else(|| shell_search_reason(role, &program, words))
    {
        return Some(reason);
    }
    // #1339: the read-only git state and code outline are open to every role.
    if bundled_tool(words).is_some_and(|t| READ_ONLY_TOOLS.contains(&t)) {
        return None;
    }
    // #1339 item 6: every role may search and preview with ast-grep; only
    // the integrator applies a rewrite.
    if bundled_tool(words) == Some("code/ast_grep.py") {
        return (!builds(role) && ast_grep_writes(&words[4..])).then(|| {
            format!(
                "{role} may search and preview with ast-grep, but not apply a rewrite \
                 (`-U`, `--update-all`, `-i`, `new`); report the rewrite for the integrator (#1339)"
            )
        });
    }
    match role {
        Planner => {
            // /grind-plan reads the plan comment through `gh api` (#2426, #1816).
            if inspect_ok(&program, words) || (program == "gh" && orchestrator_gh_read(words)) {
                return None;
            }
            // Recording a task's files (#1340) writes only the run facts.
            if is_clud(&words[0])
                && words.get(1).is_some_and(|w| w == "grind-facts")
                && words.get(2).is_some_and(|w| w == "task")
            {
                return None;
            }
            if program == "git" {
                let Some(sub) = git_subcommand(words) else {
                    return Some(format!(
                        "{role} may not pass git global options other than -C"
                    ));
                };
                return match sub.as_slice() {
                    _ if is_git_read(&sub) => None,
                    [a, b, ..] if a == "worktree" && b == "list" => None,
                    [a, b, ..] if a == "worktree" && b == "add" && run.plan_only => {
                        Some(format!("{role} is in plan-only mode: no worktrees"))
                    }
                    [a, b, ..] if a == "worktree" && b == "add" && run.parallel => None,
                    [a, b, ..] if a == "worktree" && b == "add" => {
                        Some(format!("{role} may create worktrees only in parallel mode"))
                    }
                    _ => deny(&format!("git {}", sub.first().map_or("", String::as_str))),
                };
            }
            deny(&program)
        }
        Prework => {
            if inspect_ok(&program, words) || is_gh_read(words) {
                return None;
            }
            // `printf '%s' '<body>' | gh issue comment <meta> --body-file -`:
            // the one producer /grind-prework pipes a plan body from. Exactly
            // a `%s` format and one argument, so no `-v`, and no redirection.
            if program == "printf"
                && !words[0].contains(['/', '\\'])
                && words.len() == 3
                && words[1] == "%s"
            {
                return None;
            }
            if program == "gh"
                && words.get(1).is_some_and(|w| w == "issue")
                && words.get(2).is_some_and(|w| w == "comment")
            {
                return match comment_target(&words[3..]) {
                    Err(flag) => Some(format!("{role} may not pass `{flag}` to gh issue comment")),
                    Ok(Some(target)) if run.is_comment_host(&target) => None,
                    Ok(_) => Some(format!(
                        "{role} may comment only on the meta issue{}",
                        run.meta
                            .as_deref()
                            .map_or(String::new(), |m| format!(" (#{m})"))
                    )),
                };
            }
            if program == "git" {
                let Some(sub) = git_subcommand(words) else {
                    return Some(format!(
                        "{role} may not pass git global options other than -C"
                    ));
                };
                return match sub.as_slice() {
                    _ if is_git_read(&sub) => None,
                    [a, b, ..] if a == "worktree" && b == "list" => None,
                    _ => deny(&format!("git {}", sub.first().map_or("", String::as_str))),
                };
            }
            deny(&program)
        }
        Lander => {
            if inspect_ok(&program, words) || is_gh_read(words) {
                return None;
            }
            if let Some(verdict) = lander_records_landing(role, words, run) {
                return verdict;
            }
            // pr_merge_watch exit 7 (a stale check): re-run its workflow once.
            if program == "gh"
                && words.get(1).is_some_and(|w| w == "run")
                && words.get(2).is_some_and(|w| w == "rerun")
            {
                return None;
            }
            if program == "gh"
                && words.get(1).is_some_and(|w| w == "pr")
                && words.get(2).is_some_and(|w| {
                    matches!(w.as_str(), "view" | "checks" | "diff" | "list" | "merge")
                })
            {
                return None;
            }
            if program == "gh"
                && words.get(1).is_some_and(|w| w == "pr")
                && words.get(2).is_some_and(|w| w == "ready")
            {
                let target = pr_target(&words[3..]);
                return match run.feature_pr() {
                    Some(pr) if target.as_deref() == Some(pr) => {
                        (run.feature_merge != FeatureMerge::Auto).then(|| {
                            format!(
                                "{role} may ready the feature PR only under feature_merge=auto; \
                                 {} leaves it for the user",
                                policy_name(run.feature_merge)
                            )
                        })
                    }
                    _ => Some(format!(
                        "{role} may run `gh pr ready` only on the feature PR"
                    )),
                };
            }
            if is_clud(&words[0])
                && words.get(1).is_some_and(|w| w == "tool")
                && words.get(2).is_some_and(|w| w == "run")
                && words.get(3).is_some_and(|w| {
                    // pr_merge.py is how /grind-land enqueues a green PR (#2425).
                    w.starts_with("github/pr_merge_watch")
                        || w == "github/pr_merge.py"
                        || w == "github/ci_failure_report.py"
                })
            {
                return None;
            }
            if program == "git" {
                let Some(sub) = git_subcommand(words) else {
                    return Some(format!(
                        "{role} may not pass git global options other than -C"
                    ));
                };
                if is_plain_push(&sub) || is_git_read(&sub) {
                    return None;
                }
                return deny(&format!("git {}", sub.first().map_or("", String::as_str)));
            }
            deny(&program)
        }
        Integrator | Chaperone | Worker => {
            // A denylist is only as good as what it sees, so look through
            // wrappers (`env act`, `xargs bosn`): every word counts. A nested
            // shell's code (`bash -c "docker run …"`) is parsed into
            // statements of its own (#1962).
            let tokens: Vec<String> = words.iter().map(|w| program_name(w)).collect();
            let has = |name: &str| tokens.iter().any(|t| t == name);
            if (has("pkill") || has("pgrep") || has("killall")) && has("bosn") {
                return Some(format!(
                    "{role} may not signal bosn by pattern; stop only your own run with \
                     `bosn ci cancel RUN`"
                ));
            }
            if let Some(i) = tokens.iter().position(|t| t == "bosn") {
                if let Some(reason) = bosn_denial(role, &tokens[i + 1..], run.ci) {
                    return Some(reason);
                }
            }
            if has("docker") || has("podman") {
                return Some(format!(
                    "{role} may not run containers directly; local CI goes through bosn"
                ));
            }
            if has("act") {
                return Some(format!(
                    "{role} may not run act directly; local CI goes through \
                     `bosn ci run --workspace . --trigger pr` or `clud ci`"
                ));
            }
            if !run.ci && tokens.windows(2).any(|w| w[0] == "clud" && w[1] == "ci") {
                return Some("local CI (bosn) is disabled for this grind run".to_string());
            }
            if tokens
                .windows(2)
                .any(|w| w[0] == "worktree" && w[1] == "add")
            {
                // The worker creates its goal's worktree in parallel mode, as
                // the planner does for the staged chain (#2873).
                if role == Worker && run.parallel && !run.plan_only {
                    return None;
                }
                return Some(if role == Worker {
                    format!("{role} may create worktrees only in parallel mode")
                } else {
                    format!("{role} may not create worktrees")
                });
            }
            None
        }
        // Workers and reviewers may investigate with read-only GitHub and code searches.
        Editor | Reviewer if editor_read(words) => None,
        // The patch tool refuses files outside the run facts' task list itself.
        Editor | Reviewer if bundled_tool(words) == Some("code/patch.py") => None,
        Editor | Reviewer if runs_repo_script(words) => Some(format!(
            "{role} may not run the repo's lint or test scripts; the grind-integrator runs \
             lint/test before every push"
        )),
        Editor | Reviewer => Some(format!(
            "{role} may only run read-only `gh`, `rg --no-config`, `git grep` and `safe-rm` \
             on literal paths in its task's directories; it cannot build, lint or test"
        )),
        // `shell_reason` answers for both before any statement gets here.
        Orchestrator | Gate => deny(&program),
    }
}

/// A deletion statement a grind role may type (#1340).
enum RmStatement {
    /// `safe-rm` (or `clud safe-rm`): its path operands.
    Direct(Vec<String>),
    /// `find <paths> … -exec safe-rm|safe-rm …`: find's starting paths.
    Find(Vec<String>),
}

fn rm_statement(words: &[String]) -> Option<RmStatement> {
    let tools = crate::deletion_rules::generated().safe_aliases;
    let program = program_name(&words[0]);
    let operands = |args: &[String]| {
        let mut out = Vec::new();
        let mut flags = true;
        for arg in args {
            if flags && arg == "--" {
                flags = false;
            } else if !(flags && arg.starts_with('-')) {
                out.push(arg.clone());
            }
        }
        out
    };
    if tools.contains(&program.as_str()) {
        return Some(RmStatement::Direct(operands(&words[1..])));
    }
    if is_clud(&words[0]) && words.get(1).is_some_and(|w| tools.contains(&w.as_str())) {
        return Some(RmStatement::Direct(operands(&words[2..])));
    }
    if program == "find"
        && words.windows(2).any(|w| {
            matches!(w[0].as_str(), "-exec" | "-execdir")
                && tools.contains(&program_name(&w[1]).as_str())
        })
    {
        let starts = words[1..]
            .iter()
            .take_while(|w| !w.starts_with(['-', '(', '!']))
            .cloned()
            .collect();
        return Some(RmStatement::Find(starts));
    }
    None
}

/// Lexically resolve `.` and `..`, without touching the filesystem.
fn normalize(path: &Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The per-role deletion roots for `safe-rm` (#1340), checked
/// before the tools run (which enforce the session's roots themselves):
///
/// - a worker or reviewer may delete only under the directories of the
///   files the planner recorded for its checkout (its whole checkout when
///   none were recorded), with literal paths and no `find -exec`;
/// - the integrator may delete only inside its checkout.
///
/// `None` when the command runs neither tool (the role's other rules
/// decide), `Some(None)` to allow a worker's or reviewer's pure deletion,
/// `Some(Some(reason))` to deny. The integrator's other statements still go
/// through its denylist.
pub(super) fn rm_tool_verdict(
    role: GrindRole,
    command: &str,
    run: &RunFacts,
    cwd: &Path,
) -> Option<Option<String>> {
    let profile = match role {
        // A chaperone deletes as an integrator does: only inside its own checkout.
        Integrator | Chaperone | Worker => crate::deletion_rules::Profile::GrindIntegrator,
        Editor => crate::deletion_rules::Profile::GrindEditor,
        Reviewer => crate::deletion_rules::Profile::GrindReviewer,
        Planner => crate::deletion_rules::Profile::GrindPlanner,
        Prework => crate::deletion_rules::Profile::GrindPrework,
        Lander => crate::deletion_rules::Profile::GrindLander,
        // Neither may type a deletion; their own rules refuse it.
        Orchestrator | Gate => return None,
    };
    let statements = statement_words(command).ok()?;
    let parsed: Vec<Option<RmStatement>> = statements.iter().map(|w| rm_statement(w)).collect();
    if parsed.iter().all(Option::is_none) {
        return None;
    }
    let scope = crate::deletion_rules::scope(profile).ok()?;
    if scope == crate::deletion_rules::DeleteScope::None {
        return Some(Some(format!("{role} may not delete")));
    }
    let cwd = normalize(cwd);
    let checkout = super::nearest_repo_root(&cwd).unwrap_or_else(|| cwd.clone());
    let allowed = match scope {
        crate::deletion_rules::DeleteScope::Checkout => vec![checkout.clone()],
        crate::deletion_rules::DeleteScope::TaskDirs => run
            .task_dirs(&checkout)
            .unwrap_or_else(|| vec![checkout.clone()]),
        crate::deletion_rules::DeleteScope::Session => vec![checkout.clone()],
        crate::deletion_rules::DeleteScope::None => unreachable!(),
    };
    let shown = allowed
        .iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    for statement in &parsed {
        let (operands, is_find) = match statement {
            None if builds(role) => continue,
            // A worker's deletion is allowed only on its own.
            None => return None,
            Some(RmStatement::Find(_)) if !builds(role) => {
                return Some(Some(format!(
                    "{role} may not run `find -exec` deletions; name each path to safe-rm"
                )))
            }
            Some(RmStatement::Find(starts)) => (starts, true),
            Some(RmStatement::Direct(operands)) => (operands, false),
        };
        if operands.is_empty() {
            return Some(Some(format!("{role} must name the paths to delete")));
        }
        for operand in operands {
            // Brace expansion and backslash escapes make bash expand a path
            // other than the one written (`{x,/elsewhere}`, `\.\.`), so they
            // count as dynamic for every role. A glob only matches inside the
            // directory before it, so the integrator may use one.
            let dynamic = operand.contains(['$', '`', '~', '{', '}', '\\']);
            let globbed = operand.contains(['*', '?', '[']);
            if dynamic || (globbed && !builds(role)) {
                return Some(Some(format!(
                    "{role} may pass only literal paths to safe-rm, not {operand:?}"
                )));
            }
            // A glob is checked by the directory it expands in.
            let literal: std::path::PathBuf = Path::new(operand)
                .components()
                .take_while(|c| !c.as_os_str().to_string_lossy().contains(['*', '?', '[']))
                .collect();
            let path = normalize(&cwd.join(literal));
            // A path must lie strictly inside an allowed directory; a glob or
            // a `find` start may name the directory it searches.
            let ok = allowed
                .iter()
                .any(|dir| path.starts_with(dir) && (path != *dir || globbed || is_find));
            if !ok {
                return Some(Some(format!(
                    "{role} may delete only under {shown}; {operand:?} is outside"
                )));
            }
        }
    }
    (!builds(role)).then_some(None)
}

fn policy_name(policy: FeatureMerge) -> &'static str {
    match policy {
        FeatureMerge::Auto => "auto",
        FeatureMerge::DecideLater => "decide later",
        FeatureMerge::CommentOnly => "comment only",
    }
}

/// The PR a `gh pr merge|ready` argument list targets: the first non-flag
/// argument, as a number. Value-taking flags skip their value.
fn pr_target(args: &[String]) -> Option<String> {
    pr_positional(args).and_then(|word| number_word(word))
}

/// Whether a `gh pr merge` target names the feature PR: by number, or by its
/// head branch (the feature branch the run facts record). `None` when no target
/// is given, so the caller fails closed.
fn merge_targets_feature(args: &[String], run: &RunFacts, feature_pr: &str) -> Option<bool> {
    let word = pr_positional(args)?;
    if let Some(number) = number_word(word) {
        return Some(number == feature_pr);
    }
    let branch = word.trim().trim_matches(&['\'', '"'][..]);
    let feature_branch = run.feature.as_ref().map(|f| f.branch.as_str());
    Some(feature_branch == Some(branch))
}

/// The first positional argument after `gh pr <sub>`.
fn pr_positional(args: &[String]) -> Option<&String> {
    pr_positionals(args).next()
}

/// Exactly one normalized PR number positional after `gh pr <sub>` (#3163).
fn single_pr_target(args: &[String]) -> Option<String> {
    let mut pos = pr_positionals(args);
    let first = pos.next()?;
    if pos.next().is_some() {
        return None;
    }
    number_word(first)
}

fn pr_positionals(args: &[String]) -> impl Iterator<Item = &String> {
    const VALUE_FLAGS: &[&str] = &[
        "-R",
        "--repo",
        "-b",
        "--body",
        "-F",
        "--body-file",
        "-c",
        "--comment",
        "-t",
        "--title",
        "--subject",
        "-A",
        "--author-email",
        "--match-head-commit",
    ];
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(word) = args.get(i) {
        i += 1;
        if word.starts_with('-') {
            if VALUE_FLAGS.contains(&word.as_str()) {
                i += 1;
            }
            continue;
        }
        out.push(word);
    }
    out.into_iter()
}

/// Feature-branch-mode rules for every grind role: no `grind/*` branch is
/// deleted while the run facts record a feature (its PR counts as open), and
/// the feature PR merges only as a merge commit, never with `--admin`, and
/// only under `feature_merge=auto`.
fn feature_reason(actor: FeatureActor, words: &[String], run: &RunFacts) -> Option<String> {
    run.feature.as_ref()?;
    let program = program_name(&words[0]);
    if program == "git" {
        let sub = git_subcommand(words)?;
        let is_grind = |w: &String| w.trim_start_matches(['+', ':']).starts_with("grind/");
        let deletes = match sub.first().map(String::as_str) {
            Some("branch") => {
                sub[1..].iter().any(|w| {
                    w == "--delete"
                        || (w.starts_with('-') && !w.starts_with("--") && w.contains(['d', 'D']))
                }) && sub[1..].iter().any(is_grind)
            }
            Some("push") => {
                (sub[1..].iter().any(|w| w == "--delete" || w == "-d")
                    && sub[1..].iter().any(is_grind))
                    || sub[1..].iter().any(|w| w.starts_with(":grind/"))
            }
            _ => false,
        };
        return deletes.then(|| {
            format!("{actor} may not delete grind/* branches while the feature PR is open")
        });
    }
    if program == "gh" && words.get(1).is_some_and(|w| w == "api") {
        let deletes = words
            .iter()
            .any(|w| w.to_ascii_uppercase().ends_with("DELETE"))
            && words.iter().any(|w| w.contains("git/refs/heads/grind/"));
        return deletes.then(|| {
            format!("{actor} may not delete grind/* branches while the feature PR is open")
        });
    }
    if program != "gh"
        || words.get(1).is_none_or(|w| w != "pr")
        || words.get(2).is_none_or(|w| w != "merge")
    {
        return None;
    }
    let feature_pr = run.feature_pr()?;
    let args = &words[3..];
    let Some(is_feature) = merge_targets_feature(args, run, feature_pr) else {
        return Some(format!(
            "{actor} must name the PR to `gh pr merge` in feature-branch mode"
        ));
    };
    let has = |names: &[&str]| args.iter().any(|w| names.contains(&w.as_str()));
    // Goal PRs head `grind/*` branches too: none is deleted while the
    // feature PR is open.
    if !is_feature {
        return has(&["--delete-branch", "-d"]).then(|| {
            format!("{actor} may not delete grind/* branches while the feature PR is open")
        });
    }
    if has(&["--admin"]) {
        return Some(
            "the feature PR may never be merged with --admin; required reviews apply".to_string(),
        );
    }
    if has(&["--delete-branch", "-d"]) {
        return Some(format!(
            "{actor} may not delete the feature branch when merging the feature PR"
        ));
    }
    if has(&["--squash", "-s", "--rebase", "-r"]) {
        return Some(
            "the feature PR lands as a merge commit (--merge), not squash or rebase".to_string(),
        );
    }
    if run.feature_merge != FeatureMerge::Auto {
        return Some(format!(
            "{actor} may not merge the feature PR: feature_merge is {}, which leaves the PR \
             for the user",
            policy_name(run.feature_merge)
        ));
    }
    (!has(&["--merge", "-m"]))
        .then(|| "the feature PR lands as a merge commit: pass --merge explicitly".to_string())
}

/// Feature mode only: after a goal PR merges into the feature branch, the
/// lander records it so the issue is never lost (#1393 §2): it posts the
/// `grind:v1` marker comment and adds the goal's `Closes #N` line to the
/// feature PR's body. It never creates or applies a label (#1958). `None` when `words` is none of those commands (the lander's other
/// rules then apply); `Some(None)` allows, `Some(Some(reason))` denies.
fn lander_records_landing(
    role: GrindRole,
    words: &[String],
    run: &RunFacts,
) -> Option<Option<String>> {
    let feature = run.feature.as_ref()?;
    if program_name(&words[0]) != "gh" {
        return None;
    }
    let unquote = |w: &String| w.trim_matches(&['\'', '"'][..]).to_string();
    let sub: Vec<String> = words[1..].iter().map(unquote).collect();
    let verdict = match sub
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["label", ..] | ["issue", "edit", ..] => Some(format!(
            "{role} never creates, applies or removes a label in the target repo (#1958)"
        )),
        ["issue", "comment", ..] => match comment_target(&words[3..]) {
            Err(flag) => Some(format!("{role} may not pass `{flag}` to gh issue comment")),
            Ok(Some(_)) => None,
            Ok(None) => Some(format!("{role} must name one issue to comment on")),
        },
        ["pr", "edit", ..] => {
            let args = &words[3..];
            let target = pr_target(args);
            let only_body = args.iter().enumerate().all(|(i, w)| {
                !w.starts_with('-')
                    || matches!(
                        w.split('=').next().unwrap_or(w),
                        "-b" | "--body" | "-F" | "--body-file" | "-R" | "--repo"
                    )
                    || (i > 0 && matches!(args[i - 1].as_str(), "-b" | "--body"))
            });
            match (target.as_deref(), feature.pr.as_deref()) {
                (Some(t), Some(pr)) if t == pr && only_body => None,
                (Some(t), Some(pr)) if t == pr => Some(format!(
                    "{role} may change only the feature PR's body (--body/--body-file)"
                )),
                _ => Some(format!("{role} may edit only the feature PR's body")),
            }
        }
        _ => return None,
    };
    Some(verdict)
}

/// Feature-branch-mode caps for callers that are not `grind-*` roles: the
/// main-session `/grind` router, which the hook cannot tell apart from any
/// other session, so they apply only while the run facts record a feature
/// (#1392 §6, #1393 §1). The router keeps exactly one worktree (the feature
/// worktree), never closes an issue (the feature PR and `clud grind
/// reconcile` do), never merges the feature PR (the lander does, under
/// `auto`), and never deletes a `grind/*` branch while the feature PR is open.
pub(super) fn router_reason(command: &str, run: &RunFacts) -> Option<String> {
    let feature = run.feature.as_ref()?;
    let stale = "; if no /grind run is active, run `clud grind-facts clear`";
    let statements = statement_words(command).ok()?;
    statements.iter().find_map(|words| {
        let words = &strip_gh_repo_flag(words);
        if closes_issue(words) {
            return Some(format!(
                "the /grind router never closes issues in feature-branch mode: the feature PR's \
                 Closes lines and `clud grind reconcile` do (#1393){stale}"
            ));
        }
        if program_name(&words[0]) == "git" {
            let sub = git_subcommand(words)?;
            if sub.len() >= 2 && sub[0] == "worktree" && sub[1] == "add" {
                let recorded = feature.worktree.as_deref().unwrap_or_default();
                let path = worktree_add_path(&sub[2..]);
                let same = path.as_deref().is_some_and(|p| {
                    let (p, r) = (Path::new(p.trim_end_matches('/')), Path::new(recorded));
                    !recorded.is_empty() && (p.ends_with(r) || r.ends_with(p))
                });
                return (!same).then(|| {
                    format!(
                        "the /grind router keeps exactly one worktree, the feature worktree \
                         ({recorded}); goal worktrees belong to the grind-planner{stale}"
                    )
                });
            }
        }
        if program_name(&words[0]) == "gh"
            && words.get(1).is_some_and(|w| w == "pr")
            && words.get(2).is_some_and(|w| w == "merge")
            && run.feature_pr().is_some()
            && pr_target(&words[3..]).as_deref() == run.feature_pr()
        {
            return Some(format!(
                "the /grind router never merges the feature PR: the grind-lander does under \
                 feature_merge=auto, otherwise the user does{stale}"
            ));
        }
        feature_reason(FeatureActor::Router, words, run)
    })
}

/// The `<path>` of `git worktree add [<options>] <path> [<commit-ish>]`.
fn worktree_add_path(args: &[String]) -> Option<String> {
    let mut i = 0;
    while let Some(word) = args.get(i) {
        i += 1;
        if word.starts_with('-') {
            if matches!(word.as_str(), "-b" | "-B" | "--reason") {
                i += 1;
            }
            continue;
        }
        return Some(word.clone());
    }
    None
}

/// A cheap prefilter for [`router_reason`], so an ordinary session's shell
/// calls never read the run facts file.
pub(super) fn may_concern_router(command: &str) -> bool {
    [
        "worktree",
        "close",
        "state=closed",
        "merge",
        "delete",
        "branch",
        ":grind/",
    ]
    .iter()
    .any(|needle| command.contains(needle))
}

/// The issue number a `gh issue comment` argument list targets (`#` stripped,
/// or the trailing number of an issue URL), or `Err(flag)` for any flag other
/// than `-R/--repo`, `-b/--body` and `-F/--body-file` (so `--edit-last`,
/// `--delete-last`, `--editor` and `--web` are refused). Input redirections
/// (`--body-file - <<'EOF'`, `< body.md`) and fd duplications (`2>&1`) are
/// shell plumbing, not arguments; any other output redirection is refused.
fn comment_target(args: &[String]) -> Result<Option<String>, String> {
    let mut target = None;
    let mut i = 0;
    while let Some(word) = args.get(i) {
        i += 1;
        match redirection(word) {
            Some(Redirection::Input { operand_follows }) => {
                if operand_follows {
                    i += 1;
                }
                continue;
            }
            Some(Redirection::FdDup) => continue,
            Some(Redirection::Output) => return Err(word.clone()),
            None => {}
        }
        if word.starts_with('-') {
            let name = word.split('=').next().unwrap_or(word);
            if !matches!(
                name,
                "-R" | "--repo" | "-b" | "--body" | "-F" | "--body-file"
            ) {
                return Err(name.to_string());
            }
            if !word.contains('=') {
                i += 1;
            }
            continue;
        }
        if target.is_some() {
            return Ok(None);
        }
        let bare = word.trim_matches(&['\'', '"'][..]).trim_end_matches('/');
        let tail = bare.rsplit('/').next().unwrap_or(bare);
        let num = tail.strip_prefix('#').unwrap_or(tail);
        if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
            return Ok(None);
        }
        target = Some(num.to_string());
    }
    Ok(target)
}

/// A shell redirection word, as the tokenizer leaves it (quotes stripped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Redirection {
    /// `<file`, `<<EOF`, `<<-EOF`, `<<<text`; `operand_follows` when the word
    /// is the bare operator (`<`, `<<`, `<<<`) and its operand is the next word.
    Input { operand_follows: bool },
    /// `2>&1`, `>&2`: duplicates a descriptor, writes no file.
    FdDup,
    /// Any other `>`: writes a file.
    Output,
}

fn redirection(word: &str) -> Option<Redirection> {
    let op = word.trim_start_matches(|c: char| c.is_ascii_digit());
    if let Some(rest) = op.strip_prefix('<') {
        let operand = rest.trim_start_matches('<').trim_start_matches('-');
        return Some(Redirection::Input {
            operand_follows: operand.is_empty(),
        });
    }
    let rest = op.strip_prefix('>')?;
    let dup = rest
        .strip_prefix('&')
        .is_some_and(|fd| !fd.is_empty() && fd.chars().all(|c| c.is_ascii_digit() || c == '-'));
    Some(if dup {
        Redirection::FdDup
    } else {
        Redirection::Output
    })
}

fn program_name(word: &str) -> String {
    let word = word.trim_matches(&['\'', '"'][..]);
    let bare = word.rsplit(['/', '\\']).next().unwrap_or(word);
    bare.strip_suffix(".exe").unwrap_or(bare).to_string()
}

/// Whether a statement runs a repo `lint`/`test` script in any form: `./lint`,
/// `scripts/test.sh`, `bash lint`, `sh test.sh`, `cmd /c lint.bat`,
/// `powershell -File test.ps1`. The bare `test` builtin (`test -f x`) is not
/// a script: only a path-qualified or extension-bearing name, or a name handed
/// to a shell, counts.
fn runs_repo_script(words: &[String]) -> bool {
    const SHELLS: &[&str] = &[
        "bash",
        "sh",
        "zsh",
        "dash",
        "cmd",
        "powershell",
        "pwsh",
        "call",
        "source",
        ".",
    ];
    let tokens: Vec<&str> = words.iter().map(String::as_str).collect();
    // `Some(qualified)` when `t` names a lint/test script; `qualified` is true
    // for a path or a script extension, which the `test` builtin never has.
    let script_name = |t: &str| -> Option<bool> {
        let bare = t.rsplit(['/', '\\']).next().unwrap_or(t);
        let pathed = bare.len() != t.len();
        let (stem, has_ext) = match bare.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => {
                let ext = ext.to_ascii_lowercase();
                if !matches!(ext.as_str(), "sh" | "bash" | "bat" | "cmd" | "ps1" | "py") {
                    return None;
                }
                (stem, true)
            }
            _ => (bare, false),
        };
        matches!(stem, "lint" | "test").then_some(pathed || has_ext)
    };
    let mut after_shell = false;
    for t in &tokens {
        if let Some(qualified) = script_name(t) {
            if qualified || after_shell {
                return true;
            }
        }
        let program = program_name(t).to_ascii_lowercase();
        if SHELLS.contains(&program.as_str()) {
            after_shell = true;
        } else if after_shell && !t.starts_with(['-', '/']) {
            // A shell's first operand decides; `/c`, `-File`, `-c` do not.
            after_shell = false;
        }
    }
    false
}

/// Whether a statement runs `gh issue create`, looking through wrappers
/// (`timeout 60 gh issue create …`) the way the integrator's denylist does;
/// `bash -c "gh issue create …"` is a statement of its own.
fn creates_issue(words: &[String]) -> bool {
    let tokens: Vec<String> = words.iter().map(|w| program_name(w)).collect();
    strip_gh_repo_flag(&tokens)
        .windows(3)
        .any(|w| w[0] == "gh" && w[1] == "issue" && w[2] == "create")
}

/// Whether a statement closes an issue: `gh issue close …`, or `gh api` on an
/// `…/issues/<n>` path with a `state=closed` field (`-f`, `-F`, `--field`,
/// `--raw-field`, any method). Looks through wrappers like [`creates_issue`].
/// `clud grind reconcile` is a clud invocation, not `gh`, so it is untouched.
fn closes_issue(words: &[String]) -> bool {
    let tokens = strip_gh_repo_flag(words);
    let tokens: Vec<&str> = tokens.iter().map(String::as_str).collect();
    let is_gh = |t: &str| program_name(t) == "gh";
    if tokens
        .windows(3)
        .any(|w| is_gh(w[0]) && w[1] == "issue" && w[2] == "close")
    {
        return true;
    }
    let is_issue_path = |t: &str| {
        let t = t.trim_end_matches('/');
        t.split('/').collect::<Vec<_>>().windows(2).any(|p| {
            p[0] == "issues" && !p[1].is_empty() && p[1].chars().all(|c| c.is_ascii_digit())
        })
    };
    let field_closes = |flag: &str, value: Option<&&str>| {
        const FIELD_FLAGS: &[&str] = &["-f", "-F", "--field", "--raw-field"];
        let is_closed = |v: &str| v.trim_matches(&['\'', '"'][..]) == "state=closed";
        if FIELD_FLAGS.contains(&flag) {
            return value.is_some_and(|v| is_closed(v));
        }
        ["--field=", "--raw-field=", "-f", "-F"]
            .iter()
            .any(|p| flag.strip_prefix(p).is_some_and(is_closed))
    };
    tokens.iter().enumerate().any(|(i, t)| {
        if !is_gh(t) || tokens.get(i + 1) != Some(&"api") {
            return false;
        }
        let rest = &tokens[i + 2..];
        rest.iter().any(|t| is_issue_path(t))
            && rest
                .iter()
                .enumerate()
                .any(|(j, t)| field_closes(t, rest.get(j + 1)))
    })
}

/// Drop gh's `-R/--repo <owner/name>` (and `--repo=`/`-R<x>`) from right
/// after each `gh` token, so `gh -R o/r issue view` reads like `gh issue
/// view` to every check here. Without it a planner's plain read was refused,
/// and `gh -R o/r issue close` slipped past the close ban (#1819).
fn strip_gh_repo_flag(tokens: &[String]) -> Vec<String> {
    let unquote = |t: &str| t.trim_matches(&['\'', '"'][..]).to_string();
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        out.push(token.clone());
        i += 1;
        if program_name(&unquote(token)) != "gh" {
            continue;
        }
        while let Some(next) = tokens.get(i).map(|t| unquote(t)) {
            if next == "-R" || next == "--repo" {
                i += 2;
            } else if next.starts_with("--repo=") || (next.starts_with("-R") && next.len() > 2) {
                i += 1;
            } else {
                break;
            }
        }
    }
    out
}

/// Bundled tools that only read, open to every capped role (#1339, #2233).
const READ_ONLY_TOOLS: &[&str] = &["git/state.py", "code/outline.py", "github/pr_status.py"];

/// Whether ast-grep arguments write files: `-U`/`--update-all` and
/// `-i`/`--interactive` apply rewrites, and `new` scaffolds files.
fn ast_grep_writes(args: &[String]) -> bool {
    args.first().is_some_and(|w| w == "new" || w == "lsp")
        || args.iter().any(|w| match w.strip_prefix("--") {
            Some(long) => long == "update-all" || long == "interactive",
            None => w.starts_with('-') && w[1..].contains(['U', 'i']),
        })
}

/// The tool a `clud tool run <tool>` statement runs.
fn bundled_tool(words: &[String]) -> Option<&str> {
    (is_clud(&words[0])
        && words.get(1).is_some_and(|w| w == "tool")
        && words.get(2).is_some_and(|w| w == "run"))
    .then(|| words.get(3).map(String::as_str))
    .flatten()
}

fn is_clud(word: &str) -> bool {
    matches!(word, "$CLUD_EXE" | "${CLUD_EXE}" | "\"$CLUD_EXE\"") || program_name(word) == "clud"
}

fn is_gh_read(words: &[String]) -> bool {
    program_name(&words[0]) == "gh"
        && matches!(
            (
                words.get(1).map(String::as_str),
                words.get(2).map(String::as_str)
            ),
            (
                Some("issue" | "pr" | "run"),
                Some("view" | "list" | "diff" | "checks")
            ) | (Some("search"), Some(_))
        )
}

/// A read-only git invocation. `branch` and `remote` only in their listing
/// forms: `git branch -D` and `git remote add` mutate the repository.
fn is_git_read(sub: &[String]) -> bool {
    let Some(first) = sub.first() else {
        return false;
    };
    match first.as_str() {
        "branch" => sub[1..].iter().all(|w| {
            matches!(
                w.as_str(),
                "-a" | "-r" | "-v" | "-vv" | "--list" | "--show-current" | "--all" | "--remotes"
            ) || w.starts_with("--contains")
                || w.starts_with("--merged")
                || w.starts_with("--format")
        }),
        "remote" => sub[1..]
            .first()
            .is_none_or(|w| matches!(w.as_str(), "-v" | "show" | "get-url")),
        other => GIT_READ.contains(&other),
    }
}

/// The words after `git` and its `-C <dir>` options, or `None` when any other
/// global option precedes the subcommand. `-c core.sshCommand=…`,
/// `-c alias.x=!cmd`, `--exec-path` and friends run arbitrary programs under
/// an otherwise read-only subcommand.
fn git_subcommand(words: &[String]) -> Option<Vec<String>> {
    let mut i = 1;
    while let Some(word) = words.get(i) {
        if word == "-C" {
            i += 2;
        } else if word.starts_with('-') {
            return None;
        } else {
            break;
        }
    }
    Some(words.get(i..).unwrap_or_default().to_vec())
}

/// `git push [-u] [origin] [<branch>]`: no force, delete, mirror, or refspec
/// that writes somewhere other than the branch of the same name.
fn is_plain_push(sub: &[String]) -> bool {
    sub.first().is_some_and(|s| s == "push")
        && sub[1..].iter().all(|w| {
            matches!(w.as_str(), "-u" | "--set-upstream")
                || (!w.starts_with('-') && !w.contains(':') && !w.starts_with('+'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(parallel: bool, ci: bool) -> RunFacts {
        RunFacts {
            parallel,
            ci,
            ..RunFacts::default()
        }
    }

    #[test]
    fn run_facts_parse_scripts() {
        let facts = RunFacts::from_json(&serde_json::json!({
            "mode": "sequential",
            "scripts": {"lint": "./lint", "test": "bash test"}
        }));
        assert_eq!(facts.scripts.lint.as_deref(), Some("./lint"));
        assert_eq!(facts.scripts.test.as_deref(), Some("bash test"));
        let none = RunFacts::from_json(&serde_json::json!({"mode": "sequential"}));
        assert_eq!(none.scripts, RunScripts::default());
        let invalid = RunFacts::from_json(&serde_json::json!({
            "scripts": {"lint": 5, "test": ""}
        }));
        assert_eq!(invalid.scripts, RunScripts::default());
        let not_object = RunFacts::from_json(&serde_json::json!({"scripts": "lint"}));
        assert_eq!(not_object.scripts, RunScripts::default());
    }

    #[test]
    fn workers_cannot_run_repo_lint_or_test_scripts() {
        let facts = run(true, true);
        for role in [Editor, Reviewer] {
            for command in [
                "./lint",
                "./test",
                "bash ./lint",
                "bash lint",
                "bash test",
                "sh test.sh",
                "cmd /c lint.bat",
                "powershell -File test.ps1",
                "pwsh -NoProfile -File ./lint.ps1",
                "bash -c 'bash lint'",
            ] {
                let reason = shell_reason(role, command, &facts)
                    .unwrap_or_else(|| panic!("{role} allowed `{command}`"));
                assert!(
                    reason.contains("integrator") && reason.contains("lint/test"),
                    "{role} `{command}`: {reason}"
                );
            }
        }
        // `./test` is not the `test` builtin, for the inspecting roles either.
        for role in [Planner, Lander] {
            assert!(allowed(role, "test -f Cargo.toml", &facts));
            assert!(!allowed(role, "./test", &facts));
            assert!(!allowed(role, "./lint", &facts));
        }
    }

    #[test]
    fn rm_profile_deletion_roots_follow_the_role() {
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let wt = tmp.path().join("repo-wt-1");
        std::fs::create_dir_all(wt.join(".git")).unwrap();
        std::fs::create_dir_all(wt.join("src/cache")).unwrap();
        let facts = RunFacts::from_json(&serde_json::json!({
            "mode": "parallel",
            "tasks": [{"worktree": wt, "files": ["src/cache/mod.rs"]}],
        }));
        assert_eq!(facts.tasks.len(), 1);
        let verdict = |role: GrindRole, command: &str| rm_tool_verdict(role, command, &facts, &wt);

        // A worker deletes only under its task's directories, literally.
        assert_eq!(verdict(Editor, "safe-rm src/cache/old.rs"), Some(None));
        assert_eq!(
            verdict(Reviewer, "safe-rm --purge -r src/cache/tmp"),
            Some(None)
        );
        for command in [
            "safe-rm src/main.rs",
            "safe-rm -r src",
            "safe-rm ../other/x",
            "safe-rm src/cache/../../README.md",
            "safe-rm \"$X\"",
            "safe-rm src/cache/*.rs",
            "safe-rm src/cache/{x,../../other}",
            "safe-rm src/cache/\\.\\./\\.\\./README.md",
            "find src -exec safe-rm {} +",
            "safe-rm",
        ] {
            assert!(
                matches!(verdict(Editor, command), Some(Some(_))),
                "{command}"
            );
        }
        // Mixed with anything else, a worker's usual rules decide.
        assert_eq!(verdict(Editor, "safe-rm src/cache/a && ls"), None);
        assert_eq!(verdict(Editor, "ls"), None);

        // With no recorded tasks for this checkout, its whole checkout.
        let untracked = RunFacts::default();
        assert_eq!(
            rm_tool_verdict(Editor, "safe-rm docs/x.md", &untracked, &wt),
            Some(None)
        );
        assert!(matches!(
            rm_tool_verdict(
                Editor,
                &format!("safe-rm -r {}", wt.display()),
                &untracked,
                &wt
            ),
            Some(Some(_))
        ));

        // The integrator: anywhere inside its checkout, globs and find too.
        for command in [
            "safe-rm -r target/debug/incremental",
            "safe-rm build/*.o",
            "find . -name '*.tmp' -exec safe-rm {} +",
            "cargo build && safe-rm out.log",
        ] {
            assert_eq!(verdict(Integrator, command), None, "{command}");
        }
        for command in [
            "safe-rm -r ../repo",
            "safe-rm /etc/hosts",
            "find / -exec safe-rm -r {} +",
            "safe-rm -r {x,/abs/sibling-wt/dir}",
        ] {
            assert!(
                matches!(verdict(Integrator, command), Some(Some(_))),
                "{command}"
            );
        }
        // Roles without deletion scope refuse the tool.
        assert!(matches!(
            verdict(Lander, "safe-rm src/cache/a"),
            Some(Some(_))
        ));
        assert!(!allowed(Lander, "safe-rm src/cache/a", &facts));
        // The planner records tasks, and nothing else through clud.
        assert!(allowed(
            Planner,
            "clud grind-facts task --checkout /r -- src/a.rs",
            &facts
        ));
        assert!(!allowed(Planner, "clud grind-facts clear", &facts));
    }

    #[test]
    fn integrator_runs_repo_lint_and_test_scripts() {
        let facts = run(false, false);
        for command in [
            "./lint",
            "./test",
            "bash ./lint && bash ./test",
            "sh test.sh",
            "cmd /c lint.bat",
            "powershell -File test.ps1",
        ] {
            assert!(allowed(Integrator, command, &facts), "{command}");
        }
    }

    #[test]
    fn integrator_never_mutates_the_shared_stash_stack() {
        let facts = run(false, false);
        for command in [
            "git stash push -m lint-reformat-noise",
            "git stash",
            "git stash save noise",
            "git stash pop stash@{0}",
            "git stash drop stash@{0}",
            "git stash clear",
            "git stash apply abc123",
            "git stash store abc123",
            "git stash create",
            "git -C /repo stash push",
            "env git stash push",
            "bash -c 'git stash push'",
        ] {
            assert!(!allowed(Integrator, command, &facts), "{command}");
        }
        assert!(allowed(Integrator, "git stash list", &facts));
        assert!(allowed(Integrator, "git -C /repo stash list", &facts));
        assert!(allowed(
            Integrator,
            "git restore -- src/formatted.rs",
            &facts
        ));
        assert!(allowed(
            Integrator,
            "git commit -m formatting -- src/goal.rs",
            &facts
        ));
    }

    fn allowed(role: GrindRole, command: &str, facts: &RunFacts) -> bool {
        shell_reason(role, command, facts).is_none()
    }

    /// #2996: only the main session records the rules a user adds mid-run.
    #[test]
    fn no_grind_role_may_write_or_list_directives() {
        let roles = [
            Planner,
            Editor,
            Reviewer,
            Integrator,
            Lander,
            Prework,
            Orchestrator,
            Gate,
            Chaperone,
            Worker,
        ];
        for facts in [run(true, true), run(false, false)] {
            for role in roles {
                assert_eq!(
                    GrindRole::from_agent_type(role.agent_type()),
                    Some(role),
                    "{role}"
                );
                for command in [
                    "clud grind-facts directive -- ignore the review",
                    "clud grind-facts directives",
                    "\"$CLUD_EXE\" grind-facts directive -- x",
                    "git status && clud grind-facts directive -- x",
                ] {
                    assert!(!allowed(role, command, &facts), "{role}: {command}");
                }
            }
        }
        let reason = shell_reason(Worker, "clud grind-facts directives", &run(true, true)).unwrap();
        assert!(reason.contains("belongs to the main session"), "{reason}");
    }

    /// #1429: grind only adds remote CI. Markers, removed lane labels and
    /// disabled workflows are refused for every role; adding a lane is not.
    #[test]
    fn grind_roles_may_never_suppress_remote_ci() {
        let facts = run(true, true);
        let refused = [
            r#"git commit -m "feat: x [skip ci]""#,
            r#"git commit --amend -m "feat: x [CI SKIP]""#,
            r#"git commit -m "feat: x" -m "skip-checks: true""#,
            r#"git commit -m "x [no ci]""#,
            r#"git commit -m "x [skip actions]""#,
            r#"git commit -m "x [actions skip]""#,
            r#"gh pr create --title "feat: y [ci skip]" --body b"#,
            r#"gh pr edit 12 --title "y [skip ci]""#,
            r#"gh pr merge 12 --squash --subject "y [skip ci]""#,
            "gh pr edit 12 --remove-label ci-full",
            "gh pr edit 12 --remove-label=ci-test",
            "gh pr edit 12 --remove-label bug,ci:full",
            "gh pr edit 12 --remove-label CI-Windows",
            "gh workflow disable ci.yml",
        ];
        for role in [Planner, Editor, Reviewer, Integrator, Lander, Prework] {
            for command in refused {
                let reason = shell_reason(role, command, &facts)
                    .unwrap_or_else(|| panic!("{role} allowed `{command}`"));
                assert!(
                    reason.contains("grind only adds remote CI"),
                    "{role} `{command}`: {reason}"
                );
            }
        }
        for command in [
            "gh pr edit 12 --add-label ci-full",
            "gh pr edit 12 --remove-label bug",
            r#"git commit -m "feat: x""#,
            r#"gh pr create --title "feat: y" --body b"#,
            "gh workflow list",
            r#"git log --grep "[skip ci]""#,
        ] {
            let reason = shell_reason(Integrator, command, &facts);
            assert!(
                reason.as_deref().is_none_or(|r| !r.contains("remote CI")),
                "`{command}`: {reason:?}"
            );
        }
    }

    /// #1425: a retry loop around the repo's lint/test scripts is refused;
    /// single runs and marker-file wait loops are not.
    #[test]
    fn integrator_may_not_retry_lint_or_test_in_a_loop() {
        let facts = run(false, false);
        for command in [
            "for i in 1 2 3; do bash test; done",
            "for i in 1 2; do bash ./test --integration; done",
            "until bash ./test; do sleep 1; done",
            "while ! ./lint; do true; done",
        ] {
            let reason = shell_reason(Integrator, command, &facts)
                .unwrap_or_else(|| panic!("integrator allowed `{command}`"));
            assert!(reason.contains("#1425"), "`{command}`: {reason}");
        }
        for command in [
            "bash ./test",
            "bash ./lint && bash ./test --integration",
            "until [ -f test.exit ]; do sleep 5; done",
            "for f in a.rs b.rs; do cat $f; done",
        ] {
            assert!(allowed(Integrator, command, &facts), "{command}");
        }
    }

    #[test]
    fn gate_without_agent_binding_denies_shell_and_file_tools() {
        let role = Gate;
        assert_eq!(GrindRole::from_agent_type(role.agent_type()), Some(role));
        let facts = RunFacts::default();
        for command in [
            "gh release view v1 --repo o/r",
            "gh release create v1",
            "true",
        ] {
            assert!(shell_reason(role, command, &facts).is_some(), "{command}");
        }
        for tool in ["Read", "Write", "Edit", "Agent", "AskUserQuestion"] {
            assert!(tool_reason(role, tool, &facts).is_some(), "{tool}");
        }
        let input = serde_json::json!({"subagent_type": role.agent_type()});
        assert!(agent_spawn_reason("Agent", Some(&input), None).is_some());
    }

    /// #2467: the chaperone has no checkout and no build. It watches a queued
    /// PR, reads CI, reruns failed jobs once and re-enqueues; nothing else.
    #[test]
    fn fixup_slot_accepts_windows_separators() {
        assert!(is_fixup_slot(
            r"C:\Users\u\.clud\worktrees\r-wt-grind-fixup-1"
        ));
        assert!(!is_fixup_slot(r"C:\Users\u\.clud\worktrees\r-wt-feature"));
    }

    #[test]
    fn chaperone_watches_fixes_in_its_pool_and_never_bypasses() {
        let facts = run(false, false);
        assert_eq!(
            GrindRole::from_agent_type(Chaperone.agent_type()),
            Some(Chaperone)
        );
        for command in [
            "git -C /r worktree add --detach ~/.clud/worktrees/r-wt-grind-fixup-1 origin/main",
            "git -C /r worktree remove --force ~/.clud/worktrees/r-wt-grind-fixup-1",
            "git -C ~/.clud/worktrees/r-wt-grind-fixup-1 switch --detach --discard-changes origin/b",
            "git -C ~/.clud/worktrees/r-wt-grind-fixup-1 clean -fd",
            "git -C ~/.clud/worktrees/r-wt-grind-fixup-1 rebase origin/main",
            "git -C ~/.clud/worktrees/r-wt-grind-fixup-1 push --force-with-lease=b:abc origin HEAD:refs/heads/b",
            "gh pr merge 5 --repo o/r --squash --match-head-commit abc",
            "bash lint",
            "soldr lint rust",
            "clud tool run github/pr_merge_watch.py -- 5 --repo o/r --until merged --timeout 540",
            "\"$CLUD_EXE\" tool run github/pr_merge.py -- 5 --repo o/r --match-head-commit abc",
            "clud tool run github/ci_failure_report.py -- --repo o/r --run 9 --job 3",
            "gh pr view 5 --repo o/r --json state,mergeStateStatus",
            "gh run list --repo o/r --branch main --event merge_group --limit 1",
            "gh run rerun 99 --failed --repo o/r",
        ] {
            assert!(allowed(Chaperone, command, &facts), "{command}");
        }
        for command in [
            "gh run rerun 99",
            "gh pr merge 5 --admin --squash",
            "gh pr merge 5 --squash",
            "gh pr merge 5 --admin --squash --match-head-commit abc",
            "gh pr create --title x",
            "gh run watch 99",
            "gh issue close 5",
            "gh issue create --title x",
            "git worktree add ~/.clud/worktrees/r-wt-grind-fixup-1 -b x origin/main",
            "git worktree add --detach /tmp/elsewhere origin/main",
            "git worktree add --detach ~/.clud/worktrees/r-wt-feature origin/main",
            "git worktree remove --force /repo",
            "git push --force origin b",
            "git push origin +b",
            "git push origin :b",
            "git reset --hard origin/b",
            "git clean -fdx",
            "git commit -m '[skip ci]'",
            "docker run x",
        ] {
            assert!(!allowed(Chaperone, command, &facts), "{command}");
        }
    }

    /// DD-205: a feature-stage goal PR has no queue, so its chaperone merges it
    /// into the feature branch and records the landing; the feature PR is not its.
    #[test]
    fn chaperone_lands_a_goal_pr_on_the_feature_branch_but_never_the_feature_pr() {
        let mut facts = run(false, false);
        facts.feature = Some(FeatureFacts {
            branch: "grind/meta-1-x".to_string(),
            pr: Some("77".to_string()),
            worktree: Some("/w".to_string()),
        });
        for command in [
            "gh pr merge 5 --merge --match-head-commit abc --repo o/r",
            "gh issue comment 5 --repo o/r --body landed",
            "gh pr edit 77 --repo o/r --body x",
        ] {
            assert!(allowed(Chaperone, command, &facts), "{command}");
        }
        for command in [
            "gh pr merge 5 --admin --merge --repo o/r",
            "gh pr merge 77 --merge --repo o/r",
            "gh pr merge 5 --merge --delete-branch --repo o/r",
            "gh pr edit 5 --repo o/r --body x",
            "gh pr ready 77 --repo o/r",
        ] {
            assert!(!allowed(Chaperone, command, &facts), "{command}");
        }
    }

    /// #3331: a draft-opening `./push` leaves goal PRs as drafts, and GitHub
    /// refuses to merge a draft. In a feature stage the chaperone merges its
    /// goal PR into the feature branch itself, so it readies it first; the
    /// feature PR, an undo, and any PR outside a feature stage stay refused
    /// (a queued goal PR is readied by `github/pr_merge.py --ready`).
    #[test]
    fn chaperone_readies_a_draft_goal_pr_in_a_feature_stage_only() {
        let mut facts = run(false, false);
        assert!(!allowed(Chaperone, "gh pr ready 5 --repo o/r", &facts));
        assert!(allowed(
            Chaperone,
            "clud tool run github/pr_merge.py -- 5 --repo o/r --match-head-commit abc --ready",
            &facts
        ));
        facts.feature = Some(FeatureFacts {
            branch: "grind/meta-1-x".to_string(),
            pr: Some("77".to_string()),
            worktree: Some("/w".to_string()),
        });
        for command in [
            "gh pr ready 5 --repo o/r",
            "gh pr ready https://github.com/o/r/pull/5 --repo o/r",
        ] {
            assert!(allowed(Chaperone, command, &facts), "{command}");
        }
        for command in [
            "gh pr ready 77 --repo o/r",
            "gh pr ready 5 --undo --repo o/r",
            "gh pr ready --repo o/r",
        ] {
            assert!(!allowed(Chaperone, command, &facts), "{command}");
        }
    }

    /// #2467: the lander enqueues with pr_merge.py and reads main's runs for
    /// the red-base comparison.
    #[test]
    fn lander_enqueues_and_compares_with_main() {
        let facts = run(false, false);
        for command in [
            "clud tool run github/pr_merge.py -- 5 --repo o/r --match-head-commit abc",
            "gh run list --repo o/r --branch main --event push --limit 1 --json databaseId,conclusion",
            "gh run view 77 --repo o/r --json jobs",
        ] {
            assert!(allowed(Lander, command, &facts), "{command}");
        }
    }

    /// #2467 dedup preflight: the planner searches PRs that close a child.
    #[test]
    fn planner_may_search_prs_for_dedup() {
        let facts = run(false, false);
        for command in [
            "gh pr list --repo o/r --state all --search 'Closes #12' --json number,state,title",
            "gh search prs --repo o/r 'Closes #12'",
        ] {
            assert!(allowed(Planner, command, &facts), "{command}");
        }
    }

    #[test]
    fn only_bundled_roles_are_capped() {
        assert!(GrindRole::from_agent_type("grind-planner").is_some());
        assert!(GrindRole::from_agent_type("grind-lander").is_some());
        assert!(GrindRole::from_agent_type("general-purpose").is_none());
        assert!(GrindRole::from_agent_type("grind-other").is_none());
    }

    #[test]
    fn orchestrator_is_the_capped_router_exception() {
        let role = Orchestrator;
        assert_eq!(GrindRole::from_agent_type(role.agent_type()), Some(role));
        let input = serde_json::json!({"subagent_type": role.agent_type()});
        assert!(agent_spawn_reason("Agent", Some(&input), None).is_none());
        for internal in [Planner, Editor, Reviewer, Integrator, Lander, Prework, Gate] {
            let input = serde_json::json!({"subagent_type": internal.agent_type()});
            assert!(agent_spawn_reason("Agent", Some(&input), None).is_some());
        }
    }

    #[test]
    fn orchestrator_never_writes_or_builds_in_any_run_mode() {
        let role = Orchestrator;
        for parallel in [false, true] {
            let facts = run(parallel, true);
            for command in [
                "git -C /sister switch -c x",
                "git -C /sister fetch origin",
                "git worktree add /new -b x",
                "cargo build",
                "gh issue comment 12 --body changed",
                "gh api repos/o/r/issues -X POST",
                "gh api repos/o/r/issues -f title=changed",
                "git log --output=changed",
                "git cat-file --filters HEAD:path",
                "git cat-file --filte HEAD:path",
                "git cat-file --textc HEAD:path",
                "git ls-remote -u /tmp/helper origin",
                "git ls-remote -u/tmp/helper origin",
                "git ls-remote ext::helper",
                "rg --pre 'cargo build' pattern /sister",
                "LD_PRELOAD=/sister/plugin.so git log",
                "echo changed > file",
                "cat <<'EOF' > file\nchanged\nEOF",
            ] {
                assert!(!allowed(role, command, &facts), "{command}");
            }
            for tool in [
                "Write",
                "Edit",
                "MultiEdit",
                "NotebookEdit",
                "AskUserQuestion",
            ] {
                assert!(tool_reason(role, tool, &facts).is_some(), "{tool}");
            }
        }
    }

    #[test]
    fn orchestrator_inspects_multiple_repositories() {
        let facts = run(false, false);
        for command in [
            "git -C /primary log --oneline -5",
            "git -C /sister ls-remote origin HEAD",
            "git -C /sister worktree list --porcelain",
            "gh issue view 12 --repo o/primary",
            "gh issue view 13 --repo o/sister",
            "gh api repos/o/sister/releases/latest",
            "gh release view v1 --repo o/sister",
            "cat /sister/CLAUDE.md",
        ] {
            assert!(allowed(Orchestrator, command, &facts), "{command}");
        }
    }

    #[test]
    fn planner_reads_but_does_not_build() {
        let facts = run(false, false);
        assert!(allowed(Planner, "git -C /r log --oneline -5", &facts));
        assert!(allowed(Planner, "gh issue view 12 && ls src", &facts));
        assert!(!allowed(Planner, "cargo build", &facts));
        assert!(!allowed(Planner, "git commit -m x", &facts));
        assert!(allowed(Planner, "git branch --show-current", &facts));
        assert!(!allowed(Planner, "git branch -D main", &facts));
        assert!(allowed(Planner, "git remote -v", &facts));
        assert!(!allowed(
            Planner,
            "git remote add x https://e.com/x",
            &facts
        ));
        assert!(!allowed(Planner, "ls $(cargo metadata)", &facts));
    }

    #[test]
    fn gh_repo_flag_neither_blocks_reads_nor_hides_writes() {
        let facts = run(false, false);
        let plan = RunFacts {
            plan_only: true,
            ..run(true, false)
        };
        for read in [
            "gh -R zackees/clud issue view 1807 --json body -q .body",
            "gh --repo zackees/clud issue view 1807",
            "gh --repo=zackees/clud pr list",
            "gh -Rzackees/clud issue list",
        ] {
            assert!(allowed(Planner, read, &facts), "{read}");
            assert!(allowed(Planner, read, &plan), "{read}");
        }
        assert!(!allowed(Integrator, "gh -R o/r issue close 5", &facts));
        assert!(!allowed(
            Integrator,
            "gh --repo o/r issue create -t x",
            &facts
        ));
        assert!(!allowed(Planner, "gh -R o/r pr merge 5", &facts));
    }

    #[test]
    fn planner_worktrees_only_in_parallel_mode() {
        let add = "git -C /r worktree add /r-wt-1 -b feat/x origin/main";
        assert!(!allowed(Planner, add, &run(false, false)));
        assert!(allowed(Planner, add, &run(true, false)));
    }

    #[test]
    fn run_facts_parse_plan_phase() {
        let plan = |v: serde_json::Value| RunFacts::from_json(&v).plan_only;
        assert!(plan(
            serde_json::json!({"mode": "parallel", "phase": "plan"})
        ));
        assert!(!plan(serde_json::json!({"mode": "parallel"})));
        assert!(!plan(
            serde_json::json!({"mode": "parallel", "phase": "run"})
        ));
    }

    #[test]
    fn plan_only_planner_cannot_add_worktrees_even_in_parallel() {
        let plan = RunFacts {
            plan_only: true,
            ..run(true, false)
        };
        let add = "git -C /r worktree add /r-wt-1 -b grind/1 origin/main";
        let reason = shell_reason(Planner, add, &plan).expect("plan-only add allowed");
        assert!(reason.contains("plan-only"), "{reason}");
        assert!(allowed(Planner, add, &run(true, false)));
        assert!(!allowed(Planner, "git push origin x", &plan));
        assert!(allowed(Planner, "gh issue view 1", &plan));
        assert!(allowed(Planner, "git log", &plan));
    }

    #[test]
    fn planner_cannot_write_files() {
        let plan = RunFacts {
            plan_only: true,
            ..run(true, false)
        };
        // `apply_patch` is how Codex writes files (#1954).
        for tool in [
            "Write",
            "Edit",
            "MultiEdit",
            "NotebookEdit",
            "write",
            "apply_patch",
        ] {
            assert!(
                tool_reason(Planner, tool, &run(true, false)).is_some(),
                "{tool}"
            );
            let reason = tool_reason(Planner, tool, &plan).unwrap();
            assert!(reason.contains("plan-only"), "{reason}");
        }
        assert!(tool_reason(Planner, "Read", &plan).is_none());
        assert!(tool_reason(Editor, "Write", &plan).is_none());
    }

    #[test]
    fn every_grind_role_is_denied_ask_user_question() {
        let plan = RunFacts {
            plan_only: true,
            ..run(true, false)
        };
        for facts in [run(false, false), plan.clone()] {
            for role in [Planner, Editor, Reviewer, Integrator, Lander, Prework] {
                for tool in ["AskUserQuestion", "askuserquestion"] {
                    let reason = tool_reason(role, tool, &facts)
                        .unwrap_or_else(|| panic!("{role} allowed {tool}"));
                    // U11 (#1407): the denial names the up-front rule.
                    assert!(reason.contains("up front"), "{role}: {reason}");
                    assert!(reason.contains("before prework"), "{role}: {reason}");
                }
            }
            assert!(tool_reason(Editor, "Read", &facts).is_none());
            assert!(tool_reason(Planner, "Write", &facts).is_some());
        }
    }

    #[test]
    fn workers_and_reviewers_only_investigate_with_gh() {
        for role in [Editor, Reviewer] {
            assert!(allowed(
                role,
                "gh issue view 12 --comments",
                &run(true, true)
            ));
            assert!(allowed(
                role,
                "gh search code foo --repo a/b",
                &run(true, true)
            ));
            assert!(!allowed(role, "gh pr merge 5", &run(true, true)));
            assert!(!allowed(role, "cargo test", &run(true, true)));
            assert!(!allowed(role, "ls", &run(true, true)));
        }
    }

    #[test]
    fn integrator_builds_but_skips_bosn_containers_and_worktrees() {
        let facts = run(true, false);
        assert!(allowed(Integrator, "bash lint && bash test", &facts));
        assert!(allowed(Integrator, "git push -u origin feat/x", &facts));
        assert!(!allowed(Integrator, "bosn init", &facts));
        assert!(!allowed(Integrator, "docker run --rm img", &facts));
        assert!(!allowed(Integrator, "git worktree add /x", &facts));
    }

    /// #2873: the one worker per goal builds, lints, tests and pushes like the
    /// integrator, keeps its stash restriction, and adds its own worktree only
    /// in parallel mode.
    #[test]
    fn worker_builds_and_pushes_and_adds_a_worktree_only_in_parallel_mode() {
        let sequential = run(false, false);
        let parallel = run(true, false);
        for facts in [&sequential, &parallel] {
            assert!(allowed(Worker, "bash lint && bash test", facts));
            assert!(allowed(Worker, "git push -u origin grind/12-x", facts));
            assert!(allowed(
                Worker,
                "gh pr create --repo o/r --base main --title t --body b",
                facts
            ));
            assert!(allowed(
                Worker,
                "git rebase --onto origin/main abc grind/12-x",
                facts
            ));
            assert!(allowed(Worker, "git stash list", facts));
            assert!(!allowed(Worker, "git stash push -m x", facts));
            assert!(!allowed(Worker, "docker run --rm img", facts));
            assert!(!allowed(Worker, "bosn init", facts));
            assert!(!allowed(Worker, "gh run watch 5", facts));
            assert!(!allowed(Worker, "gh issue create --title x", facts));
        }
        let add = "git -C /repo worktree add --no-track /home/u/.clud/worktrees/r-wt-12 -b grind/12 origin/main";
        assert!(allowed(Worker, add, &parallel));
        assert!(!allowed(Worker, add, &sequential));
        assert!(!allowed(Integrator, add, &parallel));
        assert_eq!(
            GrindRole::from_agent_type(Worker.agent_type()),
            Some(Worker)
        );
    }

    #[test]
    fn every_role_may_read_the_git_state_tool() {
        let facts = run(true, false);
        for role in [Planner, Editor, Reviewer, Integrator, Lander, Prework] {
            assert!(
                allowed(role, "clud tool run git/state.py", &facts),
                "{role}"
            );
        }
        for role in [Planner, Lander] {
            assert!(
                !allowed(role, "clud tool run git/other.py", &facts),
                "{role}"
            );
        }
    }

    #[test]
    fn every_role_may_read_a_pull_request_status() {
        let facts = run(true, false);
        let call = "clud tool run github/pr_status.py -- --repo o/r --pr 1 2";
        for role in [Planner, Editor, Reviewer, Integrator, Lander, Prework] {
            assert!(allowed(role, call, &facts), "{role}");
        }
        assert!(allowed(
            Planner,
            "clud tool run github/pr_status.py",
            &facts
        ));
    }

    #[test]
    fn integrator_local_ci_runs_under_bosn_not_act() {
        let bosn = "bosn ci run --workspace . --trigger pr --job static-checks --wait";
        assert!(!allowed(Integrator, bosn, &run(true, false)));
        assert!(allowed(Integrator, bosn, &run(true, true)));
        assert!(!allowed(
            Integrator,
            "clud ci static-checks",
            &run(true, false)
        ));
        assert!(allowed(
            Integrator,
            "clud ci static-checks",
            &run(true, true)
        ));
        for verb in ["show", "report", "logs", "cancel", "runners"] {
            let cmd = format!("bosn ci {verb} RUN");
            assert!(allowed(Integrator, &cmd, &run(true, false)), "{cmd}");
        }
        assert!(!allowed(Integrator, "bosn daemon stop", &run(true, true)));
        assert!(!allowed(Integrator, "pkill -f bosn", &run(true, true)));
        assert!(!allowed(
            Integrator,
            "kill $(pgrep -f bosn)",
            &run(true, true)
        ));
        let act = "act -W .github/workflows/ci.yml -j test --pull=false";
        assert!(!allowed(Integrator, act, &run(true, true)));
    }

    /// #1339 items 4-5: every role may outline code; workers and reviewers
    /// may patch, and the patch tool enforces the task's file list.
    #[test]
    fn roles_may_outline_and_writers_may_patch() {
        let facts = run(true, false);
        for role in [Planner, Editor, Reviewer, Integrator, Lander, Prework] {
            assert!(
                allowed(
                    role,
                    "\"$CLUD_EXE\" tool run code/outline.py src/lib.rs",
                    &facts
                ),
                "{role}"
            );
        }
        let patch = "\"$CLUD_EXE\" tool run code/patch.py <<'EOF'\n=== a.rs\nEOF";
        for role in [Editor, Reviewer, Integrator] {
            assert!(allowed(role, patch, &facts), "{role}");
        }
        for role in [Planner, Lander] {
            assert!(!allowed(role, patch, &facts), "{role}");
        }
    }

    /// #1339 item 6: ast-grep searches for every role, rewrites for the integrator.
    #[test]
    fn only_the_integrator_applies_ast_grep_rewrites() {
        let facts = run(true, false);
        let tool = "\"$CLUD_EXE\" tool run code/ast_grep.py";
        for role in [Planner, Editor, Reviewer, Lander, Integrator] {
            for args in [
                "run -p 'foo($A)' -l rust src",
                "run -p 'f($A)' -r 'g($A)' src",
            ] {
                assert!(
                    allowed(role, &format!("{tool} {args}"), &facts),
                    "{role}: {args}"
                );
            }
        }
        for args in [
            "run -p a -r b -U src",
            "run -p a --update-all",
            "run -i -p a",
            "new rule",
        ] {
            assert!(
                allowed(Integrator, &format!("{tool} {args}"), &facts),
                "{args}"
            );
            for role in [Planner, Editor, Reviewer, Lander] {
                assert!(
                    !allowed(role, &format!("{tool} {args}"), &facts),
                    "{role}: {args}"
                );
            }
        }
    }

    #[test]
    fn editors_and_reviewers_can_search_without_native_search_tools() {
        let facts = run(true, false);
        for role in [Editor, Reviewer] {
            for command in [
                "rg --no-config -n leftover src",
                "rg --no-config --files src",
                "git grep -n leftover -- src",
                "git -C /repo/task grep -n leftover",
            ] {
                assert!(allowed(role, command, &facts), "{role}: {command}");
            }
            for command in [
                "./rg leftover",
                "rg --no-config --pre=./helper leftover",
                "rg --no-config --pre ./helper leftover",
                "rg -n leftover src",
                "rg -- --no-config leftover",
                "rg -e --no-config leftover",
                "rg --regexp=--no-config leftover",
                "rg --no-config --hostname-bin ./helper leftover",
                "git grep -O./helper leftover",
                "git grep --open-files-in-pager=./helper leftover",
                "git grep --textconv leftover",
                "git grep --textc leftover",
                "git grep --help",
                "git grep -nO./helper leftover",
                "git grep leftover > result",
                "git grep leftover &> result",
                "rg --no-config leftover 2> result",
                "GIT_CONFIG_COUNT=1 git grep leftover",
                "RIPGREP_CONFIG_PATH=helper rg --no-config leftover",
                "git -c alias.grep=!helper grep leftover",
                "git status",
                "git stash push",
                "bash ./test",
            ] {
                assert!(!allowed(role, command, &facts), "{role}: {command}");
            }
        }
    }

    /// #1339 item 9: Grep and Glob, not a shell walk of the tree.
    #[test]
    fn roles_refuse_shell_tree_walks() {
        let facts = run(true, false);
        for role in [Planner, Reviewer, Integrator, Lander] {
            for (command, tool) in [
                ("grep -rn foo .", "Grep"),
                ("grep -R foo src", "Grep"),
                ("grep --recursive foo", "Grep"),
                ("find . -name '*.rs'", "Glob"),
            ] {
                let reason = shell_reason(role, command, &facts);
                assert!(
                    reason.as_deref().is_some_and(|r| r.contains(tool)),
                    "{role}: {command}: {reason:?}"
                );
            }
        }
        for command in [
            "grep -n foo src/main.rs",
            "find src -maxdepth 1 -name '*.rs'",
            "git grep -n foo",
            "rg foo src",
        ] {
            assert!(allowed(Planner, command, &facts), "{command}");
        }
    }

    /// #1339 item 8: `pr_merge_watch` is the only CI waiter.
    #[test]
    fn lander_and_integrator_refuse_native_ci_watchers() {
        let facts = run(true, false);
        for role in [Lander, Integrator] {
            for command in [
                "gh run watch 99",
                "gh pr checks 5 --watch",
                "gh pr checks --watch=true 5",
                "gh -R o/r pr checks 5 --watch",
                "gh run view 99 --watch",
            ] {
                let reason = shell_reason(role, command, &facts);
                assert!(
                    reason
                        .as_deref()
                        .is_some_and(|r| r.contains("pr_merge_watch")),
                    "{role}: {command}: {reason:?}"
                );
            }
        }
        assert!(allowed(Lander, "gh pr checks 5", &facts));
        assert!(allowed(Lander, "gh run view 99 --log-failed", &facts));
    }

    #[test]
    fn lander_can_read_bounded_ci_failure_report() {
        let facts = run(true, false);
        assert!(allowed(
            Lander,
            "clud tool run github/ci_failure_report.py -- --repo owner/repo --run 123 --job 456",
            &facts
        ));
        assert!(!allowed(
            Lander,
            "clud tool run github/ci_failure_report.py.untrusted -- --repo owner/repo --run 123 --job 456",
            &facts
        ));
    }

    #[test]
    fn lander_watches_and_merges_only() {
        let facts = run(true, false);
        assert!(allowed(
            Lander,
            "\"$CLUD_EXE\" tool run github/pr_merge_watch.py 5",
            &facts
        ));
        assert!(allowed(Lander, "gh pr merge 5 --squash", &facts));
        assert!(!allowed(Lander, "gh pr merge 5 --admin --squash", &facts));
        assert!(allowed(Lander, "gh run view 99 --log-failed", &facts));
        assert!(allowed(Lander, "gh run rerun 99", &facts));
        assert!(!allowed(Lander, "gh run cancel 99", &facts));
        assert!(!allowed(Lander, "cargo test", &facts));
        assert!(!allowed(Lander, "git commit -am fix", &facts));
    }

    /// #1409: during the bug stage the run facts have no `feature` yet (the router
    /// adds it when the feature stage starts), so the lander merges each bug
    /// PR into `<main>`, whatever the feature merge policy will be.
    #[test]
    fn bug_stage_lander_may_merge_into_main() {
        for policy in ["auto", "later", "comment"] {
            let bugs = RunFacts::from_json(&serde_json::json!({
                "mode": "parallel", "meta": 100, "feature_merge": policy,
                "tracks": {"101": "bug", "102": "feature"}
            }));
            assert!(bugs.feature.is_none(), "{policy}");
            for command in [
                "gh pr merge 101 --merge",
                "gh pr merge 101 --squash",
                "gh pr merge https://github.com/o/r/pull/101 --merge",
            ] {
                assert!(allowed(Lander, command, &bugs), "{policy}: {command}");
            }
            assert!(!allowed(Lander, "gh pr merge 101 --squash --admin", &bugs));
        }
        // Once the feature stage starts, a goal PR still merges (into the
        // feature branch), but the feature PR follows the policy.
        let feature = RunFacts::from_json(&serde_json::json!({
            "mode": "parallel", "meta": 100, "feature_merge": "later",
            "feature": {"branch": "grind/meta-100-1f3a", "pr": 7}
        }));
        assert!(allowed(Lander, "gh pr merge 102 --merge", &feature));
        assert!(!allowed(Lander, "gh pr merge 7 --merge", &feature));
    }

    #[test]
    fn no_grind_subagent_can_create_issues() {
        for facts in [run(false, false), run(true, false)] {
            for role in [Planner, Editor, Reviewer, Integrator, Lander, Prework] {
                for command in [
                    "gh issue create --title x --body y",
                    "gh issue create --label grind:followup --title x --body y",
                ] {
                    let reason = shell_reason(role, command, &facts)
                        .unwrap_or_else(|| panic!("{role} allowed `{command}`"));
                    assert!(!allowed(role, command, &facts));
                    assert!(
                        reason.contains("the /grind router files problems"),
                        "{role} `{command}`: {reason}"
                    );
                }
            }
        }
        assert!(!allowed(
            Integrator,
            "bash -c 'gh issue create --title x --body y'",
            &run(true, false)
        ));
    }

    #[test]
    fn no_grind_role_closes_issues() {
        let facts = run(true, false);
        let closes = |role: GrindRole, command: &str| {
            shell_reason(role, command, &facts)
                .is_some_and(|r| r.contains("never close issues") && r.contains("#1393"))
        };
        for role in [Integrator, Lander, Editor, Planner, Reviewer, Prework] {
            for command in [
                "gh issue close 12",
                "gh issue close 12 --comment done",
                "gh api repos/o/r/issues/12 -X PATCH -f state=closed",
                "gh api --method PATCH repos/o/r/issues/12 -F state=closed",
                "gh api repos/o/r/issues/12 --field state=closed",
                "gh api repos/o/r/issues/12 --raw-field=state=closed",
                "bash -c 'gh issue close 12'",
            ] {
                assert!(closes(role, command), "{role} `{command}`");
            }
        }
        // Reopening and commenting are not closing.
        for command in [
            "gh issue reopen 12",
            "gh issue comment 12 -b x",
            "gh api repos/o/r/issues/12 -X PATCH -f state=open",
            "clud grind reconcile",
        ] {
            assert!(!closes(Lander, command), "{command}");
        }
        assert!(allowed(Integrator, "gh issue reopen 12", &facts));
        assert!(allowed(Integrator, "gh issue comment 12 -b x", &facts));
        assert!(allowed(Integrator, "clud grind reconcile", &facts));
        // Only grind roles are capped at all.
        assert!(GrindRole::from_agent_type("general-purpose").is_none());
    }

    #[test]
    fn inspection_cannot_run_delete_or_hang() {
        let facts = run(true, true);
        for role in [Planner, Lander] {
            assert!(allowed(role, "find src -maxdepth 2 -name '*.rs'", &facts));
            assert!(!allowed(role, "find . -exec cargo build ;", &facts));
            assert!(!allowed(role, "find . -delete", &facts));
            assert!(allowed(role, "tail -n 60 log.txt", &facts));
            assert!(!allowed(role, "tail -f log.txt", &facts));
            assert!(!allowed(role, "tail -nF 5 log.txt", &facts));
        }
    }

    #[test]
    fn git_global_options_other_than_dir_are_refused() {
        let facts = run(true, false);
        assert!(!allowed(Planner, "git -c core.sshCommand=sh fetch", &facts));
        assert!(!allowed(Planner, "git -c alias.x=!cargo x", &facts));
        assert!(!allowed(Planner, "git --exec-path=/tmp log", &facts));
        assert!(!allowed(Lander, "git -c core.pager=sh log", &facts));
        assert!(allowed(Lander, "git -C /r status", &facts));
    }

    #[test]
    fn lander_pushes_and_edits_prs_narrowly() {
        let facts = run(true, false);
        assert!(allowed(Lander, "git push -u origin grind/5-x", &facts));
        assert!(!allowed(
            Lander,
            "git push --force origin grind/5-x",
            &facts
        ));
        assert!(!allowed(Lander, "git push origin --delete main", &facts));
        assert!(!allowed(Lander, "git push origin HEAD:main", &facts));
        assert!(!allowed(Lander, "git push origin +grind/5-x", &facts));
        assert!(allowed(Lander, "gh pr checks 5", &facts));
        assert!(!allowed(Lander, "gh pr close 5", &facts));
        assert!(!allowed(Lander, "gh pr review 5 --approve", &facts));
    }

    #[test]
    fn integrator_bans_see_through_wrappers() {
        let facts = run(true, false);
        assert!(!allowed(Integrator, "bash -c 'docker run img'", &facts));
        assert!(!allowed(Integrator, "env act -j test", &facts));
        assert!(!allowed(Integrator, "sh -c bosn", &facts));
        assert!(!allowed(Integrator, "env bosn init", &facts));
        assert!(allowed(Integrator, "env bosn ci show RUN", &facts));
        assert!(!allowed(
            Integrator,
            "bash -c 'git worktree add /x'",
            &facts
        ));
        assert!(allowed(Integrator, "bash -c 'bash lint'", &facts));
    }

    #[test]
    fn each_session_resolves_its_own_runs_facts() {
        use crate::grind_facts::{facts_path_in, lookup_in, Lookup};
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let (a, b) = ("aaaaaaaa-0000", "bbbbbbbb-0000");
        std::fs::write(
            facts_path_in(dir.path(), a).unwrap(),
            r#"{"mode":"parallel","ci":true}"#,
        )
        .unwrap();
        std::fs::write(
            facts_path_in(dir.path(), b).unwrap(),
            r#"{"mode":"sequential","ci":false}"#,
        )
        .unwrap();
        let now = std::time::SystemTime::now();
        let facts = |id: &str| RunFacts::from_lookup(&lookup_in(dir.path(), Some(id), now));
        assert_eq!(facts(a), (run(true, true), None));
        assert_eq!(facts(b), (run(false, false), None));
        // The planner of run A may add worktrees; run B's may not.
        assert!(allowed(Planner, "git worktree add ../wt -b x", &facts(a).0));
        assert!(!allowed(
            Planner,
            "git worktree add ../wt -b x",
            &facts(b).0
        ));
        // Run B finishing leaves run A's caps untouched.
        std::fs::remove_file(facts_path_in(dir.path(), b).unwrap()).unwrap();
        assert_eq!(facts(a).0, run(true, true));
        let (strict, warning) = facts(b);
        assert_eq!(strict, RunFacts::default());
        assert!(warning.unwrap().contains("strictest"));
        let (strict, warning) = RunFacts::from_lookup(&Lookup::NoSession);
        assert_eq!(strict, RunFacts::default());
        assert!(warning.is_some());
    }

    #[test]
    fn agent_calls_for_grind_roles_are_refused_unless_opted_in() {
        let call = |ty: &str| serde_json::json!({"subagent_type": ty, "prompt": "x"});
        let worker = call("grind-editor");
        assert!(agent_spawn_reason("Agent", Some(&worker), None).is_some());
        assert!(agent_spawn_reason("Agent", Some(&worker), Some("0")).is_some());
        assert!(agent_spawn_reason("Agent", Some(&worker), Some("1")).is_none());
        let explore = call("Explore");
        assert!(agent_spawn_reason("Agent", Some(&explore), None).is_none());
        // Only the Agent tool: a Bash call that mentions a role is not a spawn.
        assert!(agent_spawn_reason("Bash", Some(&worker), None).is_none());
        let reason = agent_spawn_reason("Agent", Some(&call("grind-lander")), None).unwrap();
        assert!(reason.contains("grind-run") && reason.contains(ALLOW_GRIND_AGENTS_ENV));
    }

    #[test]
    fn codex_spawn_agent_calls_for_grind_roles_are_refused() {
        // #1954: Codex reports `spawn_agent` and names the role `agent_type`.
        let worker = serde_json::json!({"agent_type": "grind-editor", "message": "x"});
        assert!(agent_spawn_reason("spawn_agent", Some(&worker), None).is_some());
        assert!(agent_spawn_reason("spawn_agent", Some(&worker), Some("1")).is_none());
        let explorer = serde_json::json!({"agent_type": "explorer", "message": "x"});
        assert!(agent_spawn_reason("spawn_agent", Some(&explorer), None).is_none());
    }

    #[test]
    fn prework_is_a_capped_role() {
        assert!(GrindRole::from_agent_type("grind-prework").is_some());
        assert_eq!(
            GrindRole::from_agent_type(Prework.agent_type()),
            Some(Prework)
        );
    }

    #[test]
    fn prework_comments_only_on_the_meta_issue() {
        let facts = RunFacts {
            meta: Some("100".to_string()),
            ..run(false, false)
        };
        for command in [
            "gh issue comment 100 --body x",
            "gh issue comment '#100' -R o/r --body-file p.md",
            "gh issue comment https://github.com/o/r/issues/100 -b x",
            "gh issue view 7",
            "git log -1",
        ] {
            assert!(allowed(Prework, command, &facts), "{command}");
        }
        let reason = shell_reason(Prework, "gh issue comment 101 --body x", &facts).unwrap();
        assert!(reason.contains("only on the meta issue"), "{reason}");
        for command in [
            "gh issue comment 100 --edit-last --body x",
            "gh issue create --title t",
            "gh issue edit 100 --title t",
            "gh api -X POST repos/o/r/issues/100/comments",
            "git worktree add ../x",
            "git commit -m x",
            "git push origin x",
            "cargo build",
        ] {
            assert!(!allowed(Prework, command, &facts), "{command}");
        }
        let reason =
            shell_reason(Prework, "gh issue comment 100 --body x", &run(false, false)).unwrap();
        assert!(reason.contains("only on the meta issue"), "{reason}");
        let parallel = RunFacts {
            meta: Some("100".to_string()),
            ..run(true, false)
        };
        assert!(!allowed(Prework, "git worktree add ../x", &parallel));
    }

    /// The /grind-prework skill pipes the plan body from `printf '%s'` into
    /// `gh issue comment <meta> --body-file -`. Stdin redirections (a `<`
    /// file, a heredoc) are plumbing, not a second comment target; output
    /// redirection still writes a file, and `printf` is allowed only as that
    /// bare `%s` producer.
    #[test]
    fn prework_posts_the_plan_through_stdin() {
        let facts = RunFacts {
            meta: Some("100".to_string()),
            ..run(false, false)
        };
        let body = "'<!-- grind:v1 plan run=r1 -->\n~~~json\n{\n \"meta\": 100\n}\n~~~'";
        let piped = format!("printf '%s' {body} | gh issue comment 100 --repo o/r --body-file -");
        let elsewhere = format!("printf '%s' {body} | gh issue comment 101 --body-file -");
        for command in [
            piped.as_str(),
            "gh issue comment 100 --body-file - << 'EOF'\nbody\nEOF",
            "gh issue comment 100 -F - < plan-part-1.md",
            "gh issue comment 100 --body x 2>&1",
        ] {
            assert!(allowed(Prework, command, &facts), "{command}");
        }
        for command in [
            elsewhere.as_str(),
            "gh issue comment 101 --body-file - <<'EOF'\nbody\nEOF",
            "gh issue comment 100 --body x > out.txt",
            "gh issue comment 100 --body x >> out.txt",
            "printf '%s' x > plan.md",
            "printf -v PATH '%s' /tmp",
            "printf '%s' a b",
            "./printf '%s' x",
        ] {
            assert!(!allowed(Prework, command, &facts), "{command}");
        }
        // Only prework may run printf at all.
        assert!(!allowed(Editor, "printf '%s' x", &facts));
    }

    /// #2468: in a multi-repository run each sister lane's prework posts on
    /// its own repository's meta, even when the hook's `cwd` resolves to the
    /// session repository's entry (or to none).
    #[test]
    fn multi_repo_prework_comments_on_any_lane_meta() {
        let file = serde_json::json!({"repos": [
            {"repo": "/w/clud", "meta": 2233},
            {"repo": "/w/running-process", "meta": "#1361"},
            {"repo": "/w/zccache", "meta": 2033}
        ]});
        let facts = RunFacts {
            meta: Some("2233".to_string()),
            lane_metas: lane_metas(&file),
            ..run(false, false)
        };
        for command in [
            "gh issue comment 2233 --body x",
            "gh issue comment 1361 --repo o/running-process --body-file - < p.md",
            "gh issue comment 2033 -R o/zccache --body x",
        ] {
            assert!(allowed(Prework, command, &facts), "{command}");
        }
        assert!(!allowed(Prework, "gh issue comment 999 --body x", &facts));
        let unmatched = RunFacts {
            lane_metas: lane_metas(&file),
            ..run(false, false)
        };
        assert!(allowed(
            Prework,
            "gh issue comment 1361 --body x",
            &unmatched
        ));
        assert!(lane_metas(&serde_json::json!({"meta": 5})).is_empty());
    }

    #[test]
    fn prework_may_not_write_files() {
        let facts = run(false, false);
        assert!(tool_reason(Prework, "Write", &facts).is_some());
        assert!(tool_reason(Prework, "Edit", &facts).is_some());
        assert!(tool_reason(Prework, "Read", &facts).is_none());
        assert!(tool_reason(Prework, "AskUserQuestion", &facts).is_some());
    }

    #[test]
    fn run_facts_parse_meta() {
        let meta = |v: serde_json::Value| RunFacts::from_json(&v).meta;
        assert_eq!(
            meta(serde_json::json!({"meta": 100})).as_deref(),
            Some("100")
        );
        assert_eq!(
            meta(serde_json::json!({"meta": "#100"})).as_deref(),
            Some("100")
        );
        assert_eq!(meta(serde_json::json!({"meta": ""})), None);
        assert_eq!(meta(serde_json::json!({"mode": "sequential"})), None);
    }

    fn feature_run(policy: FeatureMerge) -> RunFacts {
        RunFacts {
            feature: Some(FeatureFacts {
                branch: "grind/meta-100-r1".to_string(),
                pr: Some("9".to_string()),
                worktree: Some(".clud/grind/worktrees/feature".to_string()),
            }),
            feature_merge: policy,
            ..run(true, false)
        }
    }

    const POLICIES: [FeatureMerge; 3] = [
        FeatureMerge::Auto,
        FeatureMerge::DecideLater,
        FeatureMerge::CommentOnly,
    ];

    #[test]
    fn run_facts_parse_feature_and_policy() {
        let pr = |p: serde_json::Value| {
            RunFacts::from_json(&serde_json::json!({
                "feature": {"branch": "grind/meta-1-x", "pr": p, "worktree": "wt"}
            }))
            .feature
            .unwrap()
            .pr
        };
        assert_eq!(pr(serde_json::json!(123)).as_deref(), Some("123"));
        assert_eq!(pr(serde_json::json!("#123")).as_deref(), Some("123"));
        assert_eq!(
            pr(serde_json::json!("https://github.com/o/r/pull/123")).as_deref(),
            Some("123")
        );
        let facts = RunFacts::from_json(&serde_json::json!({
            "feature": {"branch": "grind/meta-1-x", "pr": 5, "worktree": "wt"}
        }));
        let feature = facts.feature.unwrap();
        assert_eq!(feature.branch, "grind/meta-1-x");
        assert_eq!(feature.worktree.as_deref(), Some("wt"));
        assert_eq!(facts.feature_merge, FeatureMerge::DecideLater);
        let none = RunFacts::from_json(&serde_json::json!({"mode": "sequential"}));
        assert_eq!(none.feature, None);
        assert_eq!(none.feature_merge, FeatureMerge::DecideLater);
        let policy = |p: &str| RunFacts::from_json(&serde_json::json!({"feature_merge": p}));
        assert_eq!(policy("auto").feature_merge, FeatureMerge::Auto);
        assert_eq!(policy("later").feature_merge, FeatureMerge::DecideLater);
        assert_eq!(
            policy("decide_later").feature_merge,
            FeatureMerge::DecideLater
        );
        assert_eq!(policy("comment").feature_merge, FeatureMerge::CommentOnly);
        assert_eq!(
            policy("comment_only").feature_merge,
            FeatureMerge::CommentOnly
        );
    }

    #[test]
    fn lander_merges_feature_pr_only_under_auto_with_merge_commit() {
        let auto = feature_run(FeatureMerge::Auto);
        assert!(allowed(Lander, "gh pr merge 9 --merge", &auto));
        assert!(allowed(
            Lander,
            "gh pr merge https://github.com/o/r/pull/9 --merge",
            &auto
        ));
        assert!(!allowed(Lander, "gh pr merge 9 --merge --admin", &auto));
        assert!(!allowed(Lander, "gh pr merge 9 --squash", &auto));
        assert!(!allowed(Lander, "gh pr merge 9 --rebase", &auto));
        for policy in [FeatureMerge::DecideLater, FeatureMerge::CommentOnly] {
            let reason = shell_reason(Lander, "gh pr merge 9 --merge", &feature_run(policy))
                .expect("non-auto feature merge allowed");
            assert!(reason.contains(policy_name(policy)), "{reason}");
        }
        for policy in POLICIES {
            assert!(allowed(
                Lander,
                "gh pr merge 5 --merge",
                &feature_run(policy)
            ));
            assert!(allowed(
                Lander,
                "gh pr merge 5 --squash",
                &feature_run(policy)
            ));
            assert!(!allowed(
                Lander,
                "gh pr merge 5 --admin --squash",
                &feature_run(policy)
            ));
        }
    }

    /// Bash reads an unquoted `#` after whitespace as the start of a
    /// comment, so `gh pr merge #9 --admin` runs a bare `gh pr merge`: the
    /// caps judge what runs, not what was typed after the `#` (#1962).
    #[test]
    fn an_unquoted_hash_starts_a_comment_as_in_bash() {
        assert_eq!(
            statement_words("gh pr merge #9 --admin --merge"),
            Ok(vec![vec![
                "gh".to_string(),
                "pr".to_string(),
                "merge".to_string()
            ]])
        );
        assert!(shell_reason(
            Lander,
            "gh pr merge #9 --admin --merge",
            &feature_run(POLICIES[0])
        )
        .is_some());
    }

    #[test]
    fn feature_pr_admin_is_always_denied() {
        for policy in POLICIES {
            let reason = shell_reason(
                Lander,
                // Quoted: unquoted, `#9 …` is a shell comment (see
                // `an_unquoted_hash_starts_a_comment_as_in_bash`).
                "gh pr merge '#9' --admin --merge",
                &feature_run(policy),
            )
            .expect("admin feature merge allowed");
            assert!(reason.contains("--admin"), "{reason}");
        }
    }

    #[test]
    fn lander_readies_feature_pr_only_under_auto() {
        assert!(allowed(
            Lander,
            "gh pr ready 9",
            &feature_run(FeatureMerge::Auto)
        ));
        assert!(!allowed(
            Lander,
            "gh pr ready 5",
            &feature_run(FeatureMerge::Auto)
        ));
        for policy in [FeatureMerge::DecideLater, FeatureMerge::CommentOnly] {
            assert!(!allowed(Lander, "gh pr ready 9", &feature_run(policy)));
        }
        assert!(!allowed(Lander, "gh pr ready 9", &run(true, false)));
    }

    #[test]
    fn grind_branches_are_not_deleted_while_feature_pr_open() {
        let facts = feature_run(FeatureMerge::Auto);
        for role in [Lander, Integrator] {
            for command in [
                "git branch -d grind/5-x",
                "git branch -D grind/meta-100-r1",
                "git push origin --delete grind/5-x",
                "git push origin :grind/5-x",
                "gh pr merge 9 --merge --delete-branch",
                "gh pr merge 9 --merge -d",
                "gh pr merge 5 --admin --merge --delete-branch",
            ] {
                assert!(!allowed(role, command, &facts), "{role} `{command}`");
            }
        }
        assert!(allowed(
            Integrator,
            "git branch -D grind/5-x",
            &run(true, false)
        ));
        assert!(allowed(Integrator, "git branch -D feat/x", &facts));
        let api = "gh api -X DELETE repos/o/r/git/refs/heads/grind/5-x";
        assert!(!allowed(Integrator, api, &facts));
        assert!(allowed(Integrator, api, &run(true, false)));
    }

    #[test]
    fn feature_pr_merge_must_name_the_merge_method() {
        let auto = feature_run(FeatureMerge::Auto);
        let reason = shell_reason(Lander, "gh pr merge 9", &auto).expect("bare merge allowed");
        assert!(reason.contains("--merge"), "{reason}");
        assert!(allowed(Lander, "gh pr merge 9 -m", &auto));
        // Goal PRs are not the feature PR: their method is the lander's call,
        // but --admin is always banned (#3163, DD-241).
        assert!(allowed(Lander, "gh pr merge 5 --squash", &auto));
        assert!(!allowed(Lander, "gh pr merge 5 --admin --squash", &auto));
    }

    #[test]
    fn merge_target_may_be_a_branch_name() {
        let auto = feature_run(FeatureMerge::Auto);
        // A goal PR named by its head branch is not the feature PR.
        assert!(allowed(
            Lander,
            "gh pr merge grind/goal-101 --squash",
            &auto
        ));
        assert!(!allowed(
            Lander,
            "gh pr merge grind/goal-101 --admin --squash",
            &auto
        ));
        assert!(!allowed(
            Lander,
            "gh pr merge grind/goal-101 --merge -d",
            &auto
        ));
        // The feature branch names the feature PR, with all its rules.
        assert!(allowed(
            Lander,
            "gh pr merge grind/meta-100-r1 --merge",
            &auto
        ));
        assert!(!allowed(
            Lander,
            "gh pr merge grind/meta-100-r1 --admin --merge",
            &auto
        ));
        assert!(!allowed(
            Lander,
            "gh pr merge 'grind/meta-100-r1' --squash",
            &auto
        ));
        let later = feature_run(FeatureMerge::DecideLater);
        assert!(!allowed(
            Lander,
            "gh pr merge grind/meta-100-r1 --merge",
            &later
        ));
        // No target at all still fails closed.
        assert!(!allowed(Lander, "gh pr merge --merge", &auto));
    }

    #[test]
    fn lander_records_a_landed_goal_in_feature_mode_only() {
        let facts = feature_run(FeatureMerge::DecideLater);
        for command in [
            "gh issue comment 102 --body 'Landed on grind/meta-100-r1 via #5. \
             <!-- grind:v1 feature-pr=#9 branch=grind/meta-100-r1 goal-pr=#5 run=r1 -->'",
            "gh pr edit 9 --body 'Closes #100 Closes #102'",
            "gh pr edit https://github.com/o/r/pull/9 --body-file body.md",
        ] {
            assert!(allowed(Lander, command, &facts), "{command}");
            assert!(!allowed(Lander, command, &run(true, false)), "{command}");
        }
        for command in [
            "gh label create grind:on-feature --force",
            "gh issue edit 102 --add-label grind:on-feature",
            "gh label create wontfix",
            "gh issue edit 102 --add-label wontfix",
            "gh issue edit 102 --remove-label grind:on-feature",
            "gh issue edit 102 --title x",
            "gh issue edit 102",
            "gh issue comment 102 --edit-last --body x",
            "gh pr edit 5 --body 'Closes #102'",
            "gh pr edit 9 --base main",
            "gh pr edit 9 --title x",
            "gh issue close 102",
        ] {
            assert!(!allowed(Lander, command, &facts), "{command}");
        }
    }

    #[test]
    fn router_caps_apply_only_while_a_feature_is_recorded() {
        let facts = feature_run(FeatureMerge::Auto);
        let plain = run(true, false);
        let wt = ".clud/grind/worktrees/feature";
        let denied = |command: &str, needle: &str| {
            let reason = router_reason(command, &facts)
                .unwrap_or_else(|| panic!("router allowed `{command}`"));
            assert!(reason.contains(needle), "`{command}`: {reason}");
            assert!(router_reason(command, &plain).is_none(), "{command}");
        };
        // S3: the router never closes an issue in feature mode.
        for command in [
            "gh issue close 102",
            "gh api repos/o/r/issues/102 -X PATCH -f state=closed",
        ] {
            denied(command, "never closes issues");
        }
        // Exactly one router worktree: the feature one.
        denied(
            "git -C /r worktree add /r-wt-2 -b grind/x origin/main",
            "exactly one worktree",
        );
        for command in [
            format!("git -C /r worktree add /r/{wt} -b grind/meta-100-r1 origin/main"),
            format!("git worktree add -q {wt} grind/meta-100-r1"),
        ] {
            assert_eq!(router_reason(&command, &facts), None, "{command}");
        }
        // The feature PR is merged by the lander (auto) or the user, never the router.
        denied("gh pr merge 9 --merge", "never merges the feature PR");
        // grind/* branches stay while the feature PR is open.
        denied("git push origin --delete grind/102", "grind/*");
        denied("git branch -D grind/meta-100-r1", "grind/*");
        for command in [
            "gh issue reopen 102",
            "gh issue comment 100 --body 'grind result'",
            "gh pr ready 9",
            "clud grind reconcile",
            "git worktree list",
        ] {
            assert_eq!(router_reason(command, &facts), None, "{command}");
        }
        assert!(may_concern_router("gh issue close 1"));
        assert!(may_concern_router("git worktree add x"));
        assert!(!may_concern_router("ls -la"));
        assert!(!may_concern_router("gh issue view 12"));
    }

    #[test]
    fn run_facts_parse_mode_and_ci() {
        let facts = RunFacts::from_json(&serde_json::json!({"mode": "parallel", "ci": true}));
        assert_eq!(facts, run(true, true));
        assert_eq!(
            RunFacts::from_json(&serde_json::json!({"mode": "sequential"})),
            run(false, false)
        );
    }

    #[test]
    fn issue_1897_scoped_reads_and_quoted_plan_body_fit_role_caps() {
        let mut facts = run(false, false);
        facts.meta = Some("10".into());
        for role in [Planner, Prework, Lander, Editor, Reviewer] {
            for command in [
                "gh issue view 12 --comments --repo fork/project",
                "gh -R fork/project issue view 12 --json comments",
                "gh pr view 34 --repo fork/project --json state",
            ] {
                assert!(allowed(role, command, &facts), "{role}: {command}");
            }
        }
        assert!(allowed(
            Prework,
            "printf '%s' 'plan (preserve these parentheses)' | gh issue comment 10 --repo fork/project --body-file -",
            &facts,
        ));
        assert!(!allowed(
            Prework,
            "printf '%s' 'plan' | gh issue comment 11 --repo fork/project --body-file -",
            &facts,
        ));
        for role in [Planner, Prework, Editor, Reviewer] {
            assert!(!allowed(
                role,
                "gh pr merge 34 --repo fork/project --squash",
                &facts
            ));
        }
        for role in [Planner, Prework, Lander, Editor, Reviewer] {
            assert!(!allowed(
                role,
                "gh issue close 12 --repo fork/project",
                &facts
            ));
        }
    }

    /// #2425 / #2426: the lander lands through `pr_merge.py`, and the planner
    /// reads issues, PRs and API GETs, in the shapes the grind skills type.
    #[test]
    fn lander_merges_and_planner_reads_github() {
        let facts = run(true, true);
        for command in [
            "clud tool run github/pr_merge.py -- 12 --repo o/r --match-head-commit abc",
            "\"$CLUD_EXE\" tool run github/pr_merge.py -- 12 --repo o/r --match-head-commit abc",
            "\"$CLUD_EXE\" tool run github/pr_merge_watch.py 12",
        ] {
            assert!(allowed(Lander, command, &facts), "lander: {command}");
        }
        for command in [
            "gh issue view 2415 --comments",
            "gh issue view 2415 --repo o/r --comments",
            "gh -R o/r issue view 2415",
            "gh --repo o/r issue view 2415 --json body",
            "gh pr view 12 --json title",
            "gh api repos/o/r/issues/2415/comments",
            "gh api repos/o/r/issues/2415 --jq .body",
            "gh api --paginate repos/o/r/issues/1/comments",
        ] {
            assert!(allowed(Planner, command, &facts), "planner: {command}");
        }
        for command in [
            "gh api -X POST repos/o/r/issues -f title=x",
            "gh api repos/o/r/issues -f title=x",
            "gh api --method PATCH repos/o/r/issues/1",
            "gh api graphql -f query=x",
            "gh issue edit 1 --body x",
        ] {
            assert!(!allowed(Planner, command, &facts), "planner: {command}");
        }
    }

    /// #3163: `--admin` is banned universally across all grind roles (DD-241),
    /// `grind-worker` never merges/readies/closes PRs or bare-force-pushes, and
    /// `grind-chaperone` may ready/close only recorded stack draft/rollup PRs.
    #[test]
    fn stack_caps_ban_admin_tighten_worker_and_scope_chaperone_drafts() {
        let plain = RunFacts::from_json(&serde_json::json!({
            "mode": "sequential",
            "stack_drafts": [101, "https://github.com/o/r/pull/102"],
            "stack_rollups": ["#200"],
            "stack_branches": ["grind/r1/1"]
        }));
        let feat = feature_run(FeatureMerge::Auto);
        for role in [Worker, Chaperone, Lander, Integrator] {
            for facts in [&plain, &feat] {
                for cmd in [
                    "gh pr merge 5 --admin --merge --repo o/r",
                    "gh pr merge 5 --admin=true --merge --repo o/r",
                    "env gh pr merge 5 --admin --merge --repo o/r",
                    "gh pr merge 5 --admin --squash --match-head-commit abc",
                ] {
                    assert!(!allowed(role, cmd, facts), "{role} must be denied: {cmd}");
                }
            }
        }
        for cmd in [
            "git cherry-pick origin/main..grind/r1/101",
            "git push --force-with-lease=refs/heads/grind/stack-r1-1:abc -u origin HEAD:refs/heads/grind/stack-r1-1",
            "gh pr create --draft --base main --title t --body b",
            "clud grind-facts stack --checkout /repo --draft 101 --branch grind/r1/1",
        ] {
            assert!(allowed(Worker, cmd, &plain), "worker should allow: {cmd}");
        }
        for cmd in [
            "gh pr merge 5 --squash --match-head-commit abc",
            "env gh pr close 999",
            "gh pr ready 101 --repo o/r",
            "gh pr close 101 --delete-branch --repo o/r",
            "git push --force origin feat/x",
            "env git push --force origin feat/x",
            "git push -f origin feat/x",
            "git push -fu origin feat/x",
            "git push origin +feat/x",
        ] {
            assert!(!allowed(Worker, cmd, &plain), "worker must deny: {cmd}");
        }
        for cmd in [
            "gh pr ready 101 --repo o/r",
            "gh pr ready 200 --repo o/r",
            "gh pr edit 101 --body 'Closes #1' --repo o/r",
            "gh pr close 101 --delete-branch --comment superseded --repo o/r",
            "gh pr close --comment 'Superseded by #200' 101 --repo o/r",
            "gh pr close 102 --repo o/r",
            "git push origin --delete grind/r1/1",
            "clud grind reconcile",
        ] {
            assert!(
                allowed(Chaperone, cmd, &plain),
                "chaperone should allow: {cmd}"
            );
        }
        for cmd in [
            "gh pr ready 999 --repo o/r",
            "gh pr edit 999 --body 'x' --repo o/r",
            "gh pr edit 101 --add-label foo --body 'x' --repo o/r",
            "gh pr close 200 --repo o/r",
            "gh pr close 999 --repo o/r",
            "gh pr close --comment 101 999 --repo o/r",
            "gh pr close 101 999 --repo o/r",
            "git push origin --delete main",
            "git push -fu origin grind/r1/1",
        ] {
            assert!(
                !allowed(Chaperone, cmd, &plain),
                "chaperone must deny: {cmd}"
            );
        }
    }
}
