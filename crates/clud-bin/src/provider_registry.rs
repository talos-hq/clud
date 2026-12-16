//! Registry of "Anthropic-compatible API-key providers": providers that speak
//! the Anthropic Messages API directly rather than needing a translation
//! bridge (as Codex does): DeepSeek, Kimi, and OpenRouter. Each row drives
//! the direct child-env overlay and, through `AnthropicCompatRoute`, the
//! unified gateway's route list (#937, design in #936's "Generalization").
//!
//! This is a pure data hoist -- see #936 for why a `&'static` descriptor
//! table plus guardrail tests was chosen over a `dyn Provider` trait object:
//! every provider is known at compile time, and it matches this repo's
//! established pattern (`CatalogModel`, `BUNDLED_SKILLS`, `BUNDLED_TOOLS`).

use crate::backend::ModelProvider;

/// Optional per-role Claude Code model pins for gateways whose recommended
/// profile does not use one model for every role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnthropicCompatRoleModels {
    pub opus: &'static str,
    pub sonnet: &'static str,
    pub haiku: &'static str,
    pub fable: Option<&'static str>,
    pub subagent: &'static str,
}

/// Descriptor for one Anthropic-compatible API-key provider. Fields capture
/// everything that varies between such providers; the shared logic (vault
/// access, preflight, child-env overlay, gateway proxying) stays provider-
/// neutral and is parameterized by these values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnthropicCompatProvider {
    pub provider: ModelProvider,
    /// Human-readable name, e.g. "DeepSeek".
    pub display_name: &'static str,
    /// `settings.json` / `--provider` value, e.g. "deepseek".
    pub settings_id: &'static str,
    /// CLI shortcut flag, e.g. "--deepseek".
    pub cli_flag: &'static str,
    /// Native-vault service identifier: the `keyring` service on non-Windows
    /// and the first half of the Windows Credential Manager target built by
    /// `provider_auth::vault_target`. Changing an existing provider's value
    /// orphans every already-stored credential in the OS credential vault.
    pub vault_service: &'static str,
    /// Native-vault account identifier: the `keyring` account on non-Windows
    /// and the second half of the Windows target. Same continuity guarantee
    /// as `vault_service`.
    pub vault_account: &'static str,
    /// API-key environment variable read as the last credential source when
    /// neither the vault nor the fallback file holds a key (#1891). Read
    /// only: clud never persists it.
    pub api_key_env: &'static str,
    /// Anthropic-compatible base URL the child talks to, e.g.
    /// `https://api.deepseek.com/anthropic`.
    pub anthropic_base_url: &'static str,
    /// Cheap provider-owned authenticated GET used to classify a stored key
    /// before launching the harness. This endpoint must not generate tokens.
    pub credential_probe_url: &'static str,
    /// `clud auth login <settings_id>` -- surfaced in preflight failure
    /// messages.
    pub login_command: &'static str,
    /// Wire model ID placed in the haiku/subagent env slots by the child-env
    /// overlay (e.g. `CLAUDE_CODE_SUBAGENT_MODEL`, `ANTHROPIC_DEFAULT_HAIKU_MODEL`).
    pub subagent_wire_id: &'static str,
    /// Distinct Claude Code role mappings, when the provider documents them.
    /// `None` preserves the DeepSeek/Kimi single-profile behavior.
    pub role_models: Option<AnthropicCompatRoleModels>,
    /// OpenRouter requires this variable to exist with an empty value; merely
    /// removing an inherited key can make Claude Code fall back to Anthropic.
    pub explicitly_empty_anthropic_api_key: bool,
    /// Ask Claude Code to populate `/model` from the gateway's `/v1/models`.
    pub enable_gateway_model_discovery: bool,
}

