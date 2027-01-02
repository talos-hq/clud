use super::*;
use kernal_api::platform::fs::TemporaryDirectory;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    name: String,
    description: String,
    #[serde(default)]
    triggers: Vec<String>,
}

fn frontmatter_yaml<'a>(skill_name: &str, skill_md: &'a str) -> &'a str {
    let Some(after_open) = skill_md
        .strip_prefix("---\r\n")
        .or_else(|| skill_md.strip_prefix("---\n"))
    else {
        panic!("skill {skill_name} must start with YAML frontmatter");
    };
    let Some(end) = after_open.find("\n---") else {
        panic!("skill {skill_name} missing closing YAML frontmatter marker");
    };
    &after_open[..end]
}

fn parse_frontmatter(skill: &BundledSkill) -> SkillFrontmatter {
    serde_yaml::from_str(frontmatter_yaml(skill.name, skill.skill_md))
        .unwrap_or_else(|err| panic!("skill {} has invalid YAML frontmatter: {err}", skill.name))
}

fn fake_skill(name: &'static str, skill_md: &'static str) -> BundledSkill {
    BundledSkill {
        name,
        skill_md,
        required_capabilities: &[],
        invocation_policy: InvocationPolicy::AutoDiscoverable,
    }
}

fn fake_skills() -> Vec<BundledSkill> {
    vec![
        fake_skill("alpha", "alpha body\n"),
        fake_skill("beta", "beta body\n"),
    ]
}

#[test]
fn do_and_grind_skills_install_with_explicit_only_invocation() {
    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    install_to(base, BUNDLED_SKILLS).unwrap();
    install_explicit_invocation_policies(base, BUNDLED_SKILLS).unwrap();

    for name in [
        "do",
        "grind",
        "grind-intake",
        "grind-plan",
        "grind-prework",
        "grind-edit",
        "grind-review",
        "grind-integrate",
        "grind-land",
        "grind-cron",
        "video-use",
    ] {
        let body = std::fs::read_to_string(base.join(name).join("SKILL.md")).unwrap();
        assert!(body.contains("disable-model-invocation: true"), "{name}");
        let policy = std::fs::read_to_string(base.join(name).join("agents/openai.yaml")).unwrap();
        assert!(
            policy.contains("allow_implicit_invocation: false"),
            "{name}"
        );
    }

    let user_policy = base.join("grind/agents/openai.yaml");
    std::fs::write(&user_policy, "policy:\n  allow_implicit_invocation: true\n").unwrap();
    install_explicit_invocation_policies(base, BUNDLED_SKILLS).unwrap();
    assert_eq!(
        std::fs::read_to_string(user_policy).unwrap(),
        "policy:\n  allow_implicit_invocation: true\n"
    );

    let user_skill = base.join("do/SKILL.md");
    std::fs::write(&user_skill, "user-owned do skill\n").unwrap();
    let do_policy = base.join("do/agents/openai.yaml");
    std::fs::write(&do_policy, "# managed-by: clud\nold policy\n").unwrap();
    install_explicit_invocation_policies(base, BUNDLED_SKILLS).unwrap();
    assert_eq!(
        std::fs::read_to_string(do_policy).unwrap(),
        "# managed-by: clud\nold policy\n"
    );
}

#[test]
fn credential_prompt_skill_remains_automatically_discoverable_after_install() {
    let dir = TemporaryDirectory::new().unwrap();
    install_to(dir.path(), BUNDLED_SKILLS).unwrap();
    install_explicit_invocation_policies(dir.path(), BUNDLED_SKILLS).unwrap();
    let body = std::fs::read_to_string(dir.path().join("clud-secret/SKILL.md")).unwrap();
    assert!(!body.contains("disable-model-invocation: true"));
    assert!(!dir.path().join("clud-secret/agents/openai.yaml").exists());
}

#[test]
fn computer_use_skill_is_automatically_invocable_after_install() {
    // DD-233: computer use is baked in, so the model must reach the skill on
    // its own, under both Claude and Codex policy files.
    let dir = TemporaryDirectory::new().unwrap();
    install_to(dir.path(), BUNDLED_SKILLS).unwrap();
    install_explicit_invocation_policies(dir.path(), BUNDLED_SKILLS).unwrap();
    let body = std::fs::read_to_string(dir.path().join("clud-computer-use/SKILL.md")).unwrap();
    assert!(body.contains(MANAGED_BY_CLUD_MARKER));
    assert!(!body.contains("disable-model-invocation"));
    assert!(!dir
        .path()
        .join("clud-computer-use/agents/openai.yaml")
        .exists());
}

#[test]
fn computer_use_skill_names_the_server_the_recovery_commands_and_the_limits() {
    let bundled = BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == "clud-computer-use")
        .expect("clud-computer-use must be bundled (DD-233)");
    let skill = bundled.skill_md;
    let parsed = parse_frontmatter(bundled);
    assert_eq!(parsed.name, "clud-computer-use");
    assert!(!parsed.triggers.is_empty());
    let flat = skill.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "mcp__cua__",
        "clud computer-use install",
        "clud computer-use status",
        "clud computer-use grant",
        "computer_use/ensure.py",
        "manifest.json",
        "Wayland",
        "XWayland",
        "Accessibility and Screen Recording",
        "Session 0",
        "untrusted",
    ] {
        assert!(flat.contains(needle), "skill lacks {needle:?}");
    }
    // The directive the launch appends must name this skill.
    assert!(crate::computer_use::DIRECTIVE.contains("clud-computer-use"));
}

#[test]
fn installs_when_missing() {
    let dir = TemporaryDirectory::new().unwrap();
    let report = install_to(dir.path(), &fake_skills()).unwrap();
    assert_eq!(report.installed, vec!["alpha", "beta"]);
    assert!(report.skipped_existing.is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("alpha/SKILL.md")).unwrap(),
        "alpha body\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("beta/SKILL.md")).unwrap(),
        "beta body\n"
    );
}

#[test]
fn skips_existing_and_preserves_user_edits() {
    let dir = TemporaryDirectory::new().unwrap();
    let alpha_dir = dir.path().join("alpha");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::write(alpha_dir.join("SKILL.md"), "USER EDIT").unwrap();

    let report = install_to(dir.path(), &fake_skills()).unwrap();
    assert_eq!(report.installed, vec!["beta"]);
    assert_eq!(report.skipped_existing, vec!["alpha"]);
    assert_eq!(
        std::fs::read_to_string(alpha_dir.join("SKILL.md")).unwrap(),
        "USER EDIT",
        "existing user content must not be overwritten"
    );
    assert_eq!(report.user_owned_diverged, vec!["alpha"]);
}

#[test]
fn user_owned_copy_matching_bundle_is_not_reported_diverged() {
    let dir = TemporaryDirectory::new().unwrap();
    let alpha_dir = dir.path().join("alpha");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::write(alpha_dir.join("SKILL.md"), "alpha body\n").unwrap();

    let report = install_to(dir.path(), &fake_skills()).unwrap();
    assert_eq!(report.skipped_existing, vec!["alpha"]);
    assert!(report.user_owned_diverged.is_empty());
}

#[test]
fn refreshes_a_stale_clud_managed_copy() {
    // The bug this closes: a user who installed clud-issue months ago
    // kept the interview-era body forever, because install skipped any
    // existing file. Editing the bundled skill reached nobody.
    let dir = TemporaryDirectory::new().unwrap();
    let managed = [fake_skill("alpha", "<!-- managed-by: clud -->\nnew body\n")];
    let alpha_dir = dir.path().join("alpha");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::write(
        alpha_dir.join("SKILL.md"),
        "<!-- managed-by: clud -->\nold body\n",
    )
    .unwrap();

    let report = install_to(dir.path(), &managed).unwrap();

    assert_eq!(report.refreshed, vec!["alpha"]);
    assert!(report.installed.is_empty());
    assert!(report.skipped_existing.is_empty());
    assert_eq!(
        std::fs::read_to_string(alpha_dir.join("SKILL.md")).unwrap(),
        "<!-- managed-by: clud -->\nnew body\n"
    );

    // Second pass is quiet.
    let again = install_to(dir.path(), &managed).unwrap();
    assert!(again.refreshed.is_empty());
    assert_eq!(again.skipped_existing, vec!["alpha"]);
}

#[test]
fn refresh_never_touches_a_copy_whose_marker_the_user_removed() {
    let dir = TemporaryDirectory::new().unwrap();
    let managed = [fake_skill("alpha", "<!-- managed-by: clud -->\nnew body\n")];
    let alpha_dir = dir.path().join("alpha");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::write(alpha_dir.join("SKILL.md"), "mine now\n").unwrap();

    let report = install_to(dir.path(), &managed).unwrap();

    assert_eq!(report.skipped_existing, vec!["alpha"]);
    assert!(report.refreshed.is_empty());
    assert_eq!(
        std::fs::read_to_string(alpha_dir.join("SKILL.md")).unwrap(),
        "mine now\n",
        "dropping the marker is how a user claims ownership"
    );
}

#[test]
fn install_never_overwrites_a_non_utf8_user_skill() {
    let dir = TemporaryDirectory::new().unwrap();
    let managed = [fake_skill("alpha", "<!-- managed-by: clud -->\nnew body\n")];
    let alpha_dir = dir.path().join("alpha");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::write(alpha_dir.join("SKILL.md"), b"caf\xe9\n").unwrap();

    let report = install_to(dir.path(), &managed).unwrap();

    assert!(report.installed.is_empty());
    assert_eq!(report.skipped_existing, vec!["alpha"]);
    assert_eq!(
        std::fs::read(alpha_dir.join("SKILL.md")).unwrap(),
        b"caf\xe9\n"
    );
}

#[test]
fn bundled_skills_all_carry_the_ownership_marker() {
    // Refresh keys on the marker; a bundled skill without one would be
    // installed and then never updated again.
    for skill in BUNDLED_SKILLS {
        assert!(
            skill.skill_md.contains(MANAGED_BY_CLUD_MARKER),
            "skill {} is missing the `{MANAGED_BY_CLUD_MARKER}` marker",
            skill.name
        );
    }
}

#[test]
fn idempotent_second_pass_is_a_noop() {
    let dir = TemporaryDirectory::new().unwrap();
    let first = install_to(dir.path(), &fake_skills()).unwrap();
    assert_eq!(first.installed.len(), 2);
    let second = install_to(dir.path(), &fake_skills()).unwrap();
    assert!(second.installed.is_empty());
    assert_eq!(second.skipped_existing, vec!["alpha", "beta"]);
}

/// The regression test for #844. `idempotent_second_pass_is_a_noop` above
/// proves the *algorithm* is idempotent using synthetic skills; this proves
/// the *shipped bundle* is, which is where the bug actually lived. A body
/// that fails to round-trip through write-then-read — missing marker, or
/// on-disk bytes that don't compare equal to `skill_md` — makes every launch
/// rewrite the file and print a green `[clud] updated /<name>` that changed
/// nothing. That ran for months against real users.
#[test]
fn real_bundle_install_is_idempotent() {
    let dir = TemporaryDirectory::new().unwrap();

    let first = install_to(dir.path(), BUNDLED_SKILLS).unwrap();
    assert_eq!(first.installed.len(), BUNDLED_SKILLS.len());
    assert!(first.refreshed.is_empty());

    let second = install_to(dir.path(), BUNDLED_SKILLS).unwrap();
    assert!(
        second.installed.is_empty(),
        "reinstalled on second pass: {:?}",
        second.installed
    );
    assert!(
        second.refreshed.is_empty(),
        "second pass reported a refresh with nothing changed: {:?}",
        second.refreshed
    );
    assert_eq!(second.skipped_existing.len(), BUNDLED_SKILLS.len());
}

