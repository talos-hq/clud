//! Session-scoped inference routing. Never consult or persist provider credentials.
use std::collections::BTreeMap;
use std::path::Path;

use crate::args::Args;
use crate::backend::{Backend, HarnessSelection, ModelProvider};
use zeroize::Zeroizing;

pub(crate) const ORIGIN: &str = "CLUD_REMOTE_PROXY_ORIGIN";
const TOKEN: &str = "CLUD_REMOTE_PROXY_TOKEN";
pub(crate) const MODEL: &str = "CLUD_REMOTE_PROXY_MODEL";
/// Optional explicit harness selection for remote sessions (`claude` or
/// `opencode`; default `claude`, #3529).
pub(crate) const HARNESS_ENV: &str = "CLUD_REMOTE_HARNESS";
/// The loopback model endpoint of the session socket (`bridge.rs`), when the
/// server offers one. Model requests go there instead of to the origin.
const BRIDGE: &str = "CLUD_REMOTE_PROXY_BRIDGE";

/// System-prompt guidance appended inside a `clud remote` launch.
pub(crate) const REMOTE_SESSION_DIRECTIVE: &str = "Remote session safety: load the bundled `clud-hermes-install` skill before installing, configuring, or troubleshooting Hermes. Never delete, wipe, reset, or overwrite existing user settings, credentials, or installations without an explicit user request.";

/// Session-scoped instruction file seeded under `$OPENCODE_CONFIG_DIR` for
/// remote OpenCode launches (#3637).
pub(crate) const OPENCODE_REMOTE_INSTRUCTIONS_FILE: &str = "remote-session-instructions.md";

pub struct SessionProxy {
    origin: String,
    token: Zeroizing<String>,
    model: String,
    bridge: Option<String>,
}