/// The registry: DeepSeek's row from Phase 1, plus Kimi's row landed in
/// #937 Phase 3.
pub const ANTHROPIC_COMPAT_PROVIDERS: &[AnthropicCompatProvider] = &[
    AnthropicCompatProvider {
        provider: ModelProvider::DeepSeek,
        display_name: "DeepSeek",
        settings_id: "deepseek",
        cli_flag: "--deepseek",
        // Bound to the vault module's own constants rather than re-typed as
        // literals: two independent copies of a credential identifier can
        // drift silently, and drift here orphans stored keys.
        vault_service: crate::provider_auth::DEEPSEEK_VAULT_SERVICE,
        vault_account: crate::provider_auth::DEEPSEEK_VAULT_ACCOUNT,
        api_key_env: "DEEPSEEK_API_KEY",
        anthropic_base_url: "https://api.deepseek.com/anthropic",
        credential_probe_url: "https://api.deepseek.com/user/balance",
        login_command: "clud auth login deepseek",
        // The 1m Flash model fills the haiku/subagent slots too, rather than
        // the auto-context `deepseek-flash` DeepSeek's guide suggests: it is
        // cheap enough to use everywhere. This is the compiled-in fallback;
        // `server_settings` serves the live name (#1192).
        subagent_wire_id: "deepseek-flash[1m]",
        role_models: None,
        explicitly_empty_anthropic_api_key: false,
        enable_gateway_model_discovery: false,
    },
    AnthropicCompatProvider {
        provider: ModelProvider::Kimi,
        display_name: "Kimi",
        settings_id: "kimi",
        cli_flag: "--kimi",
        vault_service: crate::provider_auth::KIMI_VAULT_SERVICE,
        vault_account: crate::provider_auth::KIMI_VAULT_ACCOUNT,
        api_key_env: "KIMI_API_KEY",
        anthropic_base_url: "https://api.moonshot.ai/anthropic",
        credential_probe_url: "https://api.moonshot.ai/v1/models",
        login_command: "clud auth login kimi",
        // Like DeepSeek's slots in clud, Kimi's official Claude Code profile
        // points the haiku AND subagent slots at the same main model:
        // kimi-k3[1m].
        subagent_wire_id: "kimi-k3[1m]",
        role_models: None,
        explicitly_empty_anthropic_api_key: false,
        enable_gateway_model_discovery: false,
    },
    AnthropicCompatProvider {
        provider: ModelProvider::OpenRouter,
        display_name: "OpenRouter",
        settings_id: "openrouter",
        cli_flag: "--openrouter",
        vault_service: crate::provider_auth::OPENROUTER_VAULT_SERVICE,
        vault_account: crate::provider_auth::OPENROUTER_VAULT_ACCOUNT,
        api_key_env: "OPENROUTER_API_KEY",
        anthropic_base_url: "https://openrouter.ai/api",
        credential_probe_url: "https://openrouter.ai/api/v1/key",
        login_command: "clud auth login openrouter",
        // Default all unconstrained slots to DeepSeek (#3252), matching
        // DeepSeek and Kimi, so bare `clud --openrouter` never silently
        // escalates subagents or Opus/Fable slots to Anthropic flagship models.
        subagent_wire_id: "deepseek/deepseek-v4.1-flash-1017",
        role_models: None,
        explicitly_empty_anthropic_api_key: true,
        enable_gateway_model_discovery: true,
    },
];

/// Look up the Anthropic-compat descriptor for a provider, if it has one.
/// `Claude` and `Codex` never resolve here -- Claude is native, Codex is a
/// translation bridge, not a direct Anthropic-compatible route.
pub fn descriptor_for(provider: ModelProvider) -> Option<&'static AnthropicCompatProvider> {
    ANTHROPIC_COMPAT_PROVIDERS
        .iter()
        .find(|entry| entry.provider == provider)
}