/// A CRLF-vs-LF difference is not a real change. Without the whitespace
/// tolerance in `install_to`, a home whose checkout or editor rewrote line
/// endings would be "refreshed" on every single launch — the same
/// user-visible symptom as #844, from a different cause.
#[test]
fn line_ending_drift_is_not_a_refresh() {
    let dir = TemporaryDirectory::new().unwrap();
    let skills = fake_skills();
    install_to(dir.path(), &skills).unwrap();

    let path = dir.path().join("alpha/SKILL.md");
    let crlf = std::fs::read_to_string(&path)
        .unwrap()
        .replace('\n', "\r\n");
    std::fs::write(&path, &crlf).unwrap();

    let report = install_to(dir.path(), &skills).unwrap();
    assert!(
        report.refreshed.is_empty(),
        "line-ending drift was treated as a real change: {:?}",
        report.refreshed
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        crlf,
        "a no-op pass must not rewrite the file"
    );
}

#[test]
fn creates_missing_parent_dirs() {
    let dir = TemporaryDirectory::new().unwrap();
    let nested = dir.path().join("a/b/c");
    let report = install_to(&nested, &fake_skills()).unwrap();
    assert_eq!(report.installed, vec!["alpha", "beta"]);
    assert!(nested.join("alpha/SKILL.md").exists());
}

/// The bundled assets must be non-empty — `include_str!` would fail at
/// build time on a missing file, but a 0-byte file would silently ship.
#[test]
fn bundled_skills_are_non_empty() {
    assert!(!BUNDLED_SKILLS.is_empty());
    for s in BUNDLED_SKILLS {
        assert!(!s.skill_md.trim().is_empty(), "skill {} is empty", s.name);
        assert!(
            s.skill_md.contains("managed-by: clud"),
            "skill {} missing managed-by marker",
            s.name
        );
    }
}

#[test]
fn bundled_skill_frontmatter_is_valid_yaml() {
    assert!(!BUNDLED_SKILLS.is_empty());
    for skill in BUNDLED_SKILLS {
        let frontmatter = parse_frontmatter(skill);
        assert_eq!(
            frontmatter.name, skill.name,
            "skill {} frontmatter name must match BUNDLED_SKILLS entry",
            skill.name
        );
        assert!(
            !frontmatter.description.trim().is_empty(),
            "skill {} missing frontmatter description",
            skill.name
        );
        assert!(
            !frontmatter.triggers.is_empty(),
            "skill {} missing frontmatter triggers",
            skill.name
        );
    }
}

#[test]
fn bundled_includes_all_known_skills() {
    let names: Vec<&str> = BUNDLED_SKILLS.iter().map(|s| s.name).collect();
    assert!(!names.contains(&"clud-meta-work"));
    for expected in [
        "grind",
        "do",
        "grind-intake",
        "grind-plan",
        "grind-edit",
        "grind-review",
        "grind-integrate",
        "grind-land",
        "grind-cron",
        "clud-issue",
        "clud-meta-issue",
        "clud-issue-triage",
        "clud-fix-quick",
        "clud-review",
        "clud-step-back",
        "clud-ci-sentinel",
        "clud-release-preflight",
        "clud-tag-release",
        "clud-docker-rust-app-dev",
        "clud-windows-trash",
        "clud-extern-repos",
        "clud-omarchy",
        "clud-improve",
        "clud-docker-mac-x86",
        "clud-docker-recover",
        "clud-bosn",
        "clud-preloop",
        "clud-local-endpoint",
        "clud-ghd",
    ] {
        assert!(
            names.contains(&expected),
            "missing bundled skill {expected}"
        );
    }
}

#[test]
fn clud_pr_stack_skill_captures_draft_attested_rollup_workflow() {
    let bundled = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-pr-stack")
        .expect("clud-pr-stack must be bundled");
    let parsed = parse_frontmatter(bundled);
    assert_eq!(parsed.name, "clud-pr-stack");
    assert!(!parsed.triggers.is_empty());

    let flat = flattened("clud-pr-stack");
    for required in [
        "N/5",
        "Attested; queued for stacked rollup PR",
        "gh pr create --draft",
        "Closes #<p1>",
        "RED -> GREEN",
        "\"$CLUD_EXE\" gc branches --retire",
        "Never admin-merge (`--admin`)",
        "Do NOT use `/clud-pr-stack` when:",
        "gh pr ready",
        "merge queue",
        "Do you want to push this PR (or PR stack(s)) to the merge queue?",
    ] {
        assert!(
            flat.contains(required),
            "clud-pr-stack skill missing required guidance: {required:?}"
        );
    }
}

#[test]
fn pr_delivery_skills_enforce_merge_queue_push_and_ambiguity_question() {
    let question = "Do you want to push this PR (or PR stack(s)) to the merge queue?";
    for skill_name in ["clud-pr-stack", "clud-git", "clud-fix-quick"] {
        let flat = flattened(skill_name);
        assert!(
            flat.contains(question),
            "{skill_name} must raise the ambiguity question {question:?}"
        );
        assert!(
            flat.contains("gh pr ready"),
            "{skill_name} must document flipping draft PRs to ready before queueing"
        );
        assert!(
            flat.contains("merge queue"),
            "{skill_name} must direct pushed changes into the merge queue"
        );
    }
}

#[test]
fn bundled_includes_dell_idrac_skill() {
    assert!(BUNDLED_SKILLS
        .iter()
        .any(|skill| skill.name == "clud-dell-idrac"));
}

/// An agent that skips one of these exposes the model to the LAN, sends a real
/// credential to it, or calls a text-only endpoint ready for agent work.
#[test]
fn local_endpoint_skill_keeps_the_endpoint_private_and_probes_tool_calls() {
    let skill = bundled_skill_md("clud-local-endpoint");
    for required in [
        "-p 127.0.0.1:8000:8080",
        "env -u ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN=local",
        "ENABLE_TOOL_SEARCH=false",
        "CLAUDE_CODE_SUBAGENT_MODEL=local",
        "`stop_reason` to be `tool_use`",
    ] {
        assert!(
            skill.contains(required),
            "clud-local-endpoint skill lacks required guidance: {required:?}"
        );
    }
}

/// An agent that skips one of these retries a refused call, stalls on it, or
/// spends the quota that every session on the account shares.
#[test]
fn ghd_skill_covers_refusals_and_bulk_reads() {
    let skill = flattened("clud-ghd");
    for required in [
        "ghd-refusal:",
        "github_budget_low",
        "ghd daemon status",
        "ghd --wait SECONDS gh",
        "Never write a sleep loop",
        "no absolute path to the real `gh`",
        "Count first.",
        "Stop at the first refusal or 403.",
    ] {
        assert!(
            skill.contains(required),
            "clud-ghd skill lacks required guidance: {required:?}"
        );
    }
}

#[test]
fn hermes_install_skill_is_auto_invocable_and_forbids_deleting_user_settings() {
    let dir = TemporaryDirectory::new().unwrap();
    install_to(dir.path(), BUNDLED_SKILLS).unwrap();
    install_explicit_invocation_policies(dir.path(), BUNDLED_SKILLS).unwrap();

    let body = std::fs::read_to_string(dir.path().join("clud-hermes-install/SKILL.md")).unwrap();
    assert!(body.contains(MANAGED_BY_CLUD_MARKER));
    assert!(
        !body.contains("disable-model-invocation"),
        "clud-hermes-install must remain automatically invocable"
    );
    assert!(
        !dir.path()
            .join("clud-hermes-install/agents/openai.yaml")
            .exists(),
        "clud-hermes-install must not emit an explicit-only Codex policy"
    );

    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "Never Delete or Overwrite User Settings Without Explicit Request",
        "OPENROUTER_API_KEY",
        "TELEGRAM_BOT_TOKEN",
        "config.yaml",
        "auth.json",
        "CLUD_REMOTE_PROXY_ORIGIN",
        "hermes setup",
        "hermes desktop",
        "backup",
        "RED -> GREEN",
    ] {
        assert!(
            flat.contains(needle),
            "clud-hermes-install skill lacks required guidance: {needle:?}"
        );
    }
    for target in SkillTarget::ALL {
        assert!(
            !supported_skills(target_spec(target))
                .iter()
                .any(|skill| skill.name == "clud-hermes-install"),
            "clud-hermes-install must not be deployed locally for {target:?}"
        );
    }
    assert!(
        supported_remote_skills(target_spec(SkillTarget::Claude))
            .iter()
            .any(|skill| skill.name == "clud-hermes-install"),
        "clud remote sessions must seed clud-hermes-install"
    );
    assert!(
        crate::remote_connect::proxy::REMOTE_SESSION_DIRECTIVE.contains("clud-hermes-install")
            && crate::remote_connect::proxy::REMOTE_SESSION_DIRECTIVE
                .contains("without an explicit user request"),
        "clud remote session directive must name clud-hermes-install and the no-delete rule"
    );
}

/// Issue #531: the Docker-recovery skill must trigger on the failure
/// modes from the incident (engine pipe absent, WSL/Docker startup
/// failures, Docker VM disk/memory questions) and must carry the
/// non-destructive, config-driven storage guidance from the follow-up
/// comment. Locks the load-bearing guarantees into the embedded body.
#[test]
fn clud_docker_recover_skill_is_non_destructive_and_config_driven() {
    let skill = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-docker-recover")
        .expect("clud-docker-recover must be bundled")
        .skill_md;

    for required in [
        "\"$CLUD_EXE\" tool run docker/docker_recover.py doctor",
        "read-only",
        "CustomWslDistroDir",
        "DataFolder",
        "never compacts, prunes, deletes, resets, or",
        "images and volumes",
        "attempts = 10, interval = 2s",
    ] {
        assert!(
            skill.contains(required),
            "clud-docker-recover skill missing required guidance: {required:?}"
        );
    }
}

#[test]
fn bundled_skills_include_red_green_rule() {
    for skill in BUNDLED_SKILLS {
        assert!(
            skill.skill_md.contains("RED -> GREEN"),
            "skill {} must include the RED -> GREEN code-change rule",
            skill.name
        );
    }
}

#[test]
fn clud_improve_files_concrete_reports_without_generic_prompt() {
    let skill = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-improve")
        .expect("clud-improve must be bundled")
        .skill_md;

    for required in [
        "Concrete report means file directly",
        "Bare manual invocation asks once",
        "If the skill was auto-selected and the current user message already contains a concrete clud report, use that message as the report.",
    ] {
        assert!(
            skill.contains(required),
            "clud-improve skill missing argument-aware filing guidance: {required}"
        );
    }
}

/// The worktree-teardown guarantees this pins used to live in `clud-pr`.
/// That skill was retired (superseded by the harness `/goal` hook), and
/// `clud-git` is now the single source of truth for the worktree / branch /
/// process-audit playbook — so the guardrail follows the playbook rather
/// than retiring with its old host. The failure this prevents is real and
/// Windows-specific: a blind `rm -rf` retry loop papers over a process
/// holding a file open instead of identifying and stopping it.
#[test]
fn clud_git_teardown_requires_process_audit() {
    let skill = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-git")
        .expect("clud-git must be bundled")
        .skill_md;

    for required in [
        "Process audit before destructive removal.",
        "Never blind-loop `rm -rf`.",
        "\"$CLUD_EXE\" trash",
    ] {
        assert!(
            skill.contains(required),
            "clud-git skill missing process-audit teardown guidance: {required}"
        );
    }
}

/// #1481: a clean non-fast-forward push race is recovered (fetch, normal
/// rebase, one retry) instead of blocking, and force-push stays forbidden.
#[test]
fn clud_fix_quick_recovers_push_races_without_force() {
    let skill = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-fix-quick")
        .expect("clud-fix-quick must be bundled")
        .skill_md;

    for required in [
        "## Push-Race Recovery",
        "`git rebase origin/<branch>`",
        "`git rebase --abort`",
        "exactly once. A second\n   rejection: stop",
        "No force-push, ever.",
        "Never force-push (`--force`, `--force-with-lease`, `+refspec`)",
    ] {
        assert!(
            skill.contains(required),
            "clud-fix-quick missing push-race recovery guidance: {required}"
        );
    }
    assert!(
        !skill.contains("surface the divergence and stop"),
        "clud-fix-quick must not block on a clean push race"
    );
}

