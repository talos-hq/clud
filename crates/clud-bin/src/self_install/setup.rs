//! Provider setup (#2219, from #2223): pick OpenRouter, Claude or Codex,
//! store an OpenRouter key and model, and persist the provider with the
//! native harness. `clud setup` ([`crate::setup_command`]) is its entry
//! point; the native installer reaches it through
//! [`crate::setup_command::run_provider_step_interactive`].

use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use crate::args::DeepseekAuthSubcommand;
use crate::backend::{HarnessSelection, ModelProvider};
use crate::selector::{self, Key, Note, Row, Selector, Step, Style, Theme, View};

/// The default OpenRouter model: DeepSeek V4.1 Flash, pinned to its 1214 checkpoint.
pub(crate) const DEEPSEEK: &str = "deepseek/deepseek-v4.1-flash-1214";
const GLM: &str = "z-ai/glm-5.3-flash";

/// The providers setup offers, in menu order. A [`ModelProvider`] missing
/// here must be listed in [`NOT_OFFERED`]; a unit test enforces it.
pub const OFFERED: [ModelProvider; 3] = [
    ModelProvider::OpenRouter,
    ModelProvider::Claude,
    ModelProvider::Codex,
];

/// Providers deliberately left out of setup: they stay reachable through
/// their launch flags and `clud auth login`.
pub const NOT_OFFERED: &[ModelProvider] = &[ModelProvider::DeepSeek, ModelProvider::Kimi];

/// Target selectable in `clud setup`.
///
/// OpenRouter, Claude, and Codex configure a [`ModelProvider`] with its native
/// harness; Antigravity configures Google's native `agy` harness directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupTarget {
    Provider(ModelProvider),
    Antigravity,
    /// A saved Crush default. Crush brings its own providers, so setup has
    /// nothing to configure; it is never offered, only recognised as saved.
    Crush,
}

impl SetupTarget {
    pub const OFFERED: [Self; 4] = [
        Self::Provider(ModelProvider::OpenRouter),
        Self::Provider(ModelProvider::Claude),
        Self::Provider(ModelProvider::Codex),
        Self::Antigravity,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider(provider) => provider.as_str(),
            Self::Antigravity => "antigravity",
            Self::Crush => "crush",
        }
    }

    pub fn from_cli_str(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("antigravity") || value.eq_ignore_ascii_case("agy") {
            return Some(Self::Antigravity);
        }
        ModelProvider::from_settings_str(value)
            .filter(|provider| OFFERED.contains(provider))
            .map(Self::Provider)
    }

    pub fn is_offered(self) -> bool {
        match self {
            Self::Provider(provider) => OFFERED.contains(&provider),
            Self::Antigravity => true,
            Self::Crush => false,
        }
    }
}

const SETUP_LABELS: &[&str] = &["OpenRouter", "Claude", "Codex", "Antigravity (agy)"];

struct Choice {
    title: &'static str,
    labels: &'static [&'static str],
    selected: usize,
}

impl Selector for Choice {
    type Outcome = Option<usize>;

    fn view(&self, _: Duration) -> View {
        let style = Style::detect();
        View {
            title: self.title.into(),
            gap: true,
            rows: self
                .labels
                .iter()
                .enumerate()
                .map(|(index, label)| Row {
                    current: self.selected == index,
                    marker: String::new(),
                    label: (*label).into(),
                    note: Note::None,
                })
                .collect(),
            footer: vec![super::picker::hint(style)],
            theme: Theme::Prompt(style),
            ..View::default()
        }
    }

    fn on_key(&mut self, key: Key) -> Step<Self::Outcome> {
        match key {
            Key::Up => {
                self.selected = self.selected.saturating_sub(1);
                Step::Redraw
            }
            Key::Down => {
                self.selected = (self.selected + 1).min(self.labels.len() - 1);
                Step::Redraw
            }
            Key::Enter => Step::Done(Some(self.selected)),
            Key::Escape => Step::Done(None),
            Key::Space | Key::Char(_) => Step::Stay,
        }
    }
}