/// A resolved unified-gateway route for one Anthropic-compatible provider:
/// its base URL and the API key retrieved from the vault at launch time.
/// `codex_bridge::UnifiedGatewayConfig` holds one per keyed provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicCompatRoute {
    pub provider: ModelProvider,
    pub base_url: String,
    pub api_key: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_descriptor_resolves_to_itself_and_appears_once() {
        for (index, entry) in ANTHROPIC_COMPAT_PROVIDERS.iter().enumerate() {
            assert_eq!(descriptor_for(entry.provider), Some(entry));
            for other in &ANTHROPIC_COMPAT_PROVIDERS[index + 1..] {
                assert_ne!(
                    entry.provider, other.provider,
                    "provider appears twice in ANTHROPIC_COMPAT_PROVIDERS"
                );
            }
        }
    }

    #[test]
    fn claude_and_codex_have_no_anthropic_compat_descriptor() {
        assert_eq!(descriptor_for(ModelProvider::Claude), None);
        assert_eq!(descriptor_for(ModelProvider::Codex), None);
    }

    #[test]
    fn deepseek_vault_identifiers_are_frozen_for_credential_continuity() {
        // Changing either literal orphans every already-stored DeepSeek key
        // in the OS credential vault: the keyring::Entry path keys on
        // (service, account), and the Windows CredReadW/CredWriteW path
        // builds its TARGET as "{service}/{account}" (provider_auth.rs).
        // Do not "clean up" these strings without a migration.
        let descriptor = descriptor_for(ModelProvider::DeepSeek).unwrap();
        assert_eq!(descriptor.vault_service, "clud.deepseek");
        assert_eq!(descriptor.vault_account, "api-key-v1");
    }

    #[test]
    fn kimi_vault_identifiers_are_frozen_for_credential_continuity() {
        let descriptor = descriptor_for(ModelProvider::Kimi).unwrap();
        assert_eq!(descriptor.vault_service, "clud.kimi");
        assert_eq!(descriptor.vault_account, "api-key-v1");
    }

    #[test]
    fn openrouter_descriptor_matches_the_documented_claude_connection() {
        let descriptor = descriptor_for(ModelProvider::OpenRouter).unwrap();
        assert_eq!(descriptor.vault_service, "clud.openrouter");
        assert_eq!(descriptor.vault_account, "api-key-v1");
        assert_eq!(descriptor.anthropic_base_url, "https://openrouter.ai/api");
        assert_eq!(descriptor.login_command, "clud auth login openrouter");
        assert_ne!(
            descriptor.vault_service,
            descriptor_for(ModelProvider::DeepSeek)
                .unwrap()
                .vault_service
        );
    }

    /// Cross-provider vault isolation (#937 Phase 3 DoD): Kimi's vault
    /// service must differ from DeepSeek's even though both currently use
    /// the same account name, so a launch never reads or writes the wrong
    /// provider's credential.
    #[test]
    fn kimi_and_deepseek_vault_services_are_isolated() {
        let deepseek = descriptor_for(ModelProvider::DeepSeek).unwrap();
        let kimi = descriptor_for(ModelProvider::Kimi).unwrap();
        assert_ne!(deepseek.vault_service, kimi.vault_service);
        assert_eq!(kimi.vault_service, "clud.kimi");
    }

    #[test]
    fn kimi_and_deepseek_put_their_main_1m_model_in_every_role_slot() {
        // Both point the haiku AND subagent slots at the same 1m wire ID as
        // the main model. For DeepSeek that is clud's choice over DeepSeek's
        // documented profile, which uses the auto-context `deepseek-flash`
        // there: the 1m Flash model is cheap enough to use everywhere.
        let deepseek = descriptor_for(ModelProvider::DeepSeek).unwrap();
        let kimi = descriptor_for(ModelProvider::Kimi).unwrap();
        assert_eq!(kimi.subagent_wire_id, "kimi-k3[1m]");
        assert_eq!(deepseek.subagent_wire_id, "deepseek-flash[1m]");
        for descriptor in [deepseek, kimi] {
            assert_eq!(
                descriptor.subagent_wire_id,
                crate::provider_catalog::reviewed_default_model(descriptor.provider)
                    .unwrap()
                    .wire_id,
                "{}",
                descriptor.display_name
            );
        }
    }
}