#[test]
fn retired_skills_are_not_also_bundled() {
    // A name in both lists would install and then immediately purge on
    // every launch, or purge-then-reinstall depending on call order.
    let bundled: Vec<&str> = BUNDLED_SKILLS.iter().map(|s| s.name).collect();
    for retired in PURGED_BUNDLED_SKILLS {
        assert!(
            !bundled.contains(retired),
            "{retired} is retired but still bundled"
        );
    }
}

#[test]
fn clud_loop_is_retired() {
    assert!(
        PURGED_BUNDLED_SKILLS.contains(&"clud-loop"),
        "clud-loop must stay in the purge list so upgrades clean old homes"
    );
}

#[test]
fn purge_removes_retired_skill_from_every_target() {
    let home = TemporaryDirectory::new().unwrap();
    let mut dirs = Vec::new();
    for spec in SKILL_TARGETS {
        let dir = spec.skills_dir(home.path()).join("clud-loop");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: clud-loop\n---\n<!-- managed-by: clud -->\n",
        )
        .unwrap();
        dirs.push(dir);
    }

    let report = purge_retired_bundled_skills(home.path(), &["clud-loop"]);

    assert_eq!(report.removed.len(), SKILL_TARGETS.len());
    assert!(report.failed.is_empty());
    for dir in dirs {
        assert!(!dir.exists(), "{} should be gone", dir.display());
    }
}

#[test]
fn purge_preserves_a_skill_the_user_owns() {
    let home = TemporaryDirectory::new().unwrap();
    let dir = SKILL_TARGETS[0].skills_dir(home.path()).join("clud-loop");
    std::fs::create_dir_all(&dir).unwrap();
    // No `managed-by: clud` marker: the user hand-wrote or edited this.
    std::fs::write(dir.join("SKILL.md"), "---\nname: clud-loop\n---\nmine\n").unwrap();

    let report = purge_retired_bundled_skills(home.path(), &["clud-loop"]);

    assert_eq!(report.preserved, vec!["clud-loop"]);
    assert!(report.removed.is_empty());
    assert!(dir.join("SKILL.md").is_file());
}

#[test]
fn purge_is_idempotent_and_quiet_when_nothing_is_installed() {
    let home = TemporaryDirectory::new().unwrap();
    let report = purge_retired_bundled_skills(home.path(), PURGED_BUNDLED_SKILLS);
    assert!(report.removed.is_empty());
    assert!(report.preserved.is_empty());
    assert!(report.failed.is_empty());
}

/// `clud-pr`, `clud-fix`, `clud-do` and `clud-pr-merge` were retired because
/// the harness `/goal` Stop hook does their orchestration natively. They stay
/// in the purge list so upgrades clean the copies already sitting in user
/// homes — dropping a name from here would strand it there forever, which is
/// the leak [`PURGED_BUNDLED_SKILLS`] exists to close.
///
/// `clud-pr-merge` is the one that needs the explicit pin: it was never in
/// [`BUNDLED_SKILLS`], only in the deleted `skill_install.rs` registry, so
/// nothing else in this file would notice it going missing.
#[test]
fn goal_superseded_skills_stay_retired() {
    for retired in ["clud-pr", "clud-fix", "clud-do", "clud-pr-merge"] {
        assert!(
            PURGED_BUNDLED_SKILLS.contains(&retired),
            "{retired} must stay in the purge list so upgrades clean old homes"
        );
    }
}

/// Two entries with the same `name` would race to write the same
/// `<name>/SKILL.md`, and which one won would depend on registry order.
/// Ported from the deleted `skill_install.rs`, which was the only registry
/// that checked this.
#[test]
fn bundled_skill_names_are_unique() {
    let mut names: Vec<&str> = BUNDLED_SKILLS.iter().map(|s| s.name).collect();
    names.sort_unstable();
    let before = names.len();
    names.dedup();
    assert_eq!(
        before,
        names.len(),
        "duplicate skill name in BUNDLED_SKILLS"
    );
}

#[test]
fn skill_targets_cover_all_variants_with_unique_settings_keys() {
    assert_eq!(SKILL_TARGETS.len(), SkillTarget::ALL.len());
    let mut seen_targets = std::collections::HashSet::new();
    let mut seen_keys = std::collections::HashSet::new();
    for spec in SKILL_TARGETS {
        assert!(
            seen_targets.insert(spec.target),
            "duplicate target {:?}",
            spec.target
        );
        let key = spec.target.settings_key();
        assert!(seen_keys.insert(key), "duplicate settings_key {key}");
        assert_eq!(SkillTarget::from_settings_key(key), Some(spec.target));
        assert_eq!(
            SkillTarget::from_settings_key(&key.to_ascii_uppercase()),
            Some(spec.target)
        );
    }
    for target in SkillTarget::ALL {
        assert!(seen_targets.contains(&target), "missing {target:?}");
        assert_eq!(target_spec(target).target, target);
    }
    assert_eq!(
        SkillTarget::from_settings_key("agy"),
        Some(SkillTarget::Antigravity)
    );
    assert_eq!(SkillTarget::from_settings_key("unknown"), None);
    assert_eq!(
        SkillTarget::from_backend(Backend::Claude),
        Some(SkillTarget::Claude)
    );
    assert_eq!(
        SkillTarget::from_backend(Backend::Codex),
        Some(SkillTarget::Codex)
    );
    assert_eq!(
        SkillTarget::from_backend(Backend::Antigravity),
        Some(SkillTarget::Antigravity)
    );
    assert_eq!(SkillTarget::from_backend(Backend::DeepSeek), None);
    assert_eq!(SkillTarget::from_backend(Backend::OpenCode), None);
}

#[test]
fn active_targets_returns_all_when_all_roots_exist() {
    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();
    let active = active_targets(home.path());
    assert_eq!(active.len(), SKILL_TARGETS.len());
}

#[test]
fn active_targets_filters_to_existing_roots() {
    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    let active = active_targets(home.path());
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].target, SkillTarget::Claude);
}

#[test]
fn active_targets_empty_when_nothing_installed() {
    let home = TemporaryDirectory::new().unwrap();
    assert!(active_targets(home.path()).is_empty());
}

/// A file (not a directory) at a target's home path must not register
/// as installed — `is_dir()` filters it out.
#[test]
fn active_targets_ignores_non_directory_at_root() {
    let home = TemporaryDirectory::new().unwrap();
    std::fs::write(home.path().join(".claude"), b"not a dir").unwrap();
    std::fs::write(home.path().join(".gemini"), b"not a dir").unwrap();
    assert!(active_targets(home.path()).is_empty());
}

#[test]
fn skills_dir_resolves_under_target_parent() {
    let home = TemporaryDirectory::new().unwrap();
    let spec = SkillTargetSpec {
        target: SkillTarget::Claude,
        display_name: "Test",
        presence: TargetPresence::Dir(".testtool"),
        skills_parent_rel: ".testtool",
        skills_subdir: "skills",
        capabilities: &[],
        policy_writer: InvocationPolicyWriter::FrontmatterOnly,
        installs_claude_files: false,
        purges_legacy_agents_dir: false,
    };
    assert_eq!(
        spec.skills_dir(home.path()),
        home.path().join(".testtool").join("skills")
    );
}

#[test]
fn codex_root_installs_to_codex_skills_dir() {
    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();

    let codex = ensure_installed_for_backend_at(home.path(), Backend::Codex)
        .unwrap()
        .expect("codex backend should be active");

    assert_eq!(
        codex.0.skills_dir(home.path()),
        home.path().join(".codex/skills")
    );
    assert!(home
        .path()
        .join(".codex/skills/clud-issue/SKILL.md")
        .exists());
    assert!(!home
        .path()
        .join(".agents/skills/clud-issue/SKILL.md")
        .exists());
}

#[test]
fn codex_install_writes_bundled_skill_bodies_byte_for_byte() {
    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();

    ensure_installed_for_backend_at(home.path(), Backend::Codex)
        .unwrap()
        .expect("codex backend should be active");

    for skill_name in ["clud-issue", "clud-review"] {
        let expected = BUNDLED_SKILLS
            .iter()
            .find(|s| s.name == skill_name)
            .unwrap_or_else(|| panic!("{skill_name} must be bundled"))
            .skill_md;
        let written = std::fs::read_to_string(
            home.path()
                .join(".codex/skills")
                .join(skill_name)
                .join("SKILL.md"),
        )
        .unwrap();
        assert_eq!(written, expected);
    }
}

#[test]
fn purges_managed_stale_agents_skill_copies() {
    let home = TemporaryDirectory::new().unwrap();
    let stale_skill = home.path().join(".agents/skills/alpha");
    std::fs::create_dir_all(&stale_skill).unwrap();
    std::fs::write(stale_skill.join("SKILL.md"), "<!-- managed-by: clud -->\n").unwrap();

    let report = purge_stale_agents_skills(home.path(), &fake_skills());

    assert_eq!(report.removed, vec!["alpha"]);
    assert!(report.preserved.is_empty());
    assert!(report.failed.is_empty());
    assert!(!stale_skill.exists());
}

#[test]
fn stale_agents_purge_preserves_unrelated_and_user_authored_content() {
    let home = TemporaryDirectory::new().unwrap();
    let stale_root = home.path().join(".agents/skills");
    let custom_skill = stale_root.join("custom");
    let edited_bundled_skill = stale_root.join("alpha");
    let bundled_with_extra = stale_root.join("beta");
    std::fs::create_dir_all(&custom_skill).unwrap();
    std::fs::create_dir_all(&edited_bundled_skill).unwrap();
    std::fs::create_dir_all(&bundled_with_extra).unwrap();
    std::fs::write(
        custom_skill.join("SKILL.md"),
        "<!-- managed-by: clud -->\ncustom\n",
    )
    .unwrap();
    std::fs::write(edited_bundled_skill.join("SKILL.md"), "USER EDIT\n").unwrap();
    std::fs::write(
        bundled_with_extra.join("SKILL.md"),
        "<!-- managed-by: clud -->\n",
    )
    .unwrap();
    std::fs::write(bundled_with_extra.join("notes.txt"), "keep me\n").unwrap();

    let report = purge_stale_agents_skills(home.path(), &fake_skills());

    assert_eq!(report.removed, vec!["beta"]);
    assert_eq!(report.preserved, vec!["alpha"]);
    assert!(custom_skill.join("SKILL.md").exists());
    assert_eq!(
        std::fs::read_to_string(edited_bundled_skill.join("SKILL.md")).unwrap(),
        "USER EDIT\n"
    );
    assert!(!bundled_with_extra.join("SKILL.md").exists());
    assert!(bundled_with_extra.join("notes.txt").exists());
}

#[test]
fn stale_agents_purge_is_idempotent() {
    let home = TemporaryDirectory::new().unwrap();
    let stale_skill = home.path().join(".agents/skills/alpha");
    std::fs::create_dir_all(&stale_skill).unwrap();
    std::fs::write(stale_skill.join("SKILL.md"), "<!-- managed-by: clud -->\n").unwrap();

    let first = purge_stale_agents_skills(home.path(), &fake_skills());
    let second = purge_stale_agents_skills(home.path(), &fake_skills());

    assert_eq!(first.removed, vec!["alpha"]);
    assert!(second.removed.is_empty());
    assert!(second.preserved.is_empty());
    assert!(second.failed.is_empty());
}

/// Codex install must not touch a pre-existing `~/.codex/skills/<name>/SKILL.md`
/// that the user has hand-edited.
#[test]
fn codex_install_preserves_user_edited_skill_at_new_path() {
    let home = TemporaryDirectory::new().unwrap();
    // Must name a *currently bundled* skill. Pointed at a retired name this
    // test passes vacuously — nothing would have written there anyway.
    let skill_dir = home.path().join(".codex/skills/clud-issue");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "USER EDIT\n").unwrap();

    ensure_installed_for_backend_at(home.path(), Backend::Codex)
        .unwrap()
        .expect("codex backend should be active");

    assert_eq!(
        std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
        "USER EDIT\n",
        "existing user content under ~/.codex/skills/ must not be overwritten"
    );
}