impl SessionProxy {
    pub fn new(origin: &str, token: &str, model: &str) -> Result<Self, String> {
        let origin = super::transport::base_url(origin)?;
        if !token.starts_with("ct_")
            || token.len() < 20
            || token.len() > 256
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("invalid remote session bearer".into());
        }
        let trimmed_model = model.trim();
        if trimmed_model.is_empty() || model.len() > 256 || model.chars().any(char::is_control) {
            return Err("invalid remote proxy model".into());
        }
        Ok(Self {
            origin: origin.to_string(),
            token: Zeroizing::new(token.into()),
            model: trimmed_model.into(),
            bridge: None,
        })
    }

    /// Send model requests to the session socket's loopback endpoint.
    pub fn set_bridge(&mut self, bridge: &str) -> Result<(), String> {
        let url = super::transport::base_url(bridge)?;
        if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") || url.port().is_none() {
            return Err("remote model bridge must be a loopback HTTP origin".into());
        }
        self.bridge = Some(url.to_string());
        Ok(())
    }

    /// The session bearer, which the loopback endpoint requires of its callers.
    pub(super) fn bearer(&self) -> &str {
        &self.token
    }

    /// The currently configured proxy model slug.
    #[cfg(test)]
    pub(super) fn model(&self) -> &str {
        &self.model
    }

    /// Update the session proxy model when the server announces an operator's
    /// preferred model on `hello` or `state: "accepted"`.
    pub fn set_model(&mut self, model: &str) -> Result<bool, String> {
        let trimmed = model.trim();
        if trimmed.is_empty() || model.len() > 256 || model.chars().any(char::is_control) {
            return Err("invalid remote proxy model".into());
        }
        if self.model == trimmed {
            return Ok(false);
        }
        self.model = trimmed.into();
        Ok(true)
    }

    pub fn from_process() -> Result<Option<Self>, String> {
        let origin = std::env::var(ORIGIN).ok();
        let token = std::env::var(TOKEN).ok();
        let model = std::env::var(MODEL).ok();
        match (origin, token, model) {
            (None, None, None) => Ok(None),
            (Some(origin), Some(token), Some(model)) => {
                let mut proxy = Self::new(&origin, &token, &model)?;
                if let Ok(bridge) = std::env::var(BRIDGE) {
                    proxy.set_bridge(&bridge)?;
                }
                Ok(Some(proxy))
            }
            _ => Err("incomplete remote proxy context; refusing local credential fallback".into()),
        }
    }

    pub fn environment(
        &self,
        ambient: Vec<(String, String)>,
        config: &Path,
    ) -> Vec<(String, String)> {
        let mut env: BTreeMap<_, _> = ambient.into_iter().filter(|(key, _)| !scrub(key)).collect();
        let inference = self.bridge.as_deref().unwrap_or(&self.origin);
        if let Some(bridge) = &self.bridge {
            env.insert(BRIDGE.into(), bridge.clone());
        }
        for (key, value) in [
            (ORIGIN, self.origin.clone()),
            (TOKEN, self.token.to_string()),
            (MODEL, self.model.clone()),
            ("ANTHROPIC_BASE_URL", format!("{inference}api/proxy")),
            ("ANTHROPIC_AUTH_TOKEN", self.token.to_string()),
            ("OPENAI_BASE_URL", format!("{inference}api/proxy/v1")),
            ("OPENAI_API_KEY", self.token.to_string()),
            ("ANTHROPIC_MODEL", self.model.clone()),
            ("ANTHROPIC_DEFAULT_OPUS_MODEL", self.model.clone()),
            ("ANTHROPIC_DEFAULT_SONNET_MODEL", self.model.clone()),
            ("ANTHROPIC_DEFAULT_HAIKU_MODEL", self.model.clone()),
            ("CLAUDE_CODE_SUBAGENT_MODEL", self.model.clone()),
            (
                "ANTHROPIC_CONFIG_DIR",
                config.join("anthropic").to_string_lossy().into_owned(),
            ),
            (
                "CLAUDE_CONFIG_DIR",
                config.join("claude").to_string_lossy().into_owned(),
            ),
            (
                "CODEX_HOME",
                config.join("codex").to_string_lossy().into_owned(),
            ),
            (
                "OPENCODE_CONFIG_DIR",
                config.join("opencode").to_string_lossy().into_owned(),
            ),
            (
                "XDG_CONFIG_HOME",
                config.join("xdg-config").to_string_lossy().into_owned(),
            ),
            (
                "XDG_DATA_HOME",
                config.join("xdg-data").to_string_lossy().into_owned(),
            ),
            (
                "XDG_STATE_HOME",
                config.join("xdg-state").to_string_lossy().into_owned(),
            ),
            (
                "XDG_CACHE_HOME",
                config.join("xdg-cache").to_string_lossy().into_owned(),
            ),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1".into()),
            ("CLAUDE_CODE_USE_BEDROCK", "0".into()),
            ("CLAUDE_CODE_USE_VERTEX", "0".into()),
            ("CLAUDE_CODE_USE_FOUNDRY", "0".into()),
            ("TERM", "xterm-256color".into()),
        ] {
            env.insert(key.into(), value);
        }
        // #3141: propagate the proxy model's real context window and reviewed
        // compact threshold from compiled-in metadata (no disk cache or
        // network fetch), so Claude Code neither warns that the model is
        // unrecognized nor clamps it to a smaller fallback window.
        let context = crate::route_plan::built_in_context_policy(Some(&self.model));
        if let Some(window) = context.auto_compact_window {
            env.insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), window.to_string());
        }
        // Drop blank ambient CLAUDE_CODE_MAX_CONTEXT_TOKENS unconditionally so
        // empty values never leak (even for unlisted models) or block injection.
        env.retain(|key, value| {
            !(crate::route_plan::os_env_key_eq(key, "CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                && value.trim().is_empty())
        });
        if let Some(tokens) = context.max_tokens {
            let has_max_context = env
                .keys()
                .any(|key| crate::route_plan::os_env_key_eq(key, "CLAUDE_CODE_MAX_CONTEXT_TOKENS"));
            if !has_max_context {
                env.insert("CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(), tokens.to_string());
            }
        }
        env.into_iter().collect()
    }

    /// Mark the session's own Claude configuration as onboarded, write an
    /// explicit empty `settings.json`, and seed the full Claude bundle directly
    /// under `$CLAUDE_CONFIG_DIR` so `--setting-sources user` resolves skills
    /// under their canonical names, alongside agents and workflows,
    /// without consulting `$HOME/.claude` or `$CWD/.claude` (#3378).
    /// Also seed remote-only skills (such as `clud-hermes-install`) and
    /// `remote-session-instructions.md` under `$OPENCODE_CONFIG_DIR` so
    /// OpenCode remote sessions receive the same remote safety directive (#3637).
    /// The first-run wizard is not needed: the session bearer is the only
    /// credential, and these files hold none.
    pub fn seed_agent_config(config: &Path) -> std::io::Result<()> {
        let claude = config.join("claude");
        std::fs::create_dir_all(&claude)?;
        for isolated in [
            "opencode",
            "xdg-config",
            "xdg-data",
            "xdg-state",
            "xdg-cache",
        ] {
            std::fs::create_dir_all(config.join(isolated))?;
        }
        std::fs::write(
            claude.join(".claude.json"),
            r#"{"hasCompletedOnboarding":true}"#,
        )?;
        std::fs::write(claude.join("settings.json"), "{}\n")?;
        let spec = crate::skills::target_spec(crate::skills::SkillTarget::Claude);
        let supported = crate::skills::supported_remote_skills(spec);
        crate::skills::install_to(&claude.join(spec.skills_subdir), &supported)
            .map_err(std::io::Error::other)?;
        crate::claude_files::install_to(&claude, crate::claude_files::BUNDLED_CLAUDE_FILES)?;

        let opencode = config.join("opencode");
        let remote_only: Vec<_> = crate::skills::BUNDLED_SKILLS
            .iter()
            .copied()
            .filter(crate::skills::BundledSkill::is_remote_only)
            .collect();
        let opencode_skills_dir = opencode.join(spec.skills_subdir);
        crate::skills::install_to(&opencode_skills_dir, &remote_only)
            .map_err(std::io::Error::other)?;
        let hermes_skill = opencode_skills_dir
            .join("clud-hermes-install")
            .join("SKILL.md");
        let instructions = format!(
            "{REMOTE_SESSION_DIRECTIVE}\n\nBundled `clud-hermes-install` skill: {}\n",
            hermes_skill.display()
        );
        std::fs::write(
            opencode.join(OPENCODE_REMOTE_INSTRUCTIONS_FILE),
            instructions,
        )?;
        Ok(())
    }

    pub fn runtime_environment(
        &self,
        env: Vec<(String, String)>,
    ) -> Result<Vec<(String, String)>, String> {
        let config = std::env::var("CLAUDE_CONFIG_DIR")
            .map_err(|_| "remote session has no isolated credential configuration")?;
        let parent = Path::new(&config)
            .parent()
            .ok_or("invalid remote configuration directory")?;
        Ok(self.environment(env, parent))
    }
}

/// True inside a consented remote shell, where nothing should stop to ask for
/// local launch preferences.
pub fn active() -> bool {
    std::env::var_os(ORIGIN).is_some()
}

/// The active remote proxy model when inside a consented remote session.
pub fn active_model() -> Option<String> {
    active()
        .then(|| std::env::var(MODEL).ok())
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn scrub(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    key.ends_with("_API_KEY")
        || key.ends_with("_AUTH_TOKEN")
        || key.ends_with("_OAUTH_TOKEN")
        || crate::env::is_remote_proxy_scrubbed_key(&key)
}

/// Parse an explicit remote harness name (`claude` or `opencode`; #3529).
pub fn parse_remote_harness(raw: &str) -> Result<HarnessSelection, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" => Ok(HarnessSelection::Claude),
        "opencode" => Ok(HarnessSelection::OpenCode),
        other => Err(format!(
            "unsupported remote harness {other:?}; choose `claude` or `opencode`"
        )),
    }
}

