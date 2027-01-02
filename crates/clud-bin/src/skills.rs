//! Bundle slash-command "skills" inside the `clud` binary and install them
//! into every supported harness target's global skills directory on launch.
//!
//! Targets are listed in [`SKILL_TARGETS`] — adding support for a new CLI is
//! one entry describing its presence check under `$HOME`, its skills path, its
//! [`HarnessCapability`] set, and its [`InvocationPolicyWriter`].
//!
//! This is the *only* skill installer, over the single source tree
//! `crates/clud-bin/assets/skills/`. It used to share the job with a second
//! module (`skill_install.rs`) that embedded a parallel top-level `skills/`
//! tree; the two forked, wrote the same paths with different bytes, and fought
//! on every launch. See DD-039.
//!
//! A launch or setup creates its selected target. Discovery and sibling
//! refresh require a matching presence check so no other CLI is created.
//! A nonempty skill file the user has taken ownership of (the
//! `managed-by: clud` marker removed) is never overwritten, so user edits
//! survive; a clud-managed copy that has gone stale is refreshed in place.
//!
//! - Claude Code: `~/.claude/skills/` (all capabilities)
//! - Codex: `~/.codex/skills/` (legacy clud-managed copies under
//!   `~/.agents/skills/` are purged best-effort during Codex setup)
//! - Antigravity: `~/.gemini/config/skills/` (Priority 3 global discovery; never mutates
//!   `~/.gemini/config/skills.json`)
//!
//! The asset files live under `crates/clud-bin/assets/skills/` and are
//! embedded at compile time via `include_str!`, so the runtime needs no
//! filesystem access to read the source content.
//!
//! Errors are non-fatal: callers log any failure to stderr and proceed with
//! launch.

use std::io;
use std::path::{Path, PathBuf};

use crate::backend::Backend;

const MANAGED_BY_CLUD_MARKER: &str = "managed-by: clud";

/// A hand patch applied ahead of a release, recognised by its own expiry
/// note (#2483). It promised to last only "until the updated clud binary is
/// installed", but it replaced the marker, so no upgrade ever replaced it.
const PENDING_UPGRADE_NOTE: &str = "preserve until the updated clud binary is installed";

const DO_CODEX_POLICY: &str = include_str!("../assets/skills/do/agents/openai.yaml");
const GRIND_CODEX_POLICY: &str = include_str!("../assets/skills/grind/agents/openai.yaml");
const VIDEO_USE_CODEX_POLICY: &str = include_str!("../assets/skills/video-use/agents/openai.yaml");

const ANTIGRAVITY_PRESENCE_DIRS: &[&str] = &[
    ".gemini/antigravity-cli",
    ".gemini/antigravity",
    ".gemini/antigravity-ide",
    ".gemini/config",
];

/// Whether clud may refresh this installed copy.
fn clud_owned(body: &str) -> bool {
    body.contains(MANAGED_BY_CLUD_MARKER) || body.contains(PENDING_UPGRADE_NOTE)
}

/// Every CLI/harness target that receives clud-managed skills.
/// Decoupled from [`Backend`] so skill targets stay explicit without forcing
/// dead match arms across provider routing and LaunchPlan builders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SkillTarget {
    Claude,
    Codex,
    Antigravity,
}

impl SkillTarget {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Antigravity];

    pub const fn from_backend(backend: Backend) -> Option<Self> {
        match backend {
            Backend::Claude => Some(Self::Claude),
            Backend::Codex => Some(Self::Codex),
            Backend::Antigravity => Some(Self::Antigravity),
            Backend::DeepSeek | Backend::OpenCode | Backend::Crush => None,
        }
    }

    pub const fn settings_key(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }

    pub fn from_settings_key(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "antigravity" | "agy" => Some(Self::Antigravity),
            _ => None,
        }
    }
}

/// Capabilities a target provides and a bundled skill may require.
/// Skill eligibility is a pure predicate: all required capabilities must be
/// present on the target's [`SkillTargetSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HarnessCapability {
    /// Claude Code JS Workflow tool, `~/.claude/{agents,workflows}/`, `/loop`,
    /// and PreToolUse role-cap hooks (`grind` + 8 `grind-*` leaf skills).
    ClaudeGrindRuntime,
    /// Harness `/goal` Stop-hook + verified explicit-only invocation (`do`).
    GoalStopHook,
    /// `clud`-registered `cua` MCP server (`mcp__cua__*`, DD-233).
    CuaMcp,
    /// Ephemeral `clud remote` session config dir (`SessionProxy::seed_agent_config`).
    /// Remote-only skills are deployed ONLY when `clud remote` seeds an isolated
    /// session config dir and are never installed into local `$HOME/.claude`,
    /// `$HOME/.codex`, or `$HOME/.gemini/config` (and stale clud-managed local
    /// copies are purged on upgrade).
    RemoteSession,
}