/// Codex install must clean up stale clud-managed copies from `~/.agents/skills/`.
#[test]
fn codex_install_purges_stale_agents_skills() {
    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    let stale = home.path().join(".agents/skills/clud-issue");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("SKILL.md"), "<!-- managed-by: clud -->\nstale\n").unwrap();

    ensure_installed_for_backend_at(home.path(), Backend::Codex)
        .unwrap()
        .expect("codex backend should be active");

    assert!(
        !stale.exists(),
        "stale ~/.agents/skills/ copy must be purged"
    );
}

/// Decoupled presence dir vs skills parent dir (as Antigravity uses
/// `.gemini/antigravity-cli` for presence and `.gemini/config/skills` for
/// output).
#[test]
fn skills_dir_can_differ_from_presence_root() {
    let home = TemporaryDirectory::new().unwrap();
    let spec = SkillTargetSpec {
        target: SkillTarget::Antigravity,
        display_name: "Test",
        presence: TargetPresence::AnyDir(&[".sometool-a", ".sometool-b"]),
        skills_parent_rel: ".someconfig/nested",
        skills_subdir: "skills",
        capabilities: &[],
        policy_writer: InvocationPolicyWriter::FrontmatterOnly,
        installs_claude_files: false,
        purges_legacy_agents_dir: false,
    };
    assert_eq!(
        spec.skills_dir(home.path()),
        home.path().join(".someconfig/nested").join("skills")
    );
    assert!(!spec.is_present(home.path()));
    std::fs::create_dir_all(home.path().join(".sometool-b")).unwrap();
    assert!(spec.is_present(home.path()));
}

/// Issue #988's four "design questions to settle", pinned in the bodies that
/// answer them. Each was a decision the issue left open, so each is a thing a
/// later edit could quietly undo.
///
/// The install-shape one is the sharpest: preloop's own README documents
/// `curl -fsSL … | sh`, and clud's rule-writing guide uses that exact shape as
/// its canonical example of a pipeline worth blocking. A bundled clud skill
/// telling an agent to run it would have the project contradicting itself in
/// its own assets.
#[test]
fn local_loop_skills_never_pipe_a_download_into_a_shell() {
    for name in ["clud-bosn", "clud-preloop"] {
        let body = BUNDLED_SKILLS
            .iter()
            .find(|skill| skill.name == name)
            .unwrap_or_else(|| panic!("{name} must be bundled"))
            .skill_md;
        // Only fenced blocks: those are the lines an agent copies. Prose that
        // names the shape in order to refuse it is the guidance working, not a
        // violation, and a line-wise scan cannot tell the two apart.
        let mut in_fence = false;
        for line in body.lines() {
            if line.trim_start().starts_with("```") {
                in_fence = !in_fence;
                continue;
            }
            if !in_fence {
                continue;
            }
            let piped = line.contains("curl")
                && line.contains('|')
                && (line.contains("sh") || line.contains("bash"));
            assert!(
                !piped,
                "{name} must not instruct a piped-download install: {line}"
            );
        }
    }
}

/// #1273: a roll-up is not complete when the parent merely links to children.
/// The bundled skill must route natural-language roll-up requests to GitHub's
/// native hierarchy and verify the relationship in both directions.
#[test]
fn clud_issue_meta_mode_requires_native_sub_issues() {
    let skill = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-issue")
        .expect("clud-issue must be bundled");
    let frontmatter = parse_frontmatter(skill);
    let triggers = frontmatter.triggers.join(" ").to_lowercase();
    for phrase in ["meta issue", "roll up", "parent issue", "combine issues"] {
        assert!(triggers.contains(phrase), "missing meta trigger: {phrase}");
    }

    let body = skill.skill_md;
    for required in [
        "/parent",
        "/sub_issues",
        "sub_issue_id",
        "--paginate",
        "native sub-issue",
    ] {
        assert!(body.contains(required), "meta mode missing {required}");
    }
}

/// Both skills hinge on separating *local iteration* from *the subject matter
/// being Docker or Actions*. The issue calls that boundary the main risk, and a
/// trigger-happy skill becomes noise the model learns to ignore -- so the
/// negative cases live in the body, not just in the frontmatter triggers.
#[test]
fn local_loop_skills_carry_their_negative_cases() {
    for name in ["clud-bosn", "clud-preloop"] {
        let body = BUNDLED_SKILLS
            .iter()
            .find(|skill| skill.name == name)
            .unwrap_or_else(|| panic!("{name} must be bundled"))
            .skill_md;
        assert!(
            body.contains("## Do not use this when"),
            "{name} must spell out when it should not fire"
        );
    }
}

/// Bootstrap is detect-and-instruct: a skill that fires and then strands the
/// agent is worse than one that never fired, and auto-installing a tool the
/// user never asked for is worse still.
#[test]
fn local_loop_skills_detect_before_they_commit() {
    for (name, probe) in [
        ("clud-bosn", "command -v bosn"),
        ("clud-preloop", "command -v preloop"),
    ] {
        let body = BUNDLED_SKILLS
            .iter()
            .find(|skill| skill.name == name)
            .unwrap_or_else(|| panic!("{name} must be bundled"))
            .skill_md;
        assert!(
            body.contains(probe),
            "{name} must check for the tool before committing the agent to it"
        );
    }
}

/// The prerequisites and the capability limits each README states. These are
/// what turn "the skill fired and then it did not work" into a sentence the
/// agent can say before starting.
#[test]
fn local_loop_skills_state_the_limits_their_readmes_state() {
    let bosn = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-bosn")
        .expect("clud-bosn must be bundled")
        .skill_md;
    for required in [
        "docker info", // an engine has to exist; bosn manages one, it is not one
        "WSL",         // refused outright, exits non-zero
        "bosn.toml",   // manifest-driven; without one there is nothing to converge
        "partial",     // the Docker front door, so no drop-in replacement claim
        "podman",      // named as not built
        "BuildKit",    // builder cache is outside the label contract
    ] {
        assert!(bosn.contains(required), "clud-bosn must mention {required}");
    }

    let preloop = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-preloop")
        .expect("clud-preloop must be bundled")
        .skill_md;
    for required in [
        "sha256",    // the verified-download path that replaces curl | sh
        "5 minutes", // first-run base image build, before anything runs
        "Rosetta",   // amd64 Docker actions unsupported on Apple Silicon goldens
        "curated",   // the base image is not GitHub's, so green here != green there
    ] {
        assert!(
            preloop.contains(required),
            "clud-preloop must mention {required}"
        );
    }
}

/// The one question the issue left genuinely open: whether the two skills
/// compose or conflict. preloop runs each job in its own microVM with its own
/// Docker inside it, which host-side bosn never sees -- so they do not overlap,
/// and the skill says which tool owns which loop rather than leaving the agent
/// to guess.
#[test]
fn local_loop_skills_settle_their_scope_boundary() {
    let preloop = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-preloop")
        .expect("clud-preloop must be bundled")
        .skill_md;
    assert!(preloop.contains("clud-bosn"), "the boundary must be named");
    assert!(
        preloop.contains("microVM"),
        "and it must say why they do not overlap"
    );
}

/// #563's safety criteria, pinned.
///
/// This skill tells an agent how to attach a debugger to a running process, so the
/// lines that say *not* to defeat the OS when it refuses are the ones that must
/// survive editing. Each string below corresponds to an acceptance criterion:
/// elevation is explicit and consent-based, nothing is installed, and a refusal
/// ends the attempt rather than starting a workaround.
/// Prose wraps. Collapsing whitespace means these assertions pin the *words*
/// rather than the line breaks, so reflowing a paragraph cannot fail the build
/// and — more importantly — cannot silently stop pinning the guarantee.
fn flattened(skill_name: &str) -> String {
    let skill = BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == skill_name)
        .unwrap_or_else(|| panic!("{skill_name} must be bundled"))
        .skill_md;
    skill.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn os_debug_skill_keeps_its_privilege_boundaries() {
    let skill = flattened("clud-os-debug");
    let skill = skill.as_str();

    for required in [
        // Never weaken a policy to make a diagnosis convenient.
        "ptrace_scope",
        "SIP",
        "stop if the user declines",
        "It installs nothing.",
        // The Windows toolkit is a privileged machine-wide change; propose, do
        // not perform.
        "do not launch an installer unattended",
        // The three instruments must stay distinguishable (#563's last criterion).
        "Live stack dump",
        "Debugger attach",
        "Sampled profile",
        // Reporting contract: an artifact nobody can locate is not evidence.
        "artifact path",
    ] {
        assert!(
            skill.contains(required),
            "clud-os-debug lost a required safety or reporting guarantee: {required:?}"
        );
    }
}

/// Attaching suspends the target. A skill that omits that will get an agent to
/// freeze a user-facing service to answer a question a stack dump would have
/// answered without stopping anything.
#[test]
fn os_debug_skill_warns_that_attaching_suspends_the_target() {
    assert!(flattened("clud-os-debug").contains("suspends the target"));
}

/// `/do`'s body is rendered at invocation by `clud do-prompt` (#1322); the
/// contract lives in `command::do_prompt`, which has its own tests.
#[test]
fn video_use_skill_is_explicit_only_and_bridges_to_the_pinned_checkout() {
    let skill = BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == "video-use")
        .expect("video-use must be bundled (#1866)")
        .skill_md;
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(frontmatter_yaml("video-use", skill)).unwrap();
    assert_eq!(parsed["name"].as_str(), Some("video-use"));
    assert_eq!(parsed["disable-model-invocation"].as_bool(), Some(true));
    assert!(skill.contains(MANAGED_BY_CLUD_MARKER));
    // The pin lives only in video.rs; the skill asks clud for the path.
    assert!(skill.contains("clud video --path"));
    assert!(!skill.contains(crate::video::VIDEO_USE_SHA));
    assert!(skill.contains("ELEVENLABS_API_KEY"));
}

#[test]
fn do_skill_renders_its_prompt_through_clud_do_prompt() {
    let skill = BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == "do")
        .expect("do must be bundled")
        .skill_md;
    // A literal command: Claude Code will not auto-approve one containing a
    // shell expansion such as `${CLUD_EXE:-clud}` (tests/harness H9), and a
    // clud-launched session already puts clud's own directory on PATH.
    assert!(skill.contains("!`clud do-prompt \"$ARGUMENTS\"`"));
    assert!(skill.contains("allowed-tools: Bash(clud do-prompt:*)"));
    assert!(skill.contains("disable-model-invocation: true"));
}

/// `/grind` renders the repo's `./lint` / `./test` report at invocation via
/// `clud grind-scripts` (#1336), and the integrator runs them before every push.
#[test]
fn grind_skill_renders_scripts_through_clud_grind_scripts() {
    let skill = |name: &str| {
        BUNDLED_SKILLS
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} must be bundled"))
            .skill_md
    };
    let grind = skill("grind");
    assert!(grind.contains("!`clud grind-scripts`"));
    assert!(grind.contains("allowed-tools: Bash(clud grind-scripts:*)"));
    let integrate = skill("grind-integrate");
    assert!(
        integrate.contains("it before every push, after the focused test"),
        "grind-integrate must run the lint script before every push"
    );
}

/// #2765: missing-capability diagnostics must distinguish a non-Claude harness
/// from an already-Claude-harness session whose route disabled a required tool.
#[test]
fn grind_skill_distinguishes_non_claude_harness_from_disabled_claude_capabilities() {
    let grind = BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == "grind")
        .expect("grind must be bundled")
        .skill_md;
    assert!(
        grind.contains("/grind requires the Claude harness; relaunch with `--harness claude`."),
        "non-Claude harnesses must still get the relaunch instruction"
    );
    assert!(
        grind.contains("Agent") && grind.contains("Task") && grind.contains("Workflow"),
        "grind harness check must name Agent/Task and Workflow capabilities"
    );
    assert!(
        grind.contains("CLUD_ROUTE_CONTEXT")
            && grind.contains("already")
            && grind.contains("do **not** tell the user to relaunch with `--harness claude`"),
        "already-Claude-harness sessions must report the missing capability and route instead of repeating --harness claude"
    );
}

