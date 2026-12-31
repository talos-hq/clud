use super::*;

type Pairs = &'static [(&'static str, &'static str)];

fn env(pairs: &[(&str, &str)]) -> EnvSnapshot {
    let mut snapshot = EnvSnapshot::default();
    for (name, value) in pairs {
        match *name {
            SUBSCRIPTION_PROVIDER_ENV => {
                snapshot.subscription_provider = Some(SubscriptionProvider::from_env_str(value));
            }
            PROVIDER_ENV => {
                snapshot.provider = Some(SubscriptionProvider::from_env_str(value));
            }
            ALLOW_METERED_ENV => {
                snapshot.allow_metered = Some((*value).to_string());
            }
            METERED_PROVIDER_ENV => {
                snapshot.metered_provider = Some(MeteredProvider::from_env_str(value));
            }
            other => panic!("unknown policy variable {other}"),
        }
    }
    snapshot
}

/// Allowed rows: (env, resolved provider, metered provider for the warning).
#[test]
fn allowed_configurations_resolve_subscription_first() {
    let table: &[(Pairs, ModelProvider, Option<ModelProvider>)] = &[
        (&[], ModelProvider::Claude, None),
        (
            &[(SUBSCRIPTION_PROVIDER_ENV, "codex")],
            ModelProvider::Codex,
            None,
        ),
        (
            &[(SUBSCRIPTION_PROVIDER_ENV, "native")],
            ModelProvider::Claude,
            None,
        ),
        (&[(PROVIDER_ENV, "native")], ModelProvider::Claude, None),
        (&[(PROVIDER_ENV, "codex")], ModelProvider::Codex, None),
        (
            &[
                (PROVIDER_ENV, "openrouter"),
                (ALLOW_METERED_ENV, "1"),
                (METERED_PROVIDER_ENV, "openrouter"),
            ],
            ModelProvider::OpenRouter,
            Some(ModelProvider::OpenRouter),
        ),
        (
            &[
                (PROVIDER_ENV, "deepseek"),
                (ALLOW_METERED_ENV, "1"),
                (METERED_PROVIDER_ENV, "deepseek"),
            ],
            ModelProvider::DeepSeek,
            Some(ModelProvider::DeepSeek),
        ),
        (
            &[
                (PROVIDER_ENV, "codex"),
                (ALLOW_METERED_ENV, "1"),
                (METERED_PROVIDER_ENV, "codex"),
            ],
            ModelProvider::Codex,
            Some(ModelProvider::Codex),
        ),
        // Consent without CLUD_PROVIDER: the default stays the subscription;
        // only a CLI selection of that provider takes the metered route.
        (
            &[(ALLOW_METERED_ENV, "1"), (METERED_PROVIDER_ENV, "kimi")],
            ModelProvider::Claude,
            Some(ModelProvider::Kimi),
        ),
    ];
    for (pairs, provider, metered) in table {
        let policy = resolve(&env(pairs)).unwrap_or_else(|error| panic!("{pairs:?}: {error}"));
        assert_eq!(policy.provider(), *provider, "{pairs:?}");
        assert_eq!(policy.metered, *metered, "{pairs:?}");
        assert_eq!(policy.warning().is_some(), metered.is_some(), "{pairs:?}");
    }
}

#[test]
fn unset_subscription_provider_applies_the_claude_default() {
    let policy = resolve(&EnvSnapshot::default()).expect("default resolves");
    assert!(policy.subscription_default_applied);
    assert_eq!(policy.subscription_default, ModelProvider::Claude);
    assert!(policy.warning().is_none());
}

#[test]
fn metered_warning_text_is_verbatim() {
    assert_eq!(
        metered_warning(ModelProvider::OpenRouter),
        "[clud] WARNING: METERED PROVIDER IN USE: openrouter\n\
         [clud] WARNING: this launch uses pay-per-token API billing, not your subscription.\n\
         [clud] WARNING: enabled by CLUD_ALLOW_METERED=1 and CLUD_METERED_PROVIDER=openrouter.\n\
         [clud] WARNING: unset both (and CLUD_PROVIDER) to return to your subscription."
    );
    let warning = metered_warning(ModelProvider::Kimi);
    for needle in [
        "kimi",
        "pay-per-token",
        ALLOW_METERED_ENV,
        METERED_PROVIDER_ENV,
    ] {
        assert!(warning.contains(needle), "{needle} missing from {warning}");
    }
}