/// Pure filesystem presence check under `$HOME` (never reads PATH so
/// `clud install-assets --home <dir>` and tempdir tests stay deterministic).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPresence {
    Dir(&'static str),
    AnyDir(&'static [&'static str]),
}

impl TargetPresence {
    pub fn exists_under(self, home: &Path) -> bool {
        match self {
            Self::Dir(rel) => home.join(rel).is_dir(),
            Self::AnyDir(rels) => rels.iter().any(|rel| home.join(rel).is_dir()),
        }
    }
}

/// Per-skill invocation policy, unified onto [`BundledSkill`] instead of a
/// separate hardcoded list in `install_explicit_invocation_policies`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationPolicy {
    AutoDiscoverable,
    ExplicitOnly {
        /// Optional managed `agents/openai.yaml` body for targets using
        /// [`InvocationPolicyWriter::CodexOpenAiYaml`].
        codex_policy_yaml: Option<&'static str>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationPolicyWriter {
    FrontmatterOnly,
    CodexOpenAiYaml,
}

/// Static target registry entry ([`SKILL_TARGETS`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillTargetSpec {
    pub target: SkillTarget,
    pub display_name: &'static str,
    pub presence: TargetPresence,
    /// Home-relative parent of `skills_subdir` (e.g. `.claude`, `.codex`,
    /// `.gemini/config`).
    pub skills_parent_rel: &'static str,
    pub skills_subdir: &'static str,
    pub capabilities: &'static [HarnessCapability],
    pub policy_writer: InvocationPolicyWriter,
    pub installs_claude_files: bool,
    pub purges_legacy_agents_dir: bool,
}

impl SkillTargetSpec {
    /// Resolved skills dir for this target, given a home dir.
    pub fn skills_dir(&self, home: &Path) -> PathBuf {
        home.join(self.skills_parent_rel).join(self.skills_subdir)
    }

    /// True when this target's presence check matches an existing directory
    /// under `home` — used to gate installs so we don't auto-create a target
    /// root the user hasn't installed.
    pub fn is_present(&self, home: &Path) -> bool {
        self.presence.exists_under(home)
    }

    /// True when this target provides the requested capability.
    pub fn has_capability(&self, capability: HarnessCapability) -> bool {
        self.capabilities.contains(&capability)
    }
}

/// Single source of truth for each bundled skill ([`BUNDLED_SKILLS`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundledSkill {
    pub name: &'static str,
    pub skill_md: &'static str,
    pub required_capabilities: &'static [HarnessCapability],
    pub invocation_policy: InvocationPolicy,
}

impl BundledSkill {
    /// True when `spec` provides every capability this skill requires.
    pub fn is_supported_by(&self, spec: &SkillTargetSpec) -> bool {
        self.required_capabilities
            .iter()
            .all(|cap| spec.has_capability(*cap))
    }

    /// True when this skill is gated to ephemeral `clud remote` sessions and
    /// must never be installed into local user homes.
    pub fn is_remote_only(&self) -> bool {
        self.required_capabilities
            .contains(&HarnessCapability::RemoteSession)
    }

    /// True when `spec` can run this skill inside an isolated `clud remote`
    /// session (every required capability is either [`HarnessCapability::RemoteSession`]
    /// or provided by `spec`).
    pub fn is_supported_in_remote_session(&self, spec: &SkillTargetSpec) -> bool {
        self.required_capabilities
            .iter()
            .all(|cap| *cap == HarnessCapability::RemoteSession || spec.has_capability(*cap))
    }
}