fn bundled_skill_md(name: &str) -> &'static str {
    BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == name)
        .unwrap_or_else(|| panic!("{name} must be bundled"))
        .skill_md
}

/// #1971: triage only reads, so it reads at a revision instead of creating a
/// worktree per issue (each one a cold Cargo target on a Rust repo).
#[test]
fn clud_issue_triage_creates_no_worktree() {
    let skill = bundled_skill_md("clud-issue-triage");
    assert!(
        !skill.contains("git worktree add"),
        "triage must not create worktrees"
    );
    assert!(
        skill.contains("git show"),
        "triage must read code at a revision"
    );
}

/// #1971: `clud-git` leads with the allowed conditions and defaults to
/// branching in place; `/grind` recommends sequential mode for Rust.
#[test]
fn worktrees_need_a_named_condition() {
    let git = bundled_skill_md("clud-git");
    let policy = git
        .find("## Do you need a worktree at all?")
        .expect("clud-git must state the worktree policy");
    let playbook = git.find("## Worktree creation playbook").unwrap();
    assert!(
        policy < playbook,
        "the policy must precede the creation playbook"
    );
    for required in [
        "Concurrent writers must build at the same time",
        "The user explicitly asks",
        "someone else's in-progress work",
        "git switch -c <branch> origin/main",
    ] {
        assert!(git.contains(required), "clud-git missing: {required}");
    }
    let grind = bundled_skill_md("grind");
    assert!(
        grind.contains("For a Rust repo, offer *Sequential* first"),
        "grind must recommend sequential mode for Rust"
    );
}

#[test]
fn pending_upgrade_patch_is_refreshed() {
    let dir = TemporaryDirectory::new().unwrap();
    let alpha_dir = dir.path().join("alpha");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    let patch = "---\nname: alpha\n---\n<!-- Local explicit-invocation policy; \
                 preserve until the updated clud binary is installed. -->\nold\n";
    std::fs::write(alpha_dir.join("SKILL.md"), patch).unwrap();

    let report = install_to(dir.path(), &fake_skills()).unwrap();
    assert_eq!(report.refreshed, vec!["alpha"]);
    assert_eq!(
        std::fs::read_to_string(alpha_dir.join("SKILL.md")).unwrap(),
        "alpha body\n"
    );
}

#[test]
fn grind_integrator_resolves_formatting_without_stashes() {
    let integrate = bundled_skill_md("grind-integrate");
    assert!(integrate.contains("**Never mutate the stash stack.**"));
    assert!(!integrate.contains("`git stash` first"));
    assert!(integrate.contains("`git switch -c <branch>` at the current HEAD"));
    assert!(integrate.contains("git rebase --onto origin/<base> <starting-head> <branch>"));
    assert!(integrate.contains("`git restore -- <explicit paths>`"));
    assert!(integrate.contains("those paths were clean before"));
    assert!(integrate.contains("attribution is uncertain, stop and report"));
    let router = bundled_skill_md("grind");
    assert!(router.contains("Integrators never mutate stashes"));
    assert!(router.contains("Never pop/drop unrelated entries"));
}

#[test]
fn grind_assets_wait_for_branch_required_checks_only() {
    let skills = BUNDLED_SKILLS
        .iter()
        .filter(|skill| skill.name == "grind" || skill.name.starts_with("grind-"))
        .map(|skill| (skill.name, skill.skill_md));
    let agents_and_workflows = crate::claude_files::BUNDLED_CLAUDE_FILES
        .iter()
        .filter(|file| {
            file.rel_path.starts_with("agents/grind-")
                || file.rel_path.starts_with("workflows/grind")
        })
        .map(|file| (file.rel_path, file.body));
    let contract = [(
        "docs/architecture/grind.md",
        include_str!("../../../docs/architecture/grind.md"),
    )];
    // Grind uses the watcher's branch-required default, never a check override.
    let violations: Vec<_> = skills
        .chain(agents_and_workflows)
        .chain(contract)
        .filter_map(|(path, text)| text.contains("--require").then_some(path))
        .collect();
    assert!(
        violations.is_empty(),
        "grind must omit the pr_merge_watch check override: {violations:?}"
    );
}

#[test]
fn explicit_only_invocation_policy_matches_frontmatter_and_codex_yaml() {
    for skill in BUNDLED_SKILLS {
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(frontmatter_yaml(skill.name, skill.skill_md)).unwrap();
        let frontmatter_explicit = parsed["disable-model-invocation"].as_bool() == Some(true);
        let policy_explicit = matches!(
            skill.invocation_policy,
            InvocationPolicy::ExplicitOnly { .. }
        );
        assert_eq!(
            frontmatter_explicit, policy_explicit,
            "skill {} frontmatter disable-model-invocation ({frontmatter_explicit}) must match InvocationPolicy ({:?})",
            skill.name, skill.invocation_policy
        );
    }

    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    ensure_installed_for_target_at(home.path(), SkillTarget::Codex)
        .unwrap()
        .expect("codex target active");

    let codex_skills = home.path().join(".codex/skills");
    for expected_policy in ["do", "video-use"] {
        let yaml = codex_skills
            .join(expected_policy)
            .join("agents/openai.yaml");
        assert!(
            yaml.is_file(),
            "Codex must write openai.yaml for {expected_policy}"
        );
        assert!(std::fs::read_to_string(&yaml)
            .unwrap()
            .contains("allow_implicit_invocation: false"));
    }
    for unsupported in ["grind", "grind-intake", "grind-plan", "grind-edit"] {
        assert!(
            !codex_skills.join(unsupported).exists(),
            "Codex must not install Claude-only {unsupported}"
        );
    }
    assert!(
        !codex_skills.join("clud-issue/agents/openai.yaml").exists(),
        "AutoDiscoverable skills must not receive agents/openai.yaml"
    );
}

#[test]
fn antigravity_presence_gating_installs_supported_skills_without_skills_json_and_is_idempotent() {
    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();
    assert!(!home.path().join(".gemini/config").exists());

    let (spec, first) = ensure_installed_for_target_at(home.path(), SkillTarget::Antigravity)
        .unwrap()
        .expect("antigravity target active");
    assert_eq!(spec.target, SkillTarget::Antigravity);
    assert_eq!(
        spec.skills_dir(home.path()),
        home.path().join(".gemini/config/skills")
    );
    assert_eq!(first.installed.len(), 31);
    assert!(first.refreshed.is_empty());
    assert!(!home.path().join(".gemini/config/skills.json").exists());

    // Supported portable skills + video-use are present.
    for expected in [
        "clud-git",
        "clud-git-diff",
        "clud-issue",
        "clud-meta-issue",
        "clud-pr-stack",
        "clud-edit",
        "clud-review",
        "clud-step-back",
        "clud-ci-sentinel",
        "clud-secret",
        "clud-mcp",
        "video-use",
    ] {
        assert!(
            home.path()
                .join(".gemini/config/skills")
                .join(expected)
                .join("SKILL.md")
                .is_file(),
            "expected {expected} under ~/.gemini/config/skills/"
        );
    }
    // Unsupported capability-gated and remote-only skills are absent.
    for excluded in [
        "grind",
        "grind-plan",
        "do",
        "clud-computer-use",
        "clud-hermes-install",
    ] {
        assert!(
            !home
                .path()
                .join(".gemini/config/skills")
                .join(excluded)
                .exists(),
            "Antigravity must not receive {excluded}"
        );
    }

    // Second pass is strictly idempotent.
    let (_, second) = ensure_installed_for_target_at(home.path(), SkillTarget::Antigravity)
        .unwrap()
        .expect("antigravity target active");
    assert!(second.installed.is_empty());
    assert!(second.refreshed.is_empty());
    assert_eq!(second.skipped_existing.len(), 31);
}

#[test]
fn clud_mcp_skill_is_bundled_and_installs_into_hermes_without_touching_user_config() {
    let hermes_home = TemporaryDirectory::new().unwrap();
    let env_file = hermes_home.path().join(".env");
    let config_file = hermes_home.path().join("config.yaml");
    std::fs::write(&env_file, "OPENROUTER_API_KEY=sk-user-owned\n").unwrap();
    std::fs::write(&config_file, "model:\n  default: deepseek-chat\n").unwrap();

    let first = install_hermes_mcp_skill(hermes_home.path()).unwrap();
    assert_eq!(first.installed, vec!["clud-mcp".to_string()]);
    assert!(first.refreshed.is_empty());

    let skill_path = hermes_home.path().join("skills/clud-mcp/SKILL.md");
    let body = std::fs::read_to_string(&skill_path).unwrap();
    assert!(body.contains(MANAGED_BY_CLUD_MARKER));
    assert!(!body.contains("disable-model-invocation"));
    for needle in [
        "clud mcp serve --stdio",
        "session_start",
        "session_wait_any",
        "session_inject",
        "session_result",
        "board_status",
        "board_read",
        "RED -> GREEN",
    ] {
        assert!(
            body.contains(needle),
            "clud-mcp skill missing required guidance: {needle:?}"
        );
    }

    // Existing Hermes credentials and config remain untouched.
    assert_eq!(
        std::fs::read_to_string(&env_file).unwrap(),
        "OPENROUTER_API_KEY=sk-user-owned\n"
    );
    assert_eq!(
        std::fs::read_to_string(&config_file).unwrap(),
        "model:\n  default: deepseek-chat\n"
    );

    // Second pass is idempotent, and user-owned copies (marker removed) are never overwritten.
    let second = install_hermes_mcp_skill(hermes_home.path()).unwrap();
    assert!(second.installed.is_empty());
    assert!(second.refreshed.is_empty());
    assert_eq!(second.skipped_existing, vec!["clud-mcp".to_string()]);

    std::fs::write(&skill_path, "# custom user skill\n").unwrap();
    let third = install_hermes_mcp_skill(hermes_home.path()).unwrap();
    assert!(third.installed.is_empty());
    assert!(third.refreshed.is_empty());
    assert_eq!(
        std::fs::read_to_string(&skill_path).unwrap(),
        "# custom user skill\n"
    );
}

#[test]
fn antigravity_presence_ignores_bare_gemini_dir() {
    let home = TemporaryDirectory::new().unwrap();
    // Empty home: creates nothing.
    assert!(
        ensure_installed_for_target_at(home.path(), SkillTarget::Antigravity)
            .unwrap()
            .is_none()
    );
    assert!(!home.path().join(".gemini").exists());

    // Bare ~/.gemini/ (e.g. Gemini CLI only) must NOT trigger Antigravity install.
    std::fs::create_dir_all(home.path().join(".gemini")).unwrap();
    assert!(
        ensure_installed_for_target_at(home.path(), SkillTarget::Antigravity)
            .unwrap()
            .is_none()
    );
    assert!(!home.path().join(".gemini/config").exists());
}