/// Refused rows: (env, expected error, a substring of its message).
#[test]
fn contradictions_are_errors_with_actionable_messages() {
    let table: &[(Pairs, PolicyError, &str)] = &[
        (
            &[
                (PROVIDER_ENV, "claude"),
                (ALLOW_METERED_ENV, "1"),
                (METERED_PROVIDER_ENV, "openrouter"),
            ],
            PolicyError::AllowWithSubscriptionProvider(ModelProvider::Claude),
            "contradiction",
        ),
        (
            &[(PROVIDER_ENV, "native"), (ALLOW_METERED_ENV, "1")],
            PolicyError::AllowWithSubscriptionProvider(ModelProvider::Claude),
            "is a subscription provider",
        ),
        (
            &[(PROVIDER_ENV, "codex"), (ALLOW_METERED_ENV, "1")],
            PolicyError::AllowWithoutMeteredProvider,
            "without CLUD_METERED_PROVIDER",
        ),
        (
            &[(METERED_PROVIDER_ENV, "codex")],
            PolicyError::MeteredWithoutAllow(ModelProvider::Codex),
            "without CLUD_ALLOW_METERED=1",
        ),
        (
            &[(ALLOW_METERED_ENV, "1"), (METERED_PROVIDER_ENV, "claude")],
            PolicyError::AllowWithSubscriptionProvider(ModelProvider::Claude),
            "contradiction",
        ),
        (
            &[
                (PROVIDER_ENV, "kimi"),
                (ALLOW_METERED_ENV, "yes"),
                (METERED_PROVIDER_ENV, "kimi"),
            ],
            PolicyError::InvalidAllowValue("yes".into()),
            "only accepted value is 1",
        ),
        (
            &[(PROVIDER_ENV, "gpt")],
            PolicyError::UnknownProvider {
                var: PROVIDER_ENV,
                value: "gpt".into(),
            },
            "not a known provider",
        ),
    ];
    for (pairs, expected, needle) in table {
        let error = resolve(&env(pairs)).expect_err(&format!("{pairs:?} must be refused"));
        assert_eq!(&error, expected, "{pairs:?}");
        let message = error.to_string();
        assert!(message.contains(needle), "{pairs:?}: {message}");
    }
}

/// A Claude or Codex launch is never moved onto another provider by the
/// command line (maintainer directive on #2748).
#[test]
fn a_cli_provider_may_not_contradict_clud_provider() {
    let claude = resolve(&env(&[(PROVIDER_ENV, "claude")])).expect("claude resolves");
    assert_eq!(
        reconcile_cli(&claude, Some(ModelProvider::OpenRouter)),
        Err(PolicyError::CliContradictsEnv {
            cli: ModelProvider::OpenRouter,
            env: ModelProvider::Claude,
        })
    );
    let codex = resolve(&env(&[(PROVIDER_ENV, "codex")])).expect("codex resolves");
    assert!(reconcile_cli(&codex, Some(ModelProvider::OpenRouter)).is_err());
    assert!(reconcile_cli(&codex, Some(ModelProvider::Claude)).is_err());
    assert_eq!(reconcile_cli(&codex, Some(ModelProvider::Codex)), Ok(()));
    assert_eq!(reconcile_cli(&codex, None), Ok(()));
    let unset = resolve(&EnvSnapshot::default()).expect("default resolves");
    assert_eq!(reconcile_cli(&unset, Some(ModelProvider::Codex)), Ok(()));
}

/// #2746: an incomplete or mismatched override pair that cannot touch a
/// subscription is a leftover. It is ignored with a note, never refused, and
/// it consents to nothing.
#[test]
fn leftover_overrides_never_refuse_an_always_metered_launch() {
    let rows: &[Pairs] = &[
        &[(PROVIDER_ENV, "openrouter"), (ALLOW_METERED_ENV, "1")],
        &[
            (PROVIDER_ENV, "openrouter"),
            (METERED_PROVIDER_ENV, "openrouter"),
        ],
        &[
            (PROVIDER_ENV, "openrouter"),
            (ALLOW_METERED_ENV, "1"),
            (METERED_PROVIDER_ENV, "deepseek"),
        ],
        &[(ALLOW_METERED_ENV, "1")],
        &[(METERED_PROVIDER_ENV, "openrouter")],
        &[(METERED_PROVIDER_ENV, "kimi")],
        &[
            (PROVIDER_ENV, "deepseek"),
            (METERED_PROVIDER_ENV, "deepseek"),
        ],
        &[(PROVIDER_ENV, "kimi"), (ALLOW_METERED_ENV, "1")],
    ];
    for pairs in rows {
        let policy = resolve(&env(pairs)).unwrap_or_else(|e| panic!("{pairs:?} refused: {e}"));
        let note = policy.ignored_overrides.as_deref().expect("a note");
        assert!(note.contains("has no effect"), "{pairs:?}: {note}");
        // #2757: the note must not repeat the advice to set the overrides.
        assert!(
            !note.contains("Set CLUD_ALLOW_METERED"),
            "{pairs:?}: {note}"
        );
        assert!(
            !note.contains("metered access needs both"),
            "{pairs:?}: {note}"
        );
        assert!(policy.consented.is_empty(), "{pairs:?}");
        assert!(!policy.allows_codex_api_key(), "{pairs:?}");
    }
    // A complete pair is consent, not a leftover.
    let full = resolve(&env(&[
        (ALLOW_METERED_ENV, "1"),
        (METERED_PROVIDER_ENV, "openrouter"),
    ]))
    .expect("full pair resolves");
    assert_eq!(full.ignored_overrides, None);
}