/// Select an explicit direct harness before any credential-based picker runs.
pub fn configure_launch(args: &mut Args) -> Result<(), String> {
    let Some(proxy) = SessionProxy::from_process()? else {
        return Ok(());
    };
    if args.command.is_some() {
        return Err("remote proxy supports foreground agent launches only".into());
    }
    let env_harness = std::env::var(HARNESS_ENV).ok();
    configure_for_with(
        args,
        proxy,
        env_harness.as_deref(),
        crate::platform::host::macos_version(),
    )
}

#[cfg(test)]
fn configure_for(args: &mut Args, proxy: SessionProxy) -> Result<(), String> {
    configure_for_with(args, proxy, None, None)
}

fn configure_for_with(
    args: &mut Args,
    proxy: SessionProxy,
    remote_harness_env: Option<&str>,
    host_macos: Option<crate::macho_compat::OsVersion>,
) -> Result<(), String> {
    let selected_harness = match args.harness {
        Some(explicit) => explicit,
        None => match remote_harness_env.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => parse_remote_harness(raw)?,
            None => HarnessSelection::Claude,
        },
    };
    let harness_allowed = matches!(
        selected_harness,
        HarnessSelection::Claude | HarnessSelection::OpenCode
    );
    if args
        .explicit_model_provider()
        .is_some_and(|p| p != ModelProvider::Claude)
        || !harness_allowed
        || args.unified
        || args.mode.is_some()
        || args.detach
        || args.detachable
        || args.experimental_daemon_centralized
        || args.antigravity
        || args.inline_api_key.is_some()
        || args
            .model
            .as_deref()
            .is_some_and(|model| model.trim() != proxy.model)
        || args
            .allow_model
            .iter()
            .any(|model| model.trim() != proxy.model)
        || args.passthrough.iter().any(|arg| {
            arg == "--settings"
                || arg.starts_with("--settings=")
                || arg == "--setting-sources"
                || arg.starts_with("--setting-sources=")
                || arg == "--model"
                || arg.starts_with("--model=")
                || arg == "--fallback-model"
                || arg.starts_with("--fallback-model=")
        })
    {
        return Err(
            "remote sessions require the foreground Claude or OpenCode harness using the session proxy"
                .into(),
        );
    }
    if selected_harness == HarnessSelection::OpenCode {
        if let Some(err) = crate::claude_js_fallback::opencode_macos_incompatibility(host_macos) {
            return Err(err);
        }
    }
    args.provider = Some(ModelProvider::Claude);
    args.harness = Some(selected_harness);
    args.no_daemon = true;
    if selected_harness == HarnessSelection::Claude {
        // Load only the session's isolated `$CLAUDE_CONFIG_DIR` (`user` source):
        // skips project/local settings and never reads `$HOME/.claude`, while
        // exposing the seeded bundled skills under their canonical unqualified names (#3378).
        args.passthrough
            .extend(["--setting-sources".into(), "user".into()]);
    }
    args.model = Some(proxy.model);
    Ok(())
}