#[test]
fn antigravity_preserves_user_owned_and_custom_skills_and_sweeps_retired() {
    let home = TemporaryDirectory::new().unwrap();
    let skills_root = home.path().join(".gemini/config/skills");
    let custom_dir = skills_root.join("my-custom-skill");
    let owned_dir = skills_root.join("clud-git");
    let retired_dir = skills_root.join("clud-pr");
    std::fs::create_dir_all(&custom_dir).unwrap();
    std::fs::create_dir_all(&owned_dir).unwrap();
    std::fs::create_dir_all(&retired_dir).unwrap();
    std::fs::write(custom_dir.join("SKILL.md"), "# My custom skill\n").unwrap();
    std::fs::write(owned_dir.join("SKILL.md"), "# User-owned clud-git\n").unwrap();
    std::fs::write(
        retired_dir.join("SKILL.md"),
        "---\nname: clud-pr\n---\n<!-- managed-by: clud -->\n",
    )
    .unwrap();

    let (_, report) = ensure_installed_for_target_at(home.path(), SkillTarget::Antigravity)
        .unwrap()
        .expect("antigravity active via .gemini/config");

    assert_eq!(report.installed.len(), 30);
    assert_eq!(report.skipped_existing, vec!["clud-git"]);
    assert_eq!(report.user_owned_diverged, vec!["clud-git"]);
    assert_eq!(
        std::fs::read_to_string(custom_dir.join("SKILL.md")).unwrap(),
        "# My custom skill\n"
    );
    assert_eq!(
        std::fs::read_to_string(owned_dir.join("SKILL.md")).unwrap(),
        "# User-owned clud-git\n"
    );
    assert!(!retired_dir.exists(), "retired managed skill must be swept");
}

#[test]
fn ensure_installed_at_populates_claude_codex_and_antigravity_with_capability_filtering() {
    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::create_dir_all(home.path().join(".gemini/antigravity")).unwrap();

    let reports = ensure_installed_at(home.path()).unwrap();
    assert_eq!(reports.len(), 3);

    let count_for = |target: SkillTarget| {
        reports
            .iter()
            .find(|(spec, _)| spec.target == target)
            .unwrap()
            .1
            .installed
            .len()
    };
    assert_eq!(count_for(SkillTarget::Claude), 42);
    assert_eq!(count_for(SkillTarget::Codex), 33);
    assert_eq!(count_for(SkillTarget::Antigravity), 31);

    assert!(home.path().join(".claude/skills/grind/SKILL.md").is_file());
    assert!(home.path().join(".claude/skills/do/SKILL.md").is_file());
    assert!(home
        .path()
        .join(".claude/skills/clud-computer-use/SKILL.md")
        .is_file());

    assert!(!home.path().join(".codex/skills/grind").exists());
    assert!(home.path().join(".codex/skills/do/SKILL.md").is_file());
    assert!(home
        .path()
        .join(".codex/skills/clud-computer-use/SKILL.md")
        .is_file());

    assert!(!home.path().join(".gemini/config/skills/grind").exists());
    assert!(!home.path().join(".gemini/config/skills/do").exists());
    assert!(!home
        .path()
        .join(".gemini/config/skills/clud-computer-use")
        .exists());
    assert!(home
        .path()
        .join(".gemini/config/skills/clud-git/SKILL.md")
        .is_file());
}

#[test]
fn remote_only_skills_are_excluded_and_purged_locally_but_deployed_in_remote_sessions() {
    // 1. Fresh local install does not deploy remote-only skills to any target.
    let fresh = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(fresh.path().join(".claude")).unwrap();
    std::fs::create_dir_all(fresh.path().join(".codex")).unwrap();
    std::fs::create_dir_all(fresh.path().join(".gemini/antigravity-cli")).unwrap();
    ensure_installed_at(fresh.path()).unwrap();
    for spec in SKILL_TARGETS {
        assert!(
            !spec
                .skills_dir(fresh.path())
                .join("clud-hermes-install/SKILL.md")
                .exists(),
            "fresh local install must not create clud-hermes-install for {:?}",
            spec.target
        );
    }

    // 2. Stale clud-managed local copies are purged across all targets on upgrade.
    let stale_home = TemporaryDirectory::new().unwrap();
    for spec in SKILL_TARGETS {
        let dir = spec
            .skills_dir(stale_home.path())
            .join("clud-hermes-install");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: clud-hermes-install\n---\n<!-- managed-by: clud -->\nstale\n",
        )
        .unwrap();
    }
    ensure_installed_at(stale_home.path()).unwrap();
    for spec in SKILL_TARGETS {
        assert!(
            !spec
                .skills_dir(stale_home.path())
                .join("clud-hermes-install")
                .exists(),
            "stale managed clud-hermes-install must be purged for {:?}",
            spec.target
        );
    }

    // Also verify install_primary_at reports the purge in purged_unsupported.
    let primary_home = TemporaryDirectory::new().unwrap();
    let claude_stale = target_spec(SkillTarget::Claude)
        .skills_dir(primary_home.path())
        .join("clud-hermes-install");
    std::fs::create_dir_all(&claude_stale).unwrap();
    std::fs::write(
        claude_stale.join("SKILL.md"),
        "---\nname: clud-hermes-install\n---\n<!-- managed-by: clud -->\nstale\n",
    )
    .unwrap();
    let sync = install_primary_at(primary_home.path(), SkillTarget::Claude).unwrap();
    assert!(sync
        .purged_unsupported
        .removed
        .contains(&"clud-hermes-install"));
    assert!(!claude_stale.exists());

    // 3. User-owned copy (marker stripped) is preserved verbatim.
    let owned_home = TemporaryDirectory::new().unwrap();
    let owned_dir = target_spec(SkillTarget::Claude)
        .skills_dir(owned_home.path())
        .join("clud-hermes-install");
    std::fs::create_dir_all(&owned_dir).unwrap();
    let custom_body = "---\nname: clud-hermes-install\n---\n# User-owned copy\n";
    std::fs::write(owned_dir.join("SKILL.md"), custom_body).unwrap();
    let owned_sync = install_primary_at(owned_home.path(), SkillTarget::Claude).unwrap();
    assert!(owned_sync
        .purged_unsupported
        .preserved
        .contains(&"clud-hermes-install"));
    assert_eq!(
        std::fs::read_to_string(owned_dir.join("SKILL.md")).unwrap(),
        custom_body
    );

    // 4. supported_remote_skills(Claude) contains clud-hermes-install and is a
    // strict superset of supported_skills(Claude).
    let claude = target_spec(SkillTarget::Claude);
    let local = supported_skills(claude);
    let remote = supported_remote_skills(claude);
    let hermes = remote
        .iter()
        .find(|skill| skill.name == "clud-hermes-install")
        .expect("supported_remote_skills(Claude) must include clud-hermes-install");
    assert!(hermes.is_remote_only());
    assert!(hermes.is_supported_in_remote_session(claude));
    assert!(!local
        .iter()
        .any(|skill| skill.name == "clud-hermes-install"));
    assert!(remote.len() > local.len());
    for skill in &local {
        assert!(
            remote.iter().any(|r| r.name == skill.name),
            "supported_remote_skills must include local skill {}",
            skill.name
        );
    }
}

#[test]
fn codex_upgrade_purges_managed_grind_skills_and_openai_yaml_while_preserving_user_owned() {
    let home = TemporaryDirectory::new().unwrap();
    let codex_skills = home.path().join(".codex/skills");
    // Simulate a prior clud install that wrote managed grind + grind-plan to Codex.
    for name in ["grind", "grind-plan"] {
        let dir = codex_skills.join(name);
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\n---\n<!-- managed-by: clud -->\nold\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("agents/openai.yaml"),
            "# managed-by: clud\npolicy:\n  allow_implicit_invocation: false\n",
        )
        .unwrap();
    }
    // User stripped the marker from grind-review to keep their own copy.
    let owned_dir = codex_skills.join("grind-review");
    std::fs::create_dir_all(owned_dir.join("agents")).unwrap();
    std::fs::write(owned_dir.join("SKILL.md"), "# User-owned grind-review\n").unwrap();
    std::fs::write(
        owned_dir.join("agents/openai.yaml"),
        "# managed-by: clud\npolicy:\n  allow_implicit_invocation: false\n",
    )
    .unwrap();

    let sync = sync_target_at(home.path(), SkillTarget::Codex)
        .unwrap()
        .expect("codex active");

    assert!(sync.purged_unsupported.removed.contains(&"grind"));
    assert!(sync.purged_unsupported.removed.contains(&"grind-plan"));
    assert_eq!(sync.purged_unsupported.preserved, vec!["grind-review"]);
    assert!(!codex_skills.join("grind").exists());
    assert!(!codex_skills.join("grind-plan").exists());
    assert_eq!(
        std::fs::read_to_string(owned_dir.join("SKILL.md")).unwrap(),
        "# User-owned grind-review\n"
    );
    assert!(owned_dir.join("agents/openai.yaml").is_file());
}

#[test]
fn codex_install_never_purges_antigravity_skills() {
    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();
    // Install Antigravity skills + a custom Antigravity skill first.
    ensure_installed_for_target_at(home.path(), SkillTarget::Antigravity).unwrap();
    let custom = home
        .path()
        .join(".gemini/config/skills/agy-custom/SKILL.md");
    std::fs::create_dir_all(custom.parent().unwrap()).unwrap();
    std::fs::write(&custom, "# custom antigravity skill\n").unwrap();

    // Run Codex install (which runs purge_stale_agents_skills).
    ensure_installed_for_backend_at(home.path(), Backend::Codex).unwrap();

    // Antigravity's skills under ~/.gemini/config/skills/ must remain intact.
    assert!(home
        .path()
        .join(".gemini/config/skills/clud-git/SKILL.md")
        .is_file());
    assert_eq!(
        std::fs::read_to_string(&custom).unwrap(),
        "# custom antigravity skill\n"
    );
}

#[test]
fn clud_step_back_skill_is_auto_discoverable_cross_harness_and_conservative() {
    let bundled = BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == "clud-step-back")
        .expect("clud-step-back must be bundled (#3280)");
    assert!(bundled.required_capabilities.is_empty());
    assert_eq!(
        bundled.invocation_policy,
        InvocationPolicy::AutoDiscoverable
    );

    let frontmatter = parse_frontmatter(bundled);
    assert_eq!(frontmatter.name, "clud-step-back");
    assert!(!frontmatter.description.trim().is_empty());
    assert!(!frontmatter.triggers.is_empty());

    let body = bundled.skill_md;
    assert!(body.contains(MANAGED_BY_CLUD_MARKER));
    assert!(!body.contains("disable-model-invocation"));
    for required in [
        "RED -> GREEN",
        "/clud-issue",
        "rustc-ice-",
        "gh run rerun",
        "parallel read-only",
        "When NOT to activate",
        "Anti-patterns",
    ] {
        assert!(
            body.contains(required),
            "clud-step-back skill missing required guidance: {required:?}"
        );
    }

    // Installs into Claude, Codex, and Antigravity with no explicit-only openai.yaml.
    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();
    ensure_installed_at(home.path()).unwrap();
    for rel in [
        ".claude/skills/clud-step-back/SKILL.md",
        ".codex/skills/clud-step-back/SKILL.md",
        ".gemini/config/skills/clud-step-back/SKILL.md",
    ] {
        assert!(home.path().join(rel).is_file(), "missing {rel}");
    }
    assert!(!home
        .path()
        .join(".codex/skills/clud-step-back/agents/openai.yaml")
        .exists());
}

#[test]
fn clud_meta_issue_skill_triggers_and_enforces_native_sub_issues() {
    let bundled = BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == "clud-meta-issue")
        .expect("clud-meta-issue must be bundled (#3391)");
    assert!(bundled.required_capabilities.is_empty());
    assert_eq!(
        bundled.invocation_policy,
        InvocationPolicy::AutoDiscoverable
    );

    let frontmatter = parse_frontmatter(bundled);
    assert_eq!(frontmatter.name, "clud-meta-issue");
    let description_lower = frontmatter.description.to_ascii_lowercase();
    let triggers_lower = frontmatter.triggers.join(" ").to_ascii_lowercase();

    for phrase in ["meta issue", "parent issue", "sub-issues", "epic"] {
        assert!(
            description_lower.contains(phrase),
            "clud-meta-issue description must surface {phrase:?} for automatic discovery"
        );
    }
    for phrase in [
        "/clud-meta-issue",
        "meta issue",
        "meta-issue",
        "parent issue",
        "parent-issue",
        "sub-issues",
        "epic",
        "roll up",
    ] {
        assert!(
            triggers_lower.contains(phrase),
            "clud-meta-issue triggers missing {phrase:?}"
        );
    }

    let body = bundled.skill_md;
    assert!(body.contains(MANAGED_BY_CLUD_MARKER));
    assert!(!body.contains("disable-model-invocation"));

    let flat = flattened("clud-meta-issue");
    for required in [
        "RED -> GREEN",
        "POST repos/OWNER/REPO/issues/PARENT/sub_issues",
        "gh issue create",
        "--parent",
        "sub_issue_id",
        "--paginate",
        "repos/OWNER/REPO/issues/PARENT/sub_issues",
        "repos/OWNER/REPO/issues/CHILD/parent",
        "same repository owner",
        "cross-org",
        "replace_parent",
        "Markdown",
        "/clud-issue",
    ] {
        assert!(
            flat.contains(required),
            "clud-meta-issue skill missing required guidance: {required:?}"
        );
    }

    // clud-issue must cross-link cleanly to /clud-meta-issue without duplication conflict.
    let clud_issue = bundled_skill_md("clud-issue");
    assert!(
        clud_issue.contains("/clud-meta-issue"),
        "clud-issue must cross-link to /clud-meta-issue"
    );
}

