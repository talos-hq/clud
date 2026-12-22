//! Session-scoped inference routing. Never consult or persist provider credentials.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::args::Args;
use crate::backend::{Backend, HarnessSelection, ModelProvider};
use zeroize::Zeroizing;

pub(crate) const ORIGIN: &str = "CLUD_REMOTE_PROXY_ORIGIN";
const TOKEN: &str = "CLUD_REMOTE_PROXY_TOKEN";
pub(crate) const MODEL: &str = "CLUD_REMOTE_PROXY_MODEL";
/// The loopback model endpoint of the session socket (`bridge.rs`), when the
/// server offers one. Model requests go there instead of to the origin.
const BRIDGE: &str = "CLUD_REMOTE_PROXY_BRIDGE";

/// Bundled skills seeded into every `clud remote` session's isolated Claude
/// plugin directory so the remote agent sees them even with `--setting-sources ""`.
pub(crate) const REMOTE_SESSION_SKILLS: &[&str] =
    &["clud-hermes-install", "clud-computer-use", "clud-secret"];

/// System-prompt guidance appended inside a `clud remote` Claude launch.
pub(crate) const REMOTE_SESSION_DIRECTIVE: &str = "Remote session safety: load the bundled `clud-hermes-install` skill before installing, configuring, or troubleshooting Hermes. Never delete, wipe, reset, or overwrite existing user settings, credentials, or installations without an explicit user request.";

const REMOTE_PLUGIN_MANIFEST: &str = concat!(
    "{\n",
    "  \"name\": \"clud-remote-skills\",\n",
    "  \"version\": \"0.0.0\",\n",
    "  \"description\": \"Session-scoped bundled skills for clud remote\"\n",
    "}\n"
);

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

    /// Mark the session's own Claude configuration as onboarded and seed the
    /// session-scoped plugin holding core bundled skills (including
    /// `clud-hermes-install`). The first-run wizard is not needed: the session
    /// bearer is the only credential, and these files hold none.
    pub fn seed_agent_config(config: &Path) -> std::io::Result<()> {
        let claude = config.join("claude");
        std::fs::create_dir_all(&claude)?;
        std::fs::write(
            claude.join(".claude.json"),
            r#"{"hasCompletedOnboarding":true}"#,
        )?;
        seed_remote_plugin(config)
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

/// Session-scoped plugin directory seeded by [`SessionProxy::seed_agent_config`],
/// resolved from `$CLAUDE_CONFIG_DIR`'s parent when running inside a remote proxy session.
pub(crate) fn session_plugin_dir() -> Option<PathBuf> {
    if !active() {
        return None;
    }
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")?;
    session_plugin_dir_for_claude_config(Path::new(&config))
}

fn session_plugin_dir_for_claude_config(claude_config: &Path) -> Option<PathBuf> {
    let plugin = claude_config.parent()?.join("plugin");
    plugin
        .join(".claude-plugin")
        .join("plugin.json")
        .is_file()
        .then_some(plugin)
}

fn seed_remote_plugin(config: &Path) -> std::io::Result<()> {
    let plugin = config.join("plugin");
    let manifest_dir = plugin.join(".claude-plugin");
    std::fs::create_dir_all(&manifest_dir)?;
    std::fs::write(manifest_dir.join("plugin.json"), REMOTE_PLUGIN_MANIFEST)?;
    crate::skills::install_selected_under(&plugin, REMOTE_SESSION_SKILLS).map_err(
        |err| match err {
            crate::skills::InstallError::Io(io) => io,
            crate::skills::InstallError::NoHomeDir => {
                std::io::Error::new(std::io::ErrorKind::NotFound, err.to_string())
            }
        },
    )?;
    Ok(())
}

fn scrub(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    key.ends_with("_API_KEY")
        || key.ends_with("_AUTH_TOKEN")
        || key.ends_with("_OAUTH_TOKEN")
        || key.starts_with("ANTHROPIC_")
        || key.starts_with("OPENAI_")
        || key.starts_with("OPENROUTER_")
        || matches!(
            key.as_str(),
            ORIGIN
                | TOKEN
                | MODEL
                | BRIDGE
                | "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"
                | "CLAUDE_CODE_API_KEY_HELPER"
                | "CLAUDE_CODE_AUTO_COMPACT_WINDOW"
                | "CLAUDE_CODE_CUSTOM_HEADERS"
                | "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"
                | "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY"
                | "CLAUDE_CODE_EXTRA_BODY"
                | "CLAUDE_CODE_MODEL_CAPABILITIES"
                | "CLAUDE_CODE_SUBAGENT_MODEL"
                | "CLAUDE_CODE_USE_BEDROCK"
                | "CLAUDE_CODE_USE_VERTEX"
                | "CLAUDE_CODE_USE_FOUNDRY"
                | "CLAUDE_CONFIG_DIR"
                | "CODEX_HOME"
                | "CODEX_AUTH_JSON"
                | "ENV"
                | "BASH_ENV"
                | "ZDOTDIR"
                | "TERM"
                | "CLUD_PROVIDER"
                | "CLUD_SUBSCRIPTION_PROVIDER"
                | "CLUD_ALLOW_METERED"
                | "CLUD_METERED_PROVIDER"
        )
}

/// Select an explicit direct harness before any credential-based picker runs.
pub fn configure_launch(args: &mut Args) -> Result<(), String> {
    let Some(proxy) = SessionProxy::from_process()? else {
        return Ok(());
    };
    if args.command.is_some() {
        return Err("remote proxy supports foreground agent launches only".into());
    }
    configure_for(args, proxy)
}

fn configure_for(args: &mut Args, proxy: SessionProxy) -> Result<(), String> {
    if args
        .explicit_model_provider()
        .is_some_and(|p| p != ModelProvider::Claude)
        || args.harness.is_some_and(|h| h != HarnessSelection::Claude)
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
            "remote sessions require the foreground Claude harness using the session proxy".into(),
        );
    }
    args.provider = Some(ModelProvider::Claude);
    args.harness = Some(HarnessSelection::Claude);
    args.no_daemon = true;
    // No apiKeyHelper or stored provider configuration from user/project settings.
    args.passthrough
        .extend(["--setting-sources".into(), String::new()]);
    args.model = Some(proxy.model);
    Ok(())
}

pub fn validate_plan(plan: &crate::command::LaunchPlan) -> Result<(), String> {
    if plan.effective_harness() != Backend::Claude
        || plan.model_provider() != ModelProvider::Claude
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
        let text = std::fs::read_to_string(config.path().join("claude/.claude.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value, serde_json::json!({"hasCompletedOnboarding": true}));

        let plugin = session_plugin_dir_for_claude_config(&config.path().join("claude"))
            .expect("seeded remote config must include a plugin dir");
        assert_eq!(plugin, config.path().join("plugin"));
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(plugin.join(".claude-plugin/plugin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["name"], "clud-remote-skills");
        for skill in REMOTE_SESSION_SKILLS {
            let skill_path = plugin
                .join("skills") // skill-source-lint: allow (asserts seeded remote plugin layout, not a writer)
                .join(skill)
                .join("SKILL.md");
            let body = std::fs::read_to_string(&skill_path)
                .unwrap_or_else(|e| panic!("missing seeded remote skill {skill}: {e}"));
            assert!(
                !body.contains(BEARER),
                "seeded remote skill {skill} must hold no credential"
            );
        }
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
}