/// #2747: `CLUD_SUBSCRIPTION_PROVIDER` naming an always-metered provider makes
/// it the default provider instead of refusing the launch.
#[test]
fn subscription_provider_may_name_an_always_metered_provider() {
    for (value, provider) in [
        ("openrouter", ModelProvider::OpenRouter),
        ("deepseek", ModelProvider::DeepSeek),
        ("kimi", ModelProvider::Kimi),
    ] {
        let policy = resolve(&env(&[(SUBSCRIPTION_PROVIDER_ENV, value)])).expect(value);
        assert_eq!(policy.subscription_default, provider);
        assert_eq!(policy.provider(), provider);
        assert!(policy.consented.is_empty());
    }
}

#[test]
fn only_the_explicit_metered_codex_route_permits_the_api_key() {
    let subscription = resolve(&env(&[(PROVIDER_ENV, "codex")])).expect("codex");
    assert!(!subscription.allows_codex_api_key());
    assert!(!resolve(&EnvSnapshot::default())
        .expect("default")
        .allows_codex_api_key());
    let metered = resolve(&env(&[
        (PROVIDER_ENV, "codex"),
        (ALLOW_METERED_ENV, "1"),
        (METERED_PROVIDER_ENV, "codex"),
    ]))
    .expect("metered codex");
    assert!(metered.allows_codex_api_key());
}

/// DD-209: the policy protects only the Claude and Codex subscriptions. No
/// resolved provider is refused, and CLUD_PROVIDER may name an inherently
/// metered provider without the overrides.
#[test]
fn inherently_metered_providers_are_never_refused() {
    let none = resolve(&EnvSnapshot::default()).expect("default");
    assert_eq!(enforce_resolved(&none, false), Ok(()));
    for provider in ["deepseek", "kimi", "openrouter"] {
        let policy = resolve(&env(&[(PROVIDER_ENV, provider)])).expect(provider);
        assert_eq!(policy.provider().as_str(), provider);
        assert_eq!(enforce_resolved(&policy, false), Ok(()));
    }
    for provider in [
        ModelProvider::DeepSeek,
        ModelProvider::Kimi,
        ModelProvider::OpenRouter,
    ] {
        assert!(process_allows_metered(provider), "{provider}");
    }
}

#[test]
fn failover_metered_consent_needs_the_environment_too() {
    let none = resolve(&EnvSnapshot::default()).expect("default");
    assert_eq!(
        enforce_resolved(&none, true),
        Err(PolicyError::FailoverMeteredWithoutConsent)
    );
}

#[test]
fn a_consent_list_serves_a_unified_session_but_not_a_single_route() {
    let list = resolve(&env(&[
        (ALLOW_METERED_ENV, "1"),
        (METERED_PROVIDER_ENV, "openrouter, deepseek"),
    ]))
    .expect("consent list");
    assert!(list.allows(ModelProvider::OpenRouter));
    assert!(list.allows(ModelProvider::DeepSeek));
    assert!(!list.allows(ModelProvider::Kimi));
    assert_eq!(list.metered, None);
    assert_eq!(list.provider(), ModelProvider::Claude);
    let pinned = resolve(&env(&[
        (PROVIDER_ENV, "openrouter"),
        (ALLOW_METERED_ENV, "1"),
        (METERED_PROVIDER_ENV, "openrouter,deepseek"),
    ]))
    .expect("an OpenRouter launch is never refused (#2746)");
    // CLUD_PROVIDER needs exactly its own consent; a wider list is a leftover.
    assert!(pinned.consented.is_empty());
    let note = pinned.ignored_overrides.expect("a note");
    assert!(
        note.contains("CLUD_METERED_PROVIDER=openrouter,deepseek"),
        "{note}"
    );
}

#[test]
fn the_codex_api_key_still_needs_consent() {
    assert!(!resolve(&EnvSnapshot::default())
        .expect("default")
        .allows_codex_api_key());
}