#[test]
fn clud_meta_issue_skill_installs_across_harnesses_and_preserves_user_edits() {
    let bundled = BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == "clud-meta-issue")
        .expect("clud-meta-issue must be bundled (#3391)");

    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();
    let first = ensure_installed_at(home.path()).unwrap();
    assert_eq!(first.len(), 3);

    for rel in [
        ".claude/skills/clud-meta-issue/SKILL.md",
        ".codex/skills/clud-meta-issue/SKILL.md",
        ".gemini/config/skills/clud-meta-issue/SKILL.md",
    ] {
        let installed = home.path().join(rel);
        assert!(installed.is_file(), "missing {rel}");
        assert_eq!(
            std::fs::read_to_string(&installed).unwrap(),
            bundled.skill_md,
            "{rel} must match bundled bytes"
        );
    }
    assert!(
        !home
            .path()
            .join(".codex/skills/clud-meta-issue/agents/openai.yaml")
            .exists(),
        "clud-meta-issue must stay automatically invocable on Codex"
    );

    // Second pass is strictly idempotent.
    let second = ensure_installed_at(home.path()).unwrap();
    for (_, report) in second {
        assert!(report.installed.is_empty());
        assert!(report.refreshed.is_empty());
        assert!(report.skipped_existing.contains(&"clud-meta-issue"));
    }

    // User-owned copy (marker stripped) is preserved.
    let user_owned = home
        .path()
        .join(".gemini/config/skills/clud-meta-issue/SKILL.md");
    std::fs::write(&user_owned, "# custom meta-issue skill\n").unwrap();
    let (_, report) = ensure_installed_for_target_at(home.path(), SkillTarget::Antigravity)
        .unwrap()
        .expect("antigravity active");
    assert!(report.user_owned_diverged.contains(&"clud-meta-issue"));
    assert_eq!(
        std::fs::read_to_string(&user_owned).unwrap(),
        "# custom meta-issue skill\n"
    );
}

/// #3496: `clud-step-back` must trigger early on slow CI / release failures,
/// query failure history proactively via `ghd`, dispatch a full-sweep fixer
/// subagent across the repo, and embed the codified Relaxed Merge Rules.
#[test]
fn clud_step_back_enforces_ghd_queries_full_sweep_fixer_and_relaxed_merge_rules() {
    let flat = flattened("clud-step-back");
    for required in [
        "Early Circuit-Breaker for Slow CI & Release Runs",
        "startup_failure",
        "Auto Release",
        "ci-full",
        "> 15m",
        "ghd gh run list",
        "ghd gh run view",
        "ghd pr view",
        "ghd api graphql",
        "github/ci_flake_scan.py",
        "github/ci_failure_report.py",
        "full-sweep fixer subagent",
        "grep the entire repository",
        "Relaxed Merge Rules for CI-Unblocker / Flake-Sweep Fixes",
        "Routine CI only",
        "--coderabbit-wait 0",
        "Fix the whole class once",
    ] {
        assert!(
            flat.contains(required),
            "clud-step-back skill missing required #3496 guidance: {required:?}"
        );
    }
}

/// #3497: `clud-fix-quick` and `clud-git` must codify Relaxed Merge Rules
/// for CI-Unblocker / Flake-Sweep Fixes and cross-link DD-256.
#[test]
fn relaxed_merge_rules_codified_in_fix_quick_and_git_skills() {
    let fix_quick = flattened("clud-fix-quick");
    for required in [
        "## CI-Unblocker / Flake-Fix Fast-Track",
        "Relaxed Merge Rules for CI-Unblocker / Flake-Sweep Fixes",
        "Routine CI only",
        "never `ci-full`",
        "Skip non-blocking ceremony",
        "--coderabbit-wait 0",
        "Fast-track merge",
        "Fix the whole class once",
        "DD-256",
    ] {
        assert!(
            fix_quick.contains(required),
            "clud-fix-quick missing required #3497 policy guidance: {required:?}"
        );
    }

    let git = flattened("clud-git");
    for required in [
        "Relaxed Merge Rules",
        "CI-Unblocker",
        "Flake-Sweep",
        "--coderabbit-wait 0",
        "DD-256",
    ] {
        assert!(
            git.contains(required),
            "clud-git missing required #3497 policy cross-reference: {required:?}"
        );
    }
}

/// #3498: `clud-tag-release` and `grind-land` must break slow-release and
/// recurring flake retry loops via `ghd` queries, `/clud-step-back`, full-sweep
/// fixer subagents, and Relaxed Merge Rules.
#[test]
fn clud_tag_release_and_grind_land_break_slow_retry_and_flake_loops() {
    let preflight = flattened("clud-release-preflight");
    assert!(preflight.contains("python -m ci.release_payload"));
    assert!(preflight.contains("tests/test_symbols.py"));
    let tag_release = flattened("clud-tag-release");
    assert!(tag_release.contains("clud-release-preflight"));
    for required in [
        "## Breaking Slow-Release Retry Loops",
        "gh run rerun --failed",
        "pool-select",
        "expired Signal leases",
        "ghd gh run list",
        "ghd gh run view",
        "/clud-step-back",
        "full-sweep fixer subagent",
        "Relaxed Merge Rules",
    ] {
        assert!(
            tag_release.contains(required),
            "clud-tag-release missing required #3498 guidance: {required:?}"
        );
    }

    let grind_land = flattened("grind-land");
    for required in [
        "ghd gh run list",
        "ghd gh run view",
        "recurring flake cluster",
        ">= 2",
        "parallel shards",
        "/clud-step-back",
        "full-sweep",
        "Relaxed Merge Rules",
    ] {
        assert!(
            grind_land.contains(required),
            "grind-land missing required #3498 guidance: {required:?}"
        );
    }
}

/// #3525: `clud-step-back`, `clud-pr-stack`, `clud-git`, and `clud-fix-quick`
/// must codify Stop-the-Line on red `main`, continuous queue-watch & MQ-eviction
/// recovery (check-run annotations + re-arming `gh pr merge --auto`), Circular CI
/// Deadlock -> Pipeline-Unblock Rollup with superseded sub-PR hygiene, and
/// Draft-PR-First + `GITHUB_EVENT_NAME=merge_group` attestation parity.
#[test]
fn clud_skills_codify_queue_watch_deadlock_rollup_and_merge_group_parity() {
    let step_back = flattened("clud-step-back");
    for required in [
        "Queue-Watch & Red-PR Stop-the-Line Protocol",
        "check-runs/<id>/annotations",
        "gh pr merge --auto",
        "silently expire",
        "starve scarce runners",
        "Circular CI Deadlock",
        "/clud-pr-stack",
    ] {
        assert!(
            step_back.contains(required),
            "clud-step-back missing required #3525 guidance: {required:?}"
        );
    }

    let pr_stack = flattened("clud-pr-stack");
    for required in [
        "Circular CI Deadlock -> Immediate Pipeline-Unblock Rollup",
        "zero-overlap",
        "Superseded by rollup PR",
        "gh pr ready --undo",
        "check-runs/<id>/annotations",
        "gh pr merge --auto",
        "GITHUB_EVENT_NAME=merge_group",
        "Python tests",
    ] {
        assert!(
            pr_stack.contains(required),
            "clud-pr-stack missing required #3525 guidance: {required:?}"
        );
    }

    let git = flattened("clud-git");
    for required in [
        "Draft-PR-First",
        "gh pr create --draft",
        "check-runs/<id>/annotations",
        "gh pr merge --auto",
        "silently expire",
        "GITHUB_EVENT_NAME=merge_group",
        "Python tests",
    ] {
        assert!(
            git.contains(required),
            "clud-git missing required #3525 guidance: {required:?}"
        );
    }

    let fix_quick = flattened("clud-fix-quick");
    for required in [
        "check-runs/<id>/annotations",
        "gh pr merge --auto",
        "/clud-pr-stack",
    ] {
        assert!(
            fix_quick.contains(required),
            "clud-fix-quick missing required #3525 guidance: {required:?}"
        );
    }
}

#[test]
fn repairs_empty_skill_on_first_install() {
    let dir = TemporaryDirectory::new().unwrap();
    let skill = &BUNDLED_SKILLS[0];
    let base = dir.path().join(skill.name);
    std::fs::create_dir_all(&base).unwrap();
    let path = base.join("SKILL.md");
    std::fs::write(&path, b"").unwrap();
    let report = install_to(dir.path(), std::slice::from_ref(skill)).unwrap();
    assert_eq!(report.refreshed, [skill.name]);
    assert_eq!(std::fs::read_to_string(path).unwrap(), skill.skill_md);
}

#[test]
fn open_destination_is_never_truncated_and_replacement_recovers_after_close() {
    let dir = TemporaryDirectory::new().unwrap();
    let path = dir.path().join("SKILL.md");
    std::fs::write(&path, "previous").unwrap();
    let mut reader = std::fs::File::open(&path).unwrap();
    let result = publish_asset(&path, "replacement", false);
    let mut original = String::new();
    io::Read::read_to_string(&mut reader, &mut original).unwrap();
    assert_eq!(original, "previous");
    assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    // MoveFileEx can refuse replacement while the destination is open.
    // A denial must not delete, truncate or silently skip the old copy.
    if let Err(error) = result {
        assert!(
            crate::platform::host::WINDOWS && error.kind() == io::ErrorKind::PermissionDenied,
            "unexpected replacement failure: {error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "previous");
        drop(reader);
        publish_asset(&path, "replacement", false).unwrap();
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), "replacement");
}

#[test]
fn failed_asset_write_preserves_previous_file_and_cleans_staging() {
    let dir = TemporaryDirectory::new().unwrap();
    let path = dir.path().join("SKILL.md");
    std::fs::write(&path, "previous").unwrap();
    stage_asset(&path, false, |file| {
        file.write_all(b"partial")?;
        Err(io::Error::other("simulated disk failure"))
    })
    .unwrap_err();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "previous");
    assert_eq!(dir.path().read_dir().unwrap().count(), 1);
}

#[test]
fn concurrent_installs_publish_complete_assets() {
    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path().join("skills");
    let (start, ready) = crossbeam_channel::bounded::<()>(0);
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                ready.recv().unwrap_err();
                install_to(&base, BUNDLED_SKILLS).unwrap();
                install_explicit_invocation_policies(&base, BUNDLED_SKILLS).unwrap();
                crate::claude_files::install_to(
                    dir.path(),
                    crate::claude_files::BUNDLED_CLAUDE_FILES,
                )
                .unwrap();
            });
        }
        drop(start);
    });
    for skill in BUNDLED_SKILLS {
        let root = base.join(skill.name);
        assert_eq!(
            std::fs::read_to_string(root.join("SKILL.md")).unwrap(),
            skill.skill_md
        );
        if let InvocationPolicy::ExplicitOnly {
            codex_policy_yaml: Some(policy),
        } = skill.invocation_policy
        {
            assert_eq!(
                std::fs::read_to_string(root.join("agents/openai.yaml")).unwrap(),
                policy
            );
        }
    }
    for file in crate::claude_files::BUNDLED_CLAUDE_FILES {
        assert_eq!(
            std::fs::read_to_string(dir.path().join(file.rel_path)).unwrap(),
            file.rendered()
        );
    }
}