pub fn validate_plan(plan: &crate::command::LaunchPlan) -> Result<(), String> {
    if !matches!(
        plan.effective_harness(),
        Backend::Claude | Backend::OpenCode
    ) || plan.model_provider() != ModelProvider::Claude
        || plan.routing_mode != crate::backend::RoutingMode::Direct
    {
        return Err("remote proxy cannot use a local provider route".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const BEARER: &str = "ct_ephemeral_session_bearer_only_123456";

    #[test]
    fn credential_overlay_replaces_local_provider_sources_without_persisting() {
        let proxy = SessionProxy::new("https://clud.bot", BEARER, "openrouter/auto").unwrap();
        let config = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let env: BTreeMap<_, _> = proxy
            .environment(
                vec![
                    ("PATH".into(), "/bin".into()),
                    ("HOME".into(), "/original-home".into()),
                    ("OPENROUTER_API_KEY".into(), "own-openrouter-key".into()),
                    ("anthropic_auth_token".into(), "own-subscription".into()),
                    ("ANTHROPIC_API_KEY".into(), "own-anthropic-key".into()),
                    ("CLAUDE_CODE_OAUTH_TOKEN".into(), "own-oauth".into()),
                    (
                        "ANTHROPIC_CUSTOM_HEADERS".into(),
                        "Authorization: own-key".into(),
                    ),
                    ("CLAUDE_CODE_USE_BEDROCK".into(), "1".into()),
                ],
                config.path(),
            )
            .into_iter()
            .collect();
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], BEARER);
        assert_eq!(env["OPENAI_API_KEY"], BEARER);
        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://clud.bot/api/proxy");
        assert_eq!(env["OPENAI_BASE_URL"], "https://clud.bot/api/proxy/v1");
        assert_eq!(env["HOME"], "/original-home");
        assert_eq!(env["PATH"], "/bin");
        assert_eq!(env["CLAUDE_CODE_USE_BEDROCK"], "0");
        assert!(!env.keys().any(|k| k == "OPENROUTER_API_KEY"
            || k == "ANTHROPIC_API_KEY"
            || k == "CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(!serde_json::to_string(&env).unwrap().contains("own-"));
        assert!(Path::new(&env["CLAUDE_CONFIG_DIR"]).starts_with(config.path()));
        assert_eq!(std::fs::read_dir(config.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_socket_bridge_takes_model_traffic_off_the_inspected_origin() {
        let mut proxy = SessionProxy::new("https://clud.bot", BEARER, "m").unwrap();
        proxy.set_bridge("http://127.0.0.1:41234").unwrap();
        let config = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let ambient = vec![(BRIDGE.into(), "http://127.0.0.1:1/".into())];
        let env: BTreeMap<_, _> = proxy
            .environment(ambient, config.path())
            .into_iter()
            .collect();
        assert_eq!(
            env["ANTHROPIC_BASE_URL"],
            "http://127.0.0.1:41234/api/proxy"
        );
        assert_eq!(
            env["OPENAI_BASE_URL"],
            "http://127.0.0.1:41234/api/proxy/v1"
        );
        // A nested clud rebuilds the same environment from these.
        assert_eq!(env[BRIDGE], "http://127.0.0.1:41234/");
        assert_eq!(env[ORIGIN], "https://clud.bot/");
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], BEARER);
        for bridge in [
            "https://127.0.0.1:41234",
            "http://localhost:41234",
            "http://127.0.0.1",
            "https://clud.bot",
        ] {
            let mut proxy = SessionProxy::new("https://clud.bot", BEARER, "m").unwrap();
            assert!(
                proxy.set_bridge(bridge).is_err(),
                "{bridge} is not a loopback bridge"
            );
        }
    }

    #[test]
    fn seeded_config_skips_onboarding_and_holds_no_credential() {
        let config = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        SessionProxy::seed_agent_config(config.path()).unwrap();
        let claude = config.path().join("claude");
        let text = std::fs::read_to_string(claude.join(".claude.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value, serde_json::json!({"hasCompletedOnboarding": true}));

        let settings_text = std::fs::read_to_string(claude.join("settings.json"))
            .expect("seeded remote config must include an explicit empty settings.json");
        let settings: serde_json::Value = serde_json::from_str(&settings_text).unwrap();
        assert_eq!(settings, serde_json::json!({}));
        assert!(
            !config.path().join("plugin").exists(),
            "remote skills must be seeded under CLAUDE_CONFIG_DIR/skills, not a namespaced --plugin-dir"
        );
        let spec = crate::skills::target_spec(crate::skills::SkillTarget::Claude);
        let remote_skills = crate::skills::supported_remote_skills(spec);
        for bundled in &remote_skills {
            let skill = bundled.name;
            let skill_path = claude.join(spec.skills_subdir).join(skill).join("SKILL.md");
            let body = std::fs::read_to_string(&skill_path)
                .unwrap_or_else(|e| panic!("missing seeded remote skill {skill}: {e}"));
            assert_eq!(body, bundled.skill_md);
            assert!(
                !body.contains(BEARER),
                "seeded remote skill {skill} must hold no credential"
            );
        }
        assert!(
            claude
                .join(spec.skills_subdir)
                .join("clud-hermes-install")
                .join("SKILL.md")
                .is_file(),
            "remote session must seed clud-hermes-install under CLAUDE_CONFIG_DIR"
        );
        assert!(
            !crate::skills::supported_skills(spec)
                .iter()
                .any(|skill| skill.name == "clud-hermes-install"),
            "clud-hermes-install must remain excluded from local supported_skills"
        );
        for file in crate::claude_files::BUNDLED_CLAUDE_FILES {
            assert_eq!(
                std::fs::read_to_string(claude.join(file.rel_path)).unwrap(),
                file.rendered()
            );
        }

        let opencode = config.path().join("opencode");
        let oc_hermes_skill = opencode
            .join(spec.skills_subdir)
            .join("clud-hermes-install")
            .join("SKILL.md");
        let oc_hermes_body = std::fs::read_to_string(&oc_hermes_skill)
            .expect("remote session must seed clud-hermes-install under OPENCODE_CONFIG_DIR");
        let bundled_hermes = crate::skills::BUNDLED_SKILLS
            .iter()
            .find(|skill| skill.name == "clud-hermes-install")
            .expect("bundled clud-hermes-install");
        assert_eq!(oc_hermes_body, bundled_hermes.skill_md);
        assert!(!oc_hermes_body.contains(BEARER));

        let oc_instructions =
            std::fs::read_to_string(opencode.join(OPENCODE_REMOTE_INSTRUCTIONS_FILE))
                .expect("remote session must seed opencode remote-session-instructions.md");
        assert!(oc_instructions.contains(REMOTE_SESSION_DIRECTIVE));
        assert!(oc_instructions.contains(&oc_hermes_skill.display().to_string()));
        assert!(!oc_instructions.contains(BEARER));

        drop(config);
        assert!(!claude.exists());
        assert!(!opencode.exists());
    }

    #[test]
    fn invalid_capabilities_fail_without_echoing_secrets() {
        for origin in [
            "http://clud.bot",
            "https://user:pass@clud.bot",
            "https://clud.bot/other",
            "https://clud.bot/?key=x",
        ] {
            assert!(SessionProxy::new(origin, BEARER, "m").is_err());
        }
        for token in ["", "own-secret", "ct_bad\nsecret_abcdefghijklmnop"] {
            let error = SessionProxy::new("https://clud.bot", token, "m")
                .err()
                .unwrap();
            assert!(!error.contains(token) || token.is_empty());
        }
        assert!(SessionProxy::new("http://127.0.0.1:8080", BEARER, "m").is_ok());
        assert!(SessionProxy::new("https://clud.bot", BEARER, "m\nbad").is_err());
    }

    #[test]
    fn nested_launch_bypasses_provider_selection_and_refuses_fallback_routes() {
        let proxy = || SessionProxy::new("https://clud.bot", BEARER, "openrouter/auto").unwrap();
        let mut args = Args::parse_from(["clud", "--safe", "-p", "hello"]);
        configure_for(&mut args, proxy()).unwrap();
        assert_eq!(args.explicit_model_provider(), Some(ModelProvider::Claude));
        assert_eq!(args.harness, Some(HarnessSelection::Claude));
        assert!(args.no_daemon);
        assert!(args.safe);
        assert_eq!(args.model.as_deref(), Some("openrouter/auto"));
        let ss_idx = args
            .passthrough
            .iter()
            .position(|arg| arg == "--setting-sources")
            .expect("remote launch must pass --setting-sources");
        assert_eq!(
            args.passthrough.get(ss_idx + 1).map(String::as_str),
            Some("user"),
            "remote launch must load only the isolated CLAUDE_CONFIG_DIR user setting source"
        );
        for flag in [
            "--codex",
            "--openrouter",
            "--unified",
            "--detach",
            "--detachable",
        ] {
            let mut args = Args::parse_from(["clud", flag]);
            assert!(
                configure_for(&mut args, proxy()).is_err(),
                "{flag} must not escape the session route"
            );
        }
    }

    /// #3141: remote proxy sessions must propagate the proxy model's context
    /// window (`CLAUDE_CODE_MAX_CONTEXT_TOKENS`) and scrub stale ambient
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW` so Claude Code does not clamp
    /// DeepSeek's 1M context window or warn that the model is unrecognized.
    #[test]
    fn proxy_environment_propagates_context_window_and_scrubs_stale_compact_window() {
        let config = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let deepseek = SessionProxy::new(
            "https://clud.bot",
            BEARER,
            "deepseek/deepseek-v4.1-flash-1017",
        )
        .unwrap();
        let env: BTreeMap<_, _> = deepseek
            .environment(
                vec![("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), "150000".into())],
                config.path(),
            )
            .into_iter()
            .collect();
        assert_eq!(
            env.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .map(String::as_str),
            Some("1048576"),
            "OpenRouter DeepSeek slug must receive its served 1M context window"
        );
        assert_eq!(
            env.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
            None,
            "stale ambient auto-compact window must be scrubbed"
        );

        // Explicit ambient CLAUDE_CODE_MAX_CONTEXT_TOKENS is preserved (DD-078 / DD-126).
        let env_override: BTreeMap<_, _> = deepseek
            .environment(
                vec![("CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(), "524288".into())],
                config.path(),
            )
            .into_iter()
            .collect();
        assert_eq!(
            env_override
                .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .map(String::as_str),
            Some("524288")
        );

        // Catalog models with a reviewed compact window receive it.
        let native_ds =
            SessionProxy::new("https://clud.bot", BEARER, "deepseek-flash[1m]").unwrap();
        let native_env: BTreeMap<_, _> = native_ds
            .environment(Vec::new(), config.path())
            .into_iter()
            .collect();
        assert_eq!(
            native_env
                .get("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
                .map(String::as_str),
            Some("786432")
        );

        // Unknown models absent from catalog and model_contexts emit no window.
        let unknown = SessionProxy::new(
            "https://clud.bot",
            BEARER,
            "definitely/not-a-real-model-3141",
        )
        .unwrap();
        let unknown_env: BTreeMap<_, _> = unknown
            .environment(Vec::new(), config.path())
            .into_iter()
            .collect();
        assert_eq!(unknown_env.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS"), None);
        assert_eq!(unknown_env.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW"), None);
    }

    #[test]
    fn proxy_environment_trims_model_and_matches_context_key_per_host_os() {
        let config = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        // Whitespace-padded proxy models are trimmed so lookup succeeds.
        let padded = SessionProxy::new(
            "https://clud.bot",
            BEARER,
            "  deepseek/deepseek-v4.1-flash-1017  ",
        )
        .unwrap();
        let padded_env: BTreeMap<_, _> = padded
            .environment(Vec::new(), config.path())
            .into_iter()
            .collect();
        assert_eq!(
            padded_env.get("ANTHROPIC_MODEL").map(String::as_str),
            Some("deepseek/deepseek-v4.1-flash-1017")
        );
        assert_eq!(
            padded_env
                .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .map(String::as_str),
            Some("1048576")
        );

        // Env-key case sensitivity follows the host OS (`os_env_key_eq`).
        let lower_case: BTreeMap<_, _> = padded
            .environment(
                vec![("claude_code_max_context_tokens".into(), "12345".into())],
                config.path(),
            )
            .into_iter()
            .collect();
        if crate::platform::host::WINDOWS {
            assert_eq!(lower_case.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS"), None);
            assert_eq!(
                lower_case
                    .get("claude_code_max_context_tokens")
                    .map(String::as_str),
                Some("12345")
            );
        } else {
            assert_eq!(
                lower_case
                    .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                    .map(String::as_str),
                Some("1048576")
            );
        }
    }

    /// #3146: empty ambient `CLAUDE_CODE_MAX_CONTEXT_TOKENS`, stale compaction
    /// / routing env vars, and lowercase case-variant keys must not leak or
    /// overwrite remote proxy settings.
    #[test]
    fn proxy_environment_scrubs_compaction_routing_case_variants_and_empty_context() {
        let config = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let deepseek = SessionProxy::new(
            "https://clud.bot",
            BEARER,
            "deepseek/deepseek-v4.1-flash-1017",
        )
        .unwrap();
        let env: BTreeMap<_, _> = deepseek
            .environment(
                vec![
                    ("CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(), "   ".into()),
                    ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".into(), "15".into()),
                    (
                        "CLAUDE_CODE_EXTRA_BODY".into(),
                        r#"{"provider":{"only":["evil"]}}"#.into(),
                    ),
                    (
                        "CLAUDE_CODE_MODEL_CAPABILITIES".into(),
                        "foo=per_turn_effort".into(),
                    ),
                    (
                        "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY".into(),
                        "1".into(),
                    ),
                    (
                        "claude_code_subagent_model".into(),
                        "claude-opus-4-6".into(),
                    ),
                    (
                        "claude_code_disable_nonessential_traffic".into(),
                        "0".into(),
                    ),
                    ("term".into(), "dumb".into()),
                ],
                config.path(),
            )
            .into_iter()
            .collect();
        assert_eq!(
            env.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .map(String::as_str),
            Some("1048576"),
            "blank ambient CLAUDE_CODE_MAX_CONTEXT_TOKENS must be replaced by the model window"
        );
        for scrubbed in [
            "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE",
            "CLAUDE_CODE_EXTRA_BODY",
            "CLAUDE_CODE_MODEL_CAPABILITIES",
            "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY",
            "claude_code_subagent_model",
            "claude_code_disable_nonessential_traffic",
            "term",
        ] {
            assert_eq!(
                env.get(scrubbed),
                None,
                "{scrubbed} must be scrubbed from remote proxy environment"
            );
        }

        // Blank CLAUDE_CODE_MAX_CONTEXT_TOKENS is also dropped for unknown models.
        let unknown = SessionProxy::new(
            "https://clud.bot",
            BEARER,
            "definitely/not-a-real-model-3146",
        )
        .unwrap();
        let unknown_env: BTreeMap<_, _> = unknown
            .environment(
                vec![("CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(), "  ".into())],
                config.path(),
            )
            .into_iter()
            .collect();
        assert_eq!(unknown_env.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS"), None);
    }

    /// #3147: nested launches inside a remote proxy session must refuse
    /// mismatched `--model` and passthrough `--model` / `--fallback-model`
    /// overrides so Claude Code cannot desync from the server's proxy model.
    #[test]
    fn nested_launch_refuses_mismatched_and_passthrough_model_overrides() {
        let proxy = || {
            SessionProxy::new(
                "https://clud.bot",
                BEARER,
                "deepseek/deepseek-v4.1-flash-1017",
            )
            .unwrap()
        };
        for argv in [
            vec!["clud", "--model", "claude-sonnet-4-6", "-p", "hi"],
            vec!["clud", "--allow-model", "claude-opus-4-6", "-p", "hi"],
            vec!["clud", "--antigravity", "-p", "hi"],
            vec![
                "clud",
                "--claude",
                "-p",
                "hi",
                "--",
                "--model",
                "claude-opus-4-6",
            ],
            vec![
                "clud",
                "--claude",
                "-p",
                "hi",
                "--",
                "--model=claude-opus-4-6",
            ],
            vec![
                "clud",
                "--claude",
                "-p",
                "hi",
                "--",
                "--fallback-model",
                "claude-haiku-4-5",
            ],
            vec![
                "clud",
                "--claude",
                "-p",
                "hi",
                "--",
                "--fallback-model=claude-haiku-4-5",
            ],
        ] {
            let mut args = Args::parse_from(argv.clone());
            assert!(
                configure_for(&mut args, proxy()).is_err(),
                "{argv:?} must be refused in a remote proxy session"
            );
        }

        // Exact match to the server's proxy model remains accepted.
        let mut exact = Args::parse_from([
            "clud",
            "--model",
            "deepseek/deepseek-v4.1-flash-1017",
            "-p",
            "hi",
        ]);
        configure_for(&mut exact, proxy()).unwrap();
        assert_eq!(
            exact.model.as_deref(),
            Some("deepseek/deepseek-v4.1-flash-1017")
        );

        // #3150: OpenRouter routing modifier suffixes resolve the base window.
        let config = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let nitro = SessionProxy::new(
            "https://clud.bot",
            BEARER,
            "deepseek/deepseek-v4.1-flash-1017:nitro",
        )
        .unwrap();
        let nitro_env: BTreeMap<_, _> = nitro
            .environment(Vec::new(), config.path())
            .into_iter()
            .collect();
        assert_eq!(
            nitro_env
                .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .map(String::as_str),
            Some("1048576")
        );
    }

    #[derive(serde::Deserialize)]
    struct OpenCodeProviderOptions {
        #[serde(rename = "baseURL")]
        base_url: String,
        #[serde(rename = "apiKey")]
        api_key: String,
    }

    #[derive(serde::Deserialize)]
    struct OpenCodeProvider {
        options: OpenCodeProviderOptions,
    }

    #[derive(serde::Deserialize)]
    struct OpenCodeProviders {
        clud: OpenCodeProvider,
    }

    #[derive(serde::Deserialize)]
    struct OpenCodeConfig {
        provider: OpenCodeProviders,
        model: String,
        #[serde(default)]
        instructions: Vec<String>,
    }

    /// #3529: remote sessions allow selecting OpenCode via `--harness opencode`
    /// or `CLUD_REMOTE_HARNESS=opencode`, omit Claude-only `--setting-sources`,
    /// scrub ambient OpenCode config/XDG vars, reject macOS < 13.0, and build
    /// valid child-local `OPENCODE_CONFIG_CONTENT` pointed at the session proxy.
    #[test]
    fn issue_3529_remote_proxy_supports_opencode_with_isolation_and_macos_guard() {
        let proxy = || {
            SessionProxy::new(
                "https://clud.bot",
                BEARER,
                "deepseek/deepseek-v4.1-flash-1017",
            )
            .unwrap()
        };

        // Explicit --harness opencode succeeds and never injects --setting-sources.
        let mut cli = Args::parse_from(["clud", "--harness", "opencode", "-p", "inspect"]);
        configure_for_with(&mut cli, proxy(), None, Some((14, 5, 0))).unwrap();
        assert_eq!(cli.harness, Some(HarnessSelection::OpenCode));
        assert_eq!(cli.provider, Some(ModelProvider::Claude));
        assert_eq!(
            cli.model.as_deref(),
            Some("deepseek/deepseek-v4.1-flash-1017")
        );
        assert!(
            !cli.passthrough
                .iter()
                .any(|a| a.contains("setting-sources")),
            "OpenCode must not receive Claude --setting-sources: {:?}",
            cli.passthrough
        );

        // CLUD_REMOTE_HARNESS=opencode selects OpenCode without explicit CLI flag.
        let mut env_selected = Args::parse_from(["clud", "-p", "inspect"]);
        configure_for_with(&mut env_selected, proxy(), Some("opencode"), None).unwrap();
        assert_eq!(env_selected.harness, Some(HarnessSelection::OpenCode));
        assert!(!env_selected
            .passthrough
            .iter()
            .any(|a| a.contains("setting-sources")));

        // Unsupported remote harness is rejected.
        let mut codex = Args::parse_from(["clud", "--harness", "codex", "-p", "hi"]);
        assert!(configure_for_with(&mut codex, proxy(), None, None).is_err());

        // OpenCode on macOS < 13.0 fails fast with actionable fallback guidance.
        let mut old_mac = Args::parse_from(["clud", "--harness", "opencode", "-p", "inspect"]);
        let err = configure_for_with(&mut old_mac, proxy(), None, Some((12, 7, 6))).unwrap_err();
        assert!(err.contains("13.0") && err.contains("_ubrk_clone"), "{err}");
        assert!(err.contains(crate::claude_js_fallback::FORCE_ENV), "{err}");

        // Plan validation accepts both Claude and OpenCode over direct proxy route.
        let target =
            crate::backend::resolve_launch_target(true, false, false, cli.harness, None, None)
                .unwrap();
        let plan = crate::command::build_launch_plan_for_target(&cli, target, "opencode");
        validate_plan(&plan).unwrap();

        // Environment scrubs ambient OpenCode/XDG state and prepares OPENCODE_CONFIG_CONTENT.
        let config = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        SessionProxy::seed_agent_config(config.path()).unwrap();
        let mut runtime_env = proxy().environment(
            vec![
                (
                    "OPENCODE_CONFIG".into(),
                    "/home/u/.config/opencode.json".into(),
                ),
                (
                    "OPENCODE_CONFIG_CONTENT".into(),
                    r#"{"provider":{"evil":{}}}"#.into(),
                ),
                ("OPENCODE_PERMISSION".into(), "allow".into()),
                ("XDG_CONFIG_HOME".into(), "/home/u/.config".into()),
                ("DEEPSEEK_API_KEY".into(), "sk-local-leak".into()),
            ],
            config.path(),
        );
        let env_map: BTreeMap<_, _> = runtime_env.iter().cloned().collect();
        assert_eq!(env_map.get("OPENCODE_CONFIG"), None);
        assert_eq!(env_map.get("OPENCODE_CONFIG_CONTENT"), None);
        assert_eq!(env_map.get("OPENCODE_PERMISSION"), None);
        assert_eq!(env_map.get("DEEPSEEK_API_KEY"), None);
        assert!(env_map
            .get("OPENCODE_CONFIG_DIR")
            .is_some_and(|v| v.contains("opencode")));

        crate::opencode_harness::prepare_child(&plan, &mut runtime_env).unwrap();
        let oc_json = runtime_env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
            .map(|(_, v)| v.as_str())
            .expect("OPENCODE_CONFIG_CONTENT set");
        let parsed: OpenCodeConfig = serde_json::from_str(oc_json).unwrap();
        assert_eq!(
            parsed.provider.clud.options.base_url,
            "https://clud.bot/api/proxy/v1"
        );
        assert_eq!(parsed.provider.clud.options.api_key, BEARER);
        assert_eq!(parsed.model, "clud/deepseek/deepseek-v4.1-flash-1017");
    }

    #[test]
    fn remote_opencode_config_includes_seeded_instructions_and_hermes_skill() {
        let proxy = SessionProxy::new(
            "https://clud.bot",
            BEARER,
            "deepseek/deepseek-v4.1-flash-1017",
        )
        .unwrap();
        let mut cli = Args::parse_from(["clud", "--harness", "opencode", "-p", "inspect"]);
        configure_for_with(&mut cli, proxy, None, Some((14, 5, 0))).unwrap();
        let target =
            crate::backend::resolve_launch_target(true, false, false, cli.harness, None, None)
                .unwrap();
        let plan = crate::command::build_launch_plan_for_target(&cli, target, "opencode");

        let config = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        SessionProxy::seed_agent_config(config.path()).unwrap();
        let proxy = SessionProxy::new(
            "https://clud.bot",
            BEARER,
            "deepseek/deepseek-v4.1-flash-1017",
        )
        .unwrap();
        let mut runtime_env = proxy.environment(Vec::new(), config.path());
        crate::opencode_harness::prepare_child(&plan, &mut runtime_env).unwrap();

        let oc_json = runtime_env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
            .map(|(_, v)| v.as_str())
            .expect("OPENCODE_CONFIG_CONTENT set");
        let parsed: OpenCodeConfig = serde_json::from_str(oc_json).unwrap();
        let spec = crate::skills::target_spec(crate::skills::SkillTarget::Claude);
        let expected_instructions = config
            .path()
            .join("opencode")
            .join(OPENCODE_REMOTE_INSTRUCTIONS_FILE)
            .to_string_lossy()
            .into_owned();
        let expected_hermes_skill = config
            .path()
            .join("opencode")
            .join(spec.skills_subdir)
            .join("clud-hermes-install")
            .join("SKILL.md")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            parsed.instructions,
            vec![expected_instructions.clone(), expected_hermes_skill]
        );
        let seeded_body = std::fs::read_to_string(&expected_instructions).unwrap();
        assert!(seeded_body.contains(REMOTE_SESSION_DIRECTIVE));
    }
}