/// Targets we install bundled skills into. To support a new CLI: confirm it
/// loads `SKILL.md`-format playbooks from a per-tool skills dir, then append a
/// [`SkillTargetSpec`] entry here.
pub const SKILL_TARGETS: &[SkillTargetSpec] = &[
    SkillTargetSpec {
        target: SkillTarget::Claude,
        display_name: "Claude Code",
        presence: TargetPresence::Dir(".claude"),
        skills_parent_rel: ".claude",
        skills_subdir: "skills",
        capabilities: &[
            HarnessCapability::ClaudeGrindRuntime,
            HarnessCapability::GoalStopHook,
            HarnessCapability::CuaMcp,
        ],
        policy_writer: InvocationPolicyWriter::FrontmatterOnly,
        installs_claude_files: true,
        purges_legacy_agents_dir: false,
    },
    SkillTargetSpec {
        target: SkillTarget::Codex,
        display_name: "Codex",
        presence: TargetPresence::Dir(".codex"),
        skills_parent_rel: ".codex",
        skills_subdir: "skills",
        capabilities: &[HarnessCapability::GoalStopHook, HarnessCapability::CuaMcp],
        policy_writer: InvocationPolicyWriter::CodexOpenAiYaml,
        installs_claude_files: false,
        purges_legacy_agents_dir: true,
    },
    SkillTargetSpec {
        target: SkillTarget::Antigravity,
        display_name: "Antigravity",
        presence: TargetPresence::AnyDir(ANTIGRAVITY_PRESENCE_DIRS),
        skills_parent_rel: ".gemini/config",
        skills_subdir: "skills",
        capabilities: &[],
        policy_writer: InvocationPolicyWriter::FrontmatterOnly,
        installs_claude_files: false,
        purges_legacy_agents_dir: false,
    },
];