/// Issue #3709 (policy: #3657): Hermes always means the official product. Slim
/// guidance lives only in a final section gated on the user naming it.
#[test]
fn hermes_install_skill_never_offers_slim_for_a_plain_hermes_request() {
    let skill = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-hermes-install")
        .expect("clud-hermes-install must be bundled")
        .skill_md;
    let (official, slim) = skill
        .split_once("\n## Hermes Slim: Only When the User Names It\n")
        .expect("Slim guidance needs its own explicit-request section");
    assert!(
        !slim.contains("\n## "),
        "the Slim section must be the last one, so nothing official follows it"
    );
    for route in [
        "talos-hq/hermes-slim",
        "hermes-slim/main",
        "hermes-slim/wheels",
        "clud install hermes-slim",
        "clud setup hermes-slim",
        "Hermes-Slim.pkg",
        "win7-candidate",
        "darwin-x64",
        "rankenstein",
    ] {
        assert!(
            !official.contains(route),
            "official Hermes guidance must not route to Slim: {route:?}"
        );
        assert!(slim.contains(route), "Slim section lost {route:?}");
    }
    // The hard rule comes first, and apart from it (and its one-line summary in
    // the description) official guidance knows Slim only as state to preserve.
    let rule_heading =
        "\n## Hard Rule: Never Install Hermes Slim Unless the User Explicitly Asks for It by Name\n";
    let (front, body) = official
        .split_once(rule_heading)
        .expect("the no-Slim hard rule needs its own section");
    assert!(!front.contains("\n## "), "the hard rule must come first");
    let (_, rest) = body.split_once("\n## ").expect("official guidance");
    let front = front.replace(
        "Never installs Hermes Slim unless the user explicitly asks for it by name.",
        "",
    );
    for text in [front.as_str(), rest] {
        let mut text = text.to_ascii_lowercase();
        for data_dir in ["~/.", "%localappdata%\\"] {
            text = text.replace(&format!("{data_dir}hermes-slim"), "");
        }
        assert!(
            !text.contains("slim"),
            "Slim appears outside its section: {:?}",
            text.lines().find(|line| line.contains("slim"))
        );
    }
    let flat = official.split_whitespace().collect::<Vec<_>>().join(" ");
    for rule in [
        "\"Hermes\", \"Hermes Agent\" and \"Hermes Desktop\" always mean the official Nous Research Hermes Agent",
        "NEVER install, offer, suggest or fall back to Hermes Slim unless the user explicitly asked for \"Hermes Slim\" by name",
        "If the request is ambiguous, install the official product",
        "\"Fast\", \"prebuilt\", \"lightweight\", \"small\", an unsupported system, a failed official install",
        "Before installing, tell the user the product and its source",
        "In the final report, name the product and its source again",
        "say that official Hermes does not support this system and stop",
        "`clud install hermes` installs official Hermes Agent",
    ] {
        assert!(flat.contains(rule), "missing product rule: {rule:?}");
    }
    assert!(
        crate::remote_connect::proxy::REMOTE_SESSION_DIRECTIVE
            .contains("never install Hermes Slim unless the user explicitly asks for it by name"),
        "the remote directive must carry the product rule even before the skill loads"
    );
}

/// Issue #3623: `clud-hermes-install` must route Windows installs across
/// Windows 11 22H2+ (Microsoft Store / signed MSIX), Windows 10 & Win11 < 22621
/// (native PowerShell CLI installer). Windows 7 SP1 is unsupported by official
/// Hermes; its `hermes-slim` candidate stays documented for explicit requests.
#[test]
fn hermes_install_skill_covers_windows_os_tiered_guidance() {
    let skill = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-hermes-install")
        .expect("clud-hermes-install must be bundled")
        .skill_md;

    let flat = skill.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        // OS detection
        "[System.Environment]::OSVersion.Version",
        "Get-CimInstance Win32_OperatingSystem",
        "22621",
        // Tier 1: Windows 11 22H2+ (Store / MSIX)
        "NousResearchInc.HermesAgent",
        "Nous Research",
        "ms-windows-store://",
        "https://hermes-assets.nousresearch.com/releases/win32/stable/stable.appinstaller",
        "HermesBundled-*-win.msixbundle",
        "Add-AppxPackage",
        "fathah.HermesDesktop",
        "hermes-agent",
        "%LOCALAPPDATA%\\hermes",
        "10.0.22621.0",
        "22000",
        // Tier 2: Windows 10 & Windows 11 < 22H2
        "iex (irm https://hermes-agent.nousresearch.com/install.ps1)",
        "UV_NATIVE_TLS=1",
        "UV_SYSTEM_CERTS=1",
        "WSL2",
        "curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash",
        // Explicit Slim requests only: Windows 7 SP1 candidate + dependency swap
        "talos-hq/hermes-slim",
        "win32-x64-win7-candidate",
        "Hermes-Setup.exe",
        "slim/install.ps1",
        "[IO.Compression.ZipFile]::ExtractToDirectory",
        "tar.exe",
        "PythonVista",
        "3.14.9",
        "api-ms-win-core-path-l1-1-0.dll",
        "x86_64-win7-windows-msvc",
        "pydantic-core",
        "jiter",
        "rpds-py",
        "watchfiles",
        "resvg-py",
        "primp",
        "nemo-relay",
        "cryptography",
        "firecrawl-anydoc",
        "ConPTY",
        "pywinpty",
        "Node 26",
        "cua-driver",
        "hermes update",
        "pip install --upgrade",
        // Verification
        "hermes --version",
        "hermes doctor",
    ] {
        assert!(
            flat.contains(needle),
            "clud-hermes-install Windows guidance lacks required needle: {needle:?}"
        );
    }
}

/// Issue #3624: `clud-hermes-install` must document Rosetta-safe macOS detection,
/// the official Apple Silicon DMG and source installer, and, for explicit Slim
/// requests only, `darwin-x64` bundles and legacy Mac OS X "Frankenstein"
/// installs with prominent upgrade warnings and scrubbed-env verification.
#[test]
fn hermes_install_skill_covers_macos_bundles_and_legacy_frankenstein_guardrails() {
    let body = BUNDLED_SKILLS
        .iter()
        .find(|skill| skill.name == "clud-hermes-install")
        .expect("clud-hermes-install must be bundled")
        .skill_md;

    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "### macOS & Legacy Mac OS X",
        "sw_vers -productVersion",
        "uname -m",
        "sysctl -n hw.optional.arm64",
        "HermesBundled-",
        "https://hermes-assets.nousresearch.com/releases/darwin/stable/",
        "hdiutil attach",
        "Hermes Agent.app",
        "talos-hq/hermes-slim",
        "darwin-arm64.tar.zst",
        "Hermes-Slim.pkg",
        "Python 3.14.9",
        "cua-driver",
        "#148622",
        "cryptography==50.0.2",
        "darwin-x64",
        "hermes-slim/wheels",
        "macosx_11_0_x86_64",
        "Frankenstein",
        "10.15",
        "minos=11.0",
        "20.19.0",
        "--no-deps",
        "--find-links",
        ".frankenstein-manifest.json",
        "CRITICAL UPGRADE WARNING",
        "hermes update",
        "uv sync",
        "pip install --upgrade",
        "Disable auto-updates",
        "Recovery / re-pin procedure",
        "hermes --version",
        "hermes doctor",
    ] {
        assert!(
            flat.contains(needle),
            "clud-hermes-install macOS/legacy guidance missing required needle: {needle:?}"
        );
    }
}

#[test]
fn clud_ci_sentinel_skill_is_bundled_valid_and_cross_linked() {
    let bundled = BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == "clud-ci-sentinel")
        .expect("clud-ci-sentinel must be bundled");
    assert!(bundled.required_capabilities.is_empty());
    assert_eq!(
        bundled.invocation_policy,
        InvocationPolicy::AutoDiscoverable
    );

    let frontmatter = parse_frontmatter(bundled);
    assert_eq!(frontmatter.name, "clud-ci-sentinel");
    assert!(!frontmatter.description.trim().is_empty());
    for trigger in [
        "ci jam",
        "ci sentinel",
        "detect ci break",
        "failing test across prs",
        "merge queue jammed",
        "pr list red",
        "unjam ci",
        "periodic ci watch",
    ] {
        assert!(
            frontmatter.triggers.iter().any(|t| t == trigger),
            "clud-ci-sentinel missing required trigger: {trigger:?}"
        );
    }

    let body = bundled.skill_md;
    assert!(body.contains(MANAGED_BY_CLUD_MARKER));
    assert!(!body.contains("disable-model-invocation"));

    let flat = flattened("clud-ci-sentinel");
    for required in [
        "docs/architecture/bounded-output.md",
        "Class 1 — Shared Failing Test / Check Cluster",
        "Class 2 — Merge-Queue Eviction & Stranded Green PRs",
        "Class 3 — Stale-Base Draft-Wave Pileup",
        "Phase 1 — Periodic Read-Only Sentinel Subagent",
        "Phase 2 — Single-Owner `RED -> GREEN` Unjam Fixer",
        "Phase 3 — Post-Fix Rebound & 5-PR Stacked Train Handoff",
        "RED -> GREEN",
        "\"$CLUD_EXE\" tool run github/ci_flake_scan.py",
        "\"$CLUD_EXE\" tool run github/ci_failure_report.py",
        "\"$CLUD_EXE\" tool run github/pr_merge.py",
        "check-runs/<id>/annotations",
        "board_read",
        "board_repos",
        "board_status",
        "board_post",
        "[[clud-pr-stack]]",
        "[[clud-step-back]]",
        "[[clud-git]]",
        "[[clud-fix-quick]]",
        "[[clud-review]]",
        "[[clud-issue-triage]]",
    ] {
        assert!(
            flat.contains(required),
            "clud-ci-sentinel skill missing required guidance: {required:?}"
        );
    }

    // Sibling skills must cross-link cleanly to [[clud-ci-sentinel]].
    assert!(
        bundled_skill_md("clud-step-back").contains("[[clud-ci-sentinel]]"),
        "clud-step-back must cross-link to [[clud-ci-sentinel]]"
    );
    assert!(
        bundled_skill_md("clud-pr-stack").contains("[[clud-ci-sentinel]]"),
        "clud-pr-stack must cross-link to [[clud-ci-sentinel]]"
    );
}

#[test]
fn clud_ci_sentinel_skill_installs_across_claude_codex_and_antigravity() {
    let bundled = BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == "clud-ci-sentinel")
        .expect("clud-ci-sentinel must be bundled");

    let home = TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();

    let first = ensure_installed_at(home.path()).unwrap();
    assert_eq!(first.len(), 3);

    for rel in [
        ".claude/skills/clud-ci-sentinel/SKILL.md",
        ".codex/skills/clud-ci-sentinel/SKILL.md",
        ".gemini/config/skills/clud-ci-sentinel/SKILL.md",
    ] {
        let installed = home.path().join(rel);
        assert!(installed.is_file(), "missing {rel}");
        assert_eq!(
            std::fs::read_to_string(&installed).unwrap(),
            bundled.skill_md,
            "{rel} must match bundled bytes"
        );
    }
    assert!(
        !home
            .path()
            .join(".codex/skills/clud-ci-sentinel/agents/openai.yaml")
            .exists(),
        "clud-ci-sentinel must stay automatically invocable on Codex"
    );

    // Second pass is strictly idempotent.
    let second = ensure_installed_at(home.path()).unwrap();
    for (_, report) in second {
        assert!(report.installed.is_empty());
        assert!(report.refreshed.is_empty());
        assert!(report.skipped_existing.contains(&"clud-ci-sentinel"));
    }
}