fn choose(title: &'static str, labels: &'static [&'static str]) -> Result<usize, i32> {
    selector::run(
        &mut io::stderr(),
        &mut Choice {
            title,
            labels,
            selected: 0,
        },
    )
    .map_err(|error| {
        if error.kind() == io::ErrorKind::Interrupted {
            130
        } else {
            eprintln!("clud setup: {error}");
            1
        }
    })?
    .ok_or(130)
}

/// Interactive setup target menu; the terminal must be a TTY.
pub fn choose_target() -> Result<SetupTarget, i32> {
    Ok(SetupTarget::OFFERED[choose("Setup for:", SETUP_LABELS)?])
}

fn other_model() -> Result<String, i32> {
    eprint!("OpenRouter model ID: ");
    io::stderr().flush().map_err(|_| 1)?;
    let mut model = String::new();
    if io::stdin().read_line(&mut model).map_err(|_| 1)? == 0 {
        return Err(130);
    }
    let model = model.trim();
    if model.is_empty() || model.chars().any(char::is_control) {
        eprintln!("clud setup: model ID cannot be empty or contain control characters");
        return Err(1);
    }
    Ok(model.to_owned())
}

/// Interactive OpenRouter model choice, saved as the OpenRouter default.
pub fn choose_openrouter_model() -> Result<String, i32> {
    let model = match choose("Select a model:", &[DEEPSEEK, GLM, "Other:"])? {
        0 => DEEPSEEK.to_owned(),
        1 => GLM.to_owned(),
        _ => other_model()?,
    };
    crate::clud_settings::save_openrouter_model(model.clone()).map_err(|error| {
        eprintln!("clud setup: could not save OpenRouter model: {error}");
        1
    })?;
    Ok(model)
}

/// Run the masked `clud auth login openrouter` prompt (existing store).
pub fn login_openrouter() -> Result<(), i32> {
    let descriptor = crate::provider_registry::descriptor_for(ModelProvider::OpenRouter)
        .expect("OpenRouter descriptor");
    match crate::provider_auth::run_for(descriptor, &DeepseekAuthSubcommand::Login) {
        0 => Ok(()),
        code => Err(code),
    }
}

/// Persist `target` as the default launch target.
pub fn save_target(home: &Path, target: SetupTarget) -> Result<(), String> {
    match target {
        SetupTarget::Provider(provider) => save_provider(home, provider),
        SetupTarget::Antigravity => crate::clud_settings::save_settings_patch_at(
            home,
            crate::clud_settings::GlobalSettingsPatch {
                harness: Some(HarnessSelection::Antigravity),
                ..crate::clud_settings::GlobalSettingsPatch::default()
            },
        )
        .map_err(|error| error.to_string()),
        SetupTarget::Crush => crate::clud_settings::save_settings_patch_at(
            home,
            crate::clud_settings::GlobalSettingsPatch {
                harness: Some(HarnessSelection::Crush),
                ..crate::clud_settings::GlobalSettingsPatch::default()
            },
        )
        .map_err(|error| error.to_string()),
    }
}

/// Persist `provider` as the default with the native harness.
pub fn save_provider(home: &Path, provider: ModelProvider) -> Result<(), String> {
    crate::clud_settings::save_settings_patch_at(
        home,
        crate::clud_settings::GlobalSettingsPatch {
            model_provider: Some(provider),
            harness: Some(HarnessSelection::Default),
            provider_profiles: vec![crate::clud_settings::ProviderProfilePatch {
                provider: Some(provider),
                harness: Some(HarnessSelection::Default),
                ..crate::clud_settings::ProviderProfilePatch::default()
            }],
            ..crate::clud_settings::GlobalSettingsPatch::default()
        },
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_model_provider_is_offered_or_explicitly_excluded() {
        for &provider in ModelProvider::ALL {
            let offered = OFFERED.contains(&provider);
            let excluded = NOT_OFFERED.contains(&provider);
            assert!(
                offered ^ excluded,
                "{provider:?} must be in exactly one of OFFERED / NOT_OFFERED"
            );
        }
        assert_eq!(SetupTarget::OFFERED.len(), SETUP_LABELS.len());
    }

    #[test]
    fn save_provider_round_trips_for_every_offered_provider() {
        for provider in OFFERED {
            let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
            save_provider(home.path(), provider).unwrap();
            let prefs =
                crate::clud_settings::load_global_launch_preferences_at(home.path()).unwrap();
            assert_eq!(prefs.model_provider, Some(provider));
            assert_eq!(prefs.harness, Some(HarnessSelection::Default));
        }
    }

    #[test]
    fn save_target_round_trips_antigravity() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        save_target(home.path(), SetupTarget::Antigravity).unwrap();
        let prefs = crate::clud_settings::load_global_launch_preferences_at(home.path()).unwrap();
        assert_eq!(prefs.harness, Some(HarnessSelection::Antigravity));
        assert_eq!(
            SetupTarget::from_cli_str("antigravity"),
            Some(SetupTarget::Antigravity)
        );
        assert_eq!(
            SetupTarget::from_cli_str("agy"),
            Some(SetupTarget::Antigravity)
        );
        assert_eq!(
            SetupTarget::from_cli_str("AGY"),
            Some(SetupTarget::Antigravity)
        );
    }

    #[test]
    fn choices_default_to_first_and_support_cancel() {
        for (title, labels) in [
            ("Setup for:", SETUP_LABELS),
            ("Select a model:", &[DEEPSEEK, GLM, "Other:"][..]),
        ] {
            let mut choice = Choice {
                title,
                labels,
                selected: 0,
            };
            assert_eq!(choice.on_key(Key::Enter), Step::Done(Some(0)));
            assert_eq!(choice.on_key(Key::Down), Step::Redraw);
            assert_eq!(choice.on_key(Key::Enter), Step::Done(Some(1)));
            assert_eq!(choice.on_key(Key::Escape), Step::Done(None));
            let view = choice.view(Duration::ZERO);
            assert!(view.rows[1].current && !view.rows[0].current);
            assert!(matches!(view.theme, crate::selector::Theme::Prompt(_)));
        }
    }
}