/// All skills the binary ships with. Add new entries here when you bundle
/// another `assets/skills/<name>/SKILL.md`.
pub const BUNDLED_SKILLS: &[BundledSkill] = &[
    BundledSkill {
        name: "clud-secret",
        skill_md: include_str!("../assets/skills/clud-secret/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-dell-idrac",
        skill_md: include_str!("../assets/skills/clud-dell-idrac/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-ghd",
        skill_md: include_str!("../assets/skills/clud-ghd/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-local-endpoint",
        skill_md: include_str!("../assets/skills/clud-local-endpoint/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "do",
        skill_md: include_str!("../assets/skills/do/SKILL.md"),
        required_capabilities: &[HarnessCapability::GoalStopHook],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(DO_CODEX_POLICY),
        },
    },
    BundledSkill {
        name: "grind",
        skill_md: include_str!("../assets/skills/grind/SKILL.md"),
        required_capabilities: &[HarnessCapability::ClaudeGrindRuntime],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(GRIND_CODEX_POLICY),
        },
    },
    BundledSkill {
        name: "grind-intake",
        skill_md: include_str!("../assets/skills/grind-intake/SKILL.md"),
        required_capabilities: &[HarnessCapability::ClaudeGrindRuntime],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(GRIND_CODEX_POLICY),
        },
    },
    BundledSkill {
        name: "grind-plan",
        skill_md: include_str!("../assets/skills/grind-plan/SKILL.md"),
        required_capabilities: &[HarnessCapability::ClaudeGrindRuntime],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(GRIND_CODEX_POLICY),
        },
    },
    BundledSkill {
        name: "grind-prework",
        skill_md: include_str!("../assets/skills/grind-prework/SKILL.md"),
        required_capabilities: &[HarnessCapability::ClaudeGrindRuntime],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(GRIND_CODEX_POLICY),
        },
    },
    BundledSkill {
        name: "grind-edit",
        skill_md: include_str!("../assets/skills/grind-edit/SKILL.md"),
        required_capabilities: &[HarnessCapability::ClaudeGrindRuntime],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(GRIND_CODEX_POLICY),
        },
    },
    BundledSkill {
        name: "grind-review",
        skill_md: include_str!("../assets/skills/grind-review/SKILL.md"),
        required_capabilities: &[HarnessCapability::ClaudeGrindRuntime],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(GRIND_CODEX_POLICY),
        },
    },
    BundledSkill {
        name: "grind-integrate",
        skill_md: include_str!("../assets/skills/grind-integrate/SKILL.md"),
        required_capabilities: &[HarnessCapability::ClaudeGrindRuntime],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(GRIND_CODEX_POLICY),
        },
    },
    BundledSkill {
        name: "grind-land",
        skill_md: include_str!("../assets/skills/grind-land/SKILL.md"),
        required_capabilities: &[HarnessCapability::ClaudeGrindRuntime],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(GRIND_CODEX_POLICY),
        },
    },
    BundledSkill {
        name: "grind-cron",
        skill_md: include_str!("../assets/skills/grind-cron/SKILL.md"),
        required_capabilities: &[HarnessCapability::ClaudeGrindRuntime],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(GRIND_CODEX_POLICY),
        },
    },
    BundledSkill {
        name: "clud-issue",
        skill_md: include_str!("../assets/skills/clud-issue/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-meta-issue",
        skill_md: include_str!("../assets/skills/clud-meta-issue/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-issue-triage",
        skill_md: include_str!("../assets/skills/clud-issue-triage/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-fix-quick",
        skill_md: include_str!("../assets/skills/clud-fix-quick/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-review",
        skill_md: include_str!("../assets/skills/clud-review/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-step-back",
        skill_md: include_str!("../assets/skills/clud-step-back/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-ci-sentinel",
        skill_md: include_str!("../assets/skills/clud-ci-sentinel/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-git",
        skill_md: include_str!("../assets/skills/clud-git/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-git-diff",
        skill_md: include_str!("../assets/skills/clud-git-diff/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-pr-stack",
        skill_md: include_str!("../assets/skills/clud-pr-stack/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-edit",
        skill_md: include_str!("../assets/skills/clud-edit/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-python-lint-deadcode",
        skill_md: include_str!("../assets/skills/clud-python-lint-deadcode/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-release-preflight",
        skill_md: include_str!("../assets/skills/clud-release-preflight/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-tag-release",
        skill_md: include_str!("../assets/skills/clud-tag-release/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-docker-rust-app-dev",
        skill_md: include_str!("../assets/skills/clud-docker-rust-app-dev/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-windows-trash",
        skill_md: include_str!("../assets/skills/clud-windows-trash/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-extern-repos",
        skill_md: include_str!("../assets/skills/clud-extern-repos/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-bosn",
        skill_md: include_str!("../assets/skills/clud-bosn/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-preloop",
        skill_md: include_str!("../assets/skills/clud-preloop/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-omarchy",
        skill_md: include_str!("../assets/skills/clud-omarchy/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-improve",
        skill_md: include_str!("../assets/skills/clud-improve/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-docker-mac-x86",
        skill_md: include_str!("../assets/skills/clud-docker-mac-x86/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-docker-linux-build",
        skill_md: include_str!("../assets/skills/clud-docker-linux-build/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-docker-recover",
        skill_md: include_str!("../assets/skills/clud-docker-recover/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-os-debug",
        skill_md: include_str!("../assets/skills/clud-os-debug/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-computer-use",
        skill_md: include_str!("../assets/skills/clud-computer-use/SKILL.md"),
        required_capabilities: &[HarnessCapability::CuaMcp],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-hermes-install",
        skill_md: include_str!("../assets/skills/clud-hermes-install/SKILL.md"),
        required_capabilities: &[HarnessCapability::RemoteSession],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "clud-mcp",
        skill_md: include_str!("../assets/skills/clud-mcp/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    },
    BundledSkill {
        name: "video-use",
        skill_md: include_str!("../assets/skills/video-use/SKILL.md"),
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(VIDEO_USE_CODEX_POLICY),
        },
    },
];

/// Bundled skills that have been retired. Entries stay here after the
/// `assets/skills/<name>/` source is deleted so an upgrade cleans the copies
/// already written into user homes — removing a [`BUNDLED_SKILLS`] entry
/// alone stops *new* installs but leaves every existing one in place, and a
/// stale skill keeps being offered to the agent forever.
///
/// This is deliberately an explicit list rather than "sweep any clud-managed
/// skill dir not in [`BUNDLED_SKILLS`]". An orphan sweep looks tempting and is
/// destructive: skills such as `coding-standards` and `verification-loop` were
/// installed by a since-removed bundler (62a26e4), still carry the marker, and
/// are still in daily use. A sweep would also delete newer skills whenever an
/// older clud binary ran. Retirement is a decision, not an inference.
pub const PURGED_BUNDLED_SKILLS: &[&str] = &[
    "grind-work",
    "clud-loop",
    "clud-docker-rust-app",
    "clud-pr",
    "clud-fix",
    "clud-do",
    "clud-pr-merge",
    "clud-meta-work",
];

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("could not resolve user home directory")]
    NoHomeDir,
    #[error("io error: {0}")]
    Io(io::Error),
}

impl From<io::Error> for InstallError {
    fn from(e: io::Error) -> Self {
        InstallError::Io(e)
    }
}

/// Result of an install pass into a single target's skills dir.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct InstallReport {
    pub installed: Vec<&'static str>,
    pub skipped_existing: Vec<&'static str>,
    /// Clud-managed copies rewritten because the bundled body changed.
    pub refreshed: Vec<&'static str>,
    /// User-owned copies (also in `skipped_existing`) whose body differs from
    /// the bundle. Their companion workflow and agents still refresh, so the
    /// launch warns about the skew (#2436).
    pub user_owned_diverged: Vec<&'static str>,
}

/// Result of a legacy/retired/unsupported skill cleanup pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LegacyPurgeReport {
    pub removed: Vec<&'static str>,
    pub preserved: Vec<&'static str>,
    pub failed: Vec<&'static str>,
}

/// Full outcome of synchronizing one skill target under a home directory.
#[derive(Debug, PartialEq, Eq)]
pub struct TargetSyncReport {
    pub target: SkillTarget,
    pub skills: InstallReport,
    pub purged_retired: LegacyPurgeReport,
    pub purged_unsupported: LegacyPurgeReport,
    pub claude_files: Option<crate::claude_files::InstallReport>,
}

/// Static spec for a [`SkillTarget`].
pub fn target_spec(target: SkillTarget) -> &'static SkillTargetSpec {
    SKILL_TARGETS
        .iter()
        .find(|spec| spec.target == target)
        .expect("SKILL_TARGETS must cover every SkillTarget variant")
}

/// Static spec for a [`Backend`], or `None` if that backend has no global
/// skill-discovery target yet.
pub fn target_for_backend(backend: Backend) -> Option<&'static SkillTargetSpec> {
    SkillTarget::from_backend(backend).map(target_spec)
}

/// All [`SkillTargetSpec`]s whose presence check matches under `home`.
pub fn active_targets(home: &Path) -> Vec<&'static SkillTargetSpec> {
    SKILL_TARGETS
        .iter()
        .filter(|spec| spec.is_present(home))
        .collect()
}

/// All bundled skills supported by `spec` in local homes.
pub fn supported_skills(spec: &SkillTargetSpec) -> Vec<BundledSkill> {
    BUNDLED_SKILLS
        .iter()
        .copied()
        .filter(|skill| skill.is_supported_by(spec))
        .collect()
}

/// All bundled skills supported by `spec` inside an isolated `clud remote`
/// session, including remote-only skills gated by
/// [`HarnessCapability::RemoteSession`].
pub fn supported_remote_skills(spec: &SkillTargetSpec) -> Vec<BundledSkill> {
    BUNDLED_SKILLS
        .iter()
        .copied()
        .filter(|skill| skill.is_supported_in_remote_session(spec))
        .collect()
}

/// Install bundled skills into every target whose presence check matches under
/// `$HOME`. Used by `clud install-assets`.
pub fn ensure_installed() -> Result<Vec<(&'static SkillTargetSpec, InstallReport)>, InstallError> {
    let home = crate::home::user_home().ok_or(InstallError::NoHomeDir)?;
    ensure_installed_at(&home)
}

pub fn ensure_installed_at(
    home: &Path,
) -> Result<Vec<(&'static SkillTargetSpec, InstallReport)>, InstallError> {
    let _ = purge_stale_agents_skills(home, BUNDLED_SKILLS);
    let _ = purge_retired_bundled_skills(home, PURGED_BUNDLED_SKILLS);
    let mut results = Vec::new();
    for spec in active_targets(home) {
        let report = install_for_spec(home, spec)?.0;
        results.push((spec, report));
    }
    Ok(results)
}

pub fn ensure_installed_for_backend(
    backend: Backend,
) -> Result<Option<(&'static SkillTargetSpec, InstallReport)>, InstallError> {
    let home = crate::home::user_home().ok_or(InstallError::NoHomeDir)?;
    ensure_installed_for_backend_at(&home, backend)
}

pub fn ensure_installed_for_backend_at(
    home: &Path,
    backend: Backend,
) -> Result<Option<(&'static SkillTargetSpec, InstallReport)>, InstallError> {
    let Some(target) = SkillTarget::from_backend(backend) else {
        let _ = purge_retired_bundled_skills(home, PURGED_BUNDLED_SKILLS);
        return Ok(None);
    };
    ensure_installed_for_target_at(home, target)
}

pub fn ensure_installed_for_target_at(
    home: &Path,
    target: SkillTarget,
) -> Result<Option<(&'static SkillTargetSpec, InstallReport)>, InstallError> {
    let spec = target_spec(target);
    if spec.purges_legacy_agents_dir {
        let _ = purge_stale_agents_skills(home, BUNDLED_SKILLS);
    }
    // Sweeps every target's skills dir: a retired skill installed under Codex
    // or Antigravity must not survive because the user now only launches Claude.
    let _ = purge_retired_bundled_skills(home, PURGED_BUNDLED_SKILLS);
    if !spec.is_present(home) {
        return Ok(None);
    }
    let (report, _) = install_for_spec(home, spec)?;
    Ok(Some((spec, report)))
}

/// Synchronize one target's managed skills (plus `claude_files` when
/// `spec.installs_claude_files` is set) and return a full [`TargetSyncReport`].
pub fn sync_target_at(
    home: &Path,
    target: SkillTarget,
) -> Result<Option<TargetSyncReport>, InstallError> {
    if !target_spec(target).is_present(home) {
        return Ok(None);
    }
    install_primary_at(home, target).map(Some)
}

/// An explicit launch or setup is proof of intent even on a fresh home.
/// `install_to` creates the root before Claude companions are installed.
pub fn install_primary_at(
    home: &Path,
    target: SkillTarget,
) -> Result<TargetSyncReport, InstallError> {
    let spec = target_spec(target);
    if spec.purges_legacy_agents_dir {
        let _ = purge_stale_agents_skills(home, BUNDLED_SKILLS);
    }
    let purged_retired = purge_retired_bundled_skills(home, PURGED_BUNDLED_SKILLS);
    let (skills, purged_unsupported) = install_for_spec(home, spec)?;
    let claude_files = if spec.installs_claude_files {
        crate::claude_files::ensure_installed_at(home)?
    } else {
        None
    };
    Ok(TargetSyncReport {
        target,
        skills,
        purged_retired,
        purged_unsupported,
        claude_files,
    })
}

fn install_for_spec(
    home: &Path,
    spec: &SkillTargetSpec,
) -> Result<(InstallReport, LegacyPurgeReport), InstallError> {
    let purged_unsupported = purge_unsupported_bundled_skills(home, spec);
    let supported = supported_skills(spec);
    let skills_dir = spec.skills_dir(home);
    let report = install_to(&skills_dir, &supported)?;
    if spec.policy_writer == InvocationPolicyWriter::CodexOpenAiYaml {
        install_explicit_invocation_policies(&skills_dir, &supported)?;
    }
    Ok((report, purged_unsupported))
}

/// Codex reads invocation policy from `agents/openai.yaml`, not `SKILL.md`.
/// Preserve user-owned policy files while refreshing copies installed by clud.
fn install_explicit_invocation_policies(
    base: &Path,
    skills: &[BundledSkill],
) -> Result<(), InstallError> {
    for skill in skills {
        let InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(policy),
        } = skill.invocation_policy
        else {
            continue;
        };
        let skill_dir = base.join(skill.name);
        let skill_md = skill_dir.join("SKILL.md");
        let Ok(skill_body) = std::fs::read_to_string(&skill_md) else {
            continue;
        };
        if !skill_body.contains(MANAGED_BY_CLUD_MARKER) {
            continue;
        }
        let agents_dir = skill_dir.join("agents");
        let path = agents_dir.join("openai.yaml");
        match std::fs::read_to_string(&path) {
            Ok(existing) if !existing.contains(MANAGED_BY_CLUD_MARKER) => continue,
            Ok(existing) if normalize(&existing) == normalize(policy) => continue,
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => continue,
            existing => {
                std::fs::create_dir_all(&agents_dir)?;
                publish_asset(&path, policy, existing.is_err())?;
            }
        }
    }
    Ok(())
}

/// Install a named subset of [`BUNDLED_SKILLS`] into `<root>/skills/` (used by
/// session-scoped overlays such as Antigravity's `--add-dir` overlay).
pub(crate) fn install_selected_under(
    root: &Path,
    names: &[&str],
) -> Result<InstallReport, InstallError> {
    if names.is_empty() {
        return Ok(InstallReport::default());
    }
    let selected: Vec<BundledSkill> = BUNDLED_SKILLS
        .iter()
        .copied()
        .filter(|skill| names.contains(&skill.name))
        .collect();
    install_to(&root.join("skills"), &selected)
}

/// Stage beside the destination. A racing first install must not clobber a
/// file created since the ownership check. Drop cleans up on every error.
pub(crate) fn publish_asset(path: &Path, body: &str, missing: bool) -> io::Result<()> {
    stage_asset(path, missing, |file| file.write_all(body.as_bytes()))
}

fn stage_asset(
    path: &Path,
    missing: bool,
    write: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut temp = kernal_api::platform::fs::TemporaryFile::in_directory(parent, ".tmp")?;
    write(&mut temp)?;
    if missing {
        match temp.persist_noclobber(path) {
            Err(e) if e.error.kind() != io::ErrorKind::AlreadyExists => return Err(e.error),
            _ => return Ok(()),
        }
    }
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Install the given skills into `base/<name>/SKILL.md`.
///
/// Four states per skill, and only the third one writes to an existing file:
/// - **Missing** — write the embedded copy, report `installed`.
/// - **User-owned** (the `managed-by: clud` marker was stripped, or the file
///   was hand-authored) — never touched, reported `skipped_existing`.
/// - **Empty (interrupted install) or managed and stale** — `refreshed`. The
///   caller is what surfaces this to the user; see `launch_setup.rs`.
/// - **Ours and current** — no write at all, reported `skipped_existing`.
///   Equality is modulo whitespace, so line-ending drift is not a change.
///
/// The no-write-when-current arm is load-bearing: it is what makes a repeat
/// launch a total no-op. `real_bundle_install_is_idempotent` pins it.
pub fn install_to(base: &Path, skills: &[BundledSkill]) -> Result<InstallReport, InstallError> {
    let mut report = InstallReport::default();
    for skill in skills {
        let skill_dir = base.join(skill.name);
        let skill_md = skill_dir.join("SKILL.md");
        match std::fs::read_to_string(&skill_md) {
            // Never installed here: write it.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&skill_dir)?;
                publish_asset(&skill_md, skill.skill_md, true)?;
                report.installed.push(skill.name);
            }
            // Present but unreadable (non-UTF-8, permissions): it is not ours
            // to overwrite, so leave it alone (#1906).
            Err(_) => {
                report.skipped_existing.push(skill.name);
            }
            // A copy the user has taken ownership of (marker stripped, or
            // hand-authored): never touch it.
            Ok(existing) if !existing.is_empty() && !clud_owned(&existing) => {
                if normalize(&existing) != normalize(skill.skill_md) {
                    report.user_owned_diverged.push(skill.name);
                }
                report.skipped_existing.push(skill.name);
            }
            // Ours, and current. Compared modulo whitespace so a checkout or
            // editor that rewrote LF to CRLF does not read as a real change —
            // otherwise every launch on such a home rewrites the file and
            // reports an update that changed nothing.
            Ok(existing)
                if existing == skill.skill_md
                    || normalize(&existing) == normalize(skill.skill_md) =>
            {
                report.skipped_existing.push(skill.name);
            }
            // Ours, and stale. Without this arm an edit to a bundled skill
            // only ever reaches users who never installed it — every
            // existing home keeps the version it first got, forever.
            Ok(_) => {
                publish_asset(&skill_md, skill.skill_md, false)?;
                report.refreshed.push(skill.name);
            }
        }
    }
    Ok(report)
}

/// Whitespace-tolerant equality. Collapses runs of whitespace (including a
/// CRLF-vs-LF difference) into single spaces and trims the ends, so `"a  b\r\n"`
/// and `"a b"` compare equal.
///
/// Deliberately not shared with `tool_install.rs`'s identical helper: the two
/// answer different questions (skill bodies vs. tool scripts) and coupling them
/// would mean a tuning change for one silently retargets the other.
fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Remove clud-managed bundled skills that `spec` does not support (for
/// example, Claude-only `grind*` copies previously installed under
/// `~/.codex/skills/`).
///
/// Sweeps only skills declared in [`BUNDLED_SKILLS`] where
/// `!skill.is_supported_by(spec)` — never an orphan sweep. Preserves the
/// four-state ownership invariant: deletes `<name>/SKILL.md` (and
/// `<name>/agents/openai.yaml` on [`InvocationPolicyWriter::CodexOpenAiYaml`]
/// targets) only while each file still carries `managed-by: clud`, and removes
/// parent directories only when empty.
pub fn purge_unsupported_bundled_skills(home: &Path, spec: &SkillTargetSpec) -> LegacyPurgeReport {
    let skills_dir = spec.skills_dir(home);
    let mut report = LegacyPurgeReport::default();
    if !skills_dir.is_dir() {
        return report;
    }
    let clean_codex_policy = spec.policy_writer == InvocationPolicyWriter::CodexOpenAiYaml;
    for skill in BUNDLED_SKILLS
        .iter()
        .filter(|skill| !skill.is_supported_by(spec))
    {
        let skill_dir = skills_dir.join(skill.name);
        let skill_md = skill_dir.join("SKILL.md");
        if skill_md.is_file() {
            purge_managed_skill_dir(&skill_dir, skill.name, clean_codex_policy, &mut report);
        } else if clean_codex_policy {
            let _ = purge_managed_codex_policy(&skill_dir);
            let _ = std::fs::remove_dir(&skill_dir);
        }
    }
    report
}

fn purge_managed_skill_dir(
    skill_dir: &Path,
    name: &'static str,
    clean_codex_policy: bool,
    report: &mut LegacyPurgeReport,
) {
    let skill_md = skill_dir.join("SKILL.md");
    let body = match std::fs::read_to_string(&skill_md) {
        Ok(body) => body,
        Err(_) => {
            report.failed.push(name);
            return;
        }
    };
    if !body.contains(MANAGED_BY_CLUD_MARKER) {
        report.preserved.push(name);
        return;
    }
    if clean_codex_policy {
        let _ = purge_managed_codex_policy(skill_dir);
    }
    match std::fs::remove_file(&skill_md) {
        Ok(()) => {
            report.removed.push(name);
            let _ = std::fs::remove_dir(skill_dir);
        }
        Err(_) => report.failed.push(name),
    }
}

fn purge_managed_codex_policy(skill_dir: &Path) -> bool {
    let agents_dir = skill_dir.join("agents");
    let policy_path = agents_dir.join("openai.yaml");
    if !policy_path.is_file() {
        return false;
    }
    let Ok(body) = std::fs::read_to_string(&policy_path) else {
        return false;
    };
    if !body.contains(MANAGED_BY_CLUD_MARKER) {
        return false;
    }
    if std::fs::remove_file(&policy_path).is_ok() {
        let _ = std::fs::remove_dir(&agents_dir);
        true
    } else {
        false
    }
}

/// Remove stale clud-managed skill copies from `~/.agents/skills/`.
///
/// Clud used to install Codex skills under `~/.agents/skills/` based on an
/// expected cross-vendor skill location. Codex actually loads from
/// `~/.codex/skills/`, so the agents-dir copies were inert duplicates. The
/// cleanup is deliberately best effort and conservative: it only touches
/// directories named after currently bundled clud skills, and only removes
/// a `SKILL.md` that still carries the clud ownership marker. Any unrelated
/// files in the skill directory (and Antigravity's `~/.gemini/config/skills/`
/// or workspace `.agents/skills.json`) are left untouched.
pub fn purge_stale_agents_skills(home: &Path, skills: &[BundledSkill]) -> LegacyPurgeReport {
    let stale_dir = home.join(".agents").join("skills");
    let mut report = LegacyPurgeReport::default();
    if !stale_dir.is_dir() {
        return report;
    }

    for skill in skills {
        let skill_dir = stale_dir.join(skill.name);
        let skill_md = skill_dir.join("SKILL.md");
        if !skill_md.is_file() {
            continue;
        }
        purge_managed_skill_dir(&skill_dir, skill.name, false, &mut report);
    }

    let _ = std::fs::remove_dir(&stale_dir);
    report
}

/// Remove retired bundled skills from every target's skills dir.
///
/// Same conservative discipline as [`purge_stale_agents_skills`]: only
/// directories named in [`PURGED_BUNDLED_SKILLS`] are considered, and only a
/// `SKILL.md` still carrying the clud ownership marker is deleted. A user who
/// edited or hand-wrote the file keeps it. Unrelated files in the skill
/// directory are left alone, so the directory itself only disappears when it
/// held nothing but our `SKILL.md`.
pub fn purge_retired_bundled_skills(home: &Path, retired: &[&'static str]) -> LegacyPurgeReport {
    let mut report = LegacyPurgeReport::default();
    for spec in SKILL_TARGETS {
        let skills_dir = spec.skills_dir(home);
        if !skills_dir.is_dir() {
            continue;
        }
        for name in retired {
            let skill_dir = skills_dir.join(name);
            let skill_md = skill_dir.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            purge_managed_skill_dir(&skill_dir, name, false, &mut report);
        }
    }
    report
}

/// Directory where `clud install hermes` writes the bundled `clud-mcp` skill.
pub fn hermes_mcp_skill_dir(hermes_home: &Path) -> PathBuf {
    hermes_home.join("skills").join("clud-mcp")
}

/// Install the bundled `clud-mcp` integration skill into a Hermes home directory
/// (`<hermes_home>/skills/clud-mcp/SKILL.md`) without modifying user config,
/// credentials, or user-owned skill files.
pub fn install_hermes_mcp_skill(hermes_home: &Path) -> Result<InstallReport, InstallError> {
    install_selected_under(hermes_home, &["clud-mcp"])
}

#[cfg(test)]
#[path = "skills_tests.rs"]
mod tests;
