//! Per-launch toast wiring shared by the subprocess and PTY runners (#1189).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::args::Args;
use crate::backend::{Backend, LaunchMode};
use crate::clud_settings::ToastSettings;
use crate::command::LaunchPlan;

use super::compositor::Fallback;
use super::statusline::{state_path, StatusStateWriter};
use super::tier::ToastTier;
use super::{Severity, Toast, ToastEvent, ToastHub, ToastLaunchCfg, ToastSink};

/// Manual-validation hook: `CLUD_TOAST_DEMO=<text>` shows a toast at launch,
/// so a tier can be checked in a real terminal without provoking a CPU
/// episode. Lives for `CLUD_TOAST_DEMO_SECS` seconds (default 20).
pub const DEMO_ENV: &str = "CLUD_TOAST_DEMO";
pub const DEMO_SECS_ENV: &str = "CLUD_TOAST_DEMO_SECS";
const DEMO_DEFAULT_SECS: u64 = 20;

/// The demo toast `env` asks for, if any.
pub fn demo_toast(env: &dyn Fn(&str) -> Option<String>, now: Instant) -> Option<ToastEvent> {
    let text = env(DEMO_ENV)?.trim().to_string();
    if text.is_empty() {
        return None;
    }
    let secs = env(DEMO_SECS_ENV)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(DEMO_DEFAULT_SECS);
    Some(ToastEvent::Show(Toast::expiring(
        "demo",
        text,
        Severity::Info,
        now,
        Duration::from_secs(secs),
    )))
}

/// Publish the demo toast from the process environment, if requested.
pub fn publish_demo_toast(sink: &ToastSink) {
    let env = |name: &str| std::env::var(name).ok();
    if let Some(event) = demo_toast(&env, Instant::now()) {
        sink.publish(event);
    }
}

/// The launch-wide state writer for toasts and bridge usage, or `None` when
/// toasts are disabled. Claude additionally exposes this file through its
/// injected `statusLine`; PTY compositors use the same in-memory writer for
/// every harness, so usage never depends on a Claude-only UI feature.
pub fn statusline_writer(plan: &LaunchPlan, cfg: ToastLaunchCfg) -> Option<Arc<StatusStateWriter>> {
    if !cfg.enabled {
        return None;
    }
    let state_dir = crate::daemon::default_state_dir().ok()?;
    Some(Arc::new(StatusStateWriter::new_with_provider(
        state_path(&state_dir, std::process::id()),
        plan.model_provider().as_str(),
    )))
}

/// What `ForegroundRuntime` needs to compose the `statusLine` setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatuslineInjection {
    pub exe: PathBuf,
    pub session_pid: u32,
    pub state_dir: PathBuf,
}

/// Derive the injection from the writer's `<state_dir>/toasts/<pid>.json`.
pub fn injection_for(writer: &StatusStateWriter) -> Option<StatuslineInjection> {
    injection_for_exe(writer, std::env::current_exe().ok()?)
}

fn injection_for_exe(writer: &StatusStateWriter, exe: PathBuf) -> Option<StatuslineInjection> {
    let path = writer.path();
    let state_dir = path.parent()?.parent()?.to_path_buf();
    let session_pid = path.file_stem()?.to_str()?.parse().ok()?;
    Some(StatuslineInjection {
        exe,
        session_pid,
        state_dir,
    })
}

/// Resolve `[foreground.toasts]` independently of `[foreground.cpu_banner]`
/// (#3395): `--no-cpu-banner` and `cpu_banner.enabled = false` only silence the
/// CPU watcher, leaving bridge and watchdog toasts controlled by
/// `[foreground.toasts]` and non-foreground launch flags.
pub fn resolve_toast_launch_cfg(
    args: &Args,
    plan: &LaunchPlan,
    settings: ToastSettings,
) -> ToastLaunchCfg {
    if args.dry_run || args.detach || args.detachable || plan.repeat_schedule.is_some() {
        return ToastLaunchCfg::disabled();
    }
    ToastLaunchCfg {
        enabled: settings.enabled,
        claude_statusline: settings.enabled && settings.claude_statusline,
    }
}

/// Inputs to the canonical toast surface resolver shared by PTY and subprocess
/// runners (#3395).
#[derive(Debug, Clone)]
pub struct SurfaceInputs<'a> {
    pub harness: Backend,
    pub launch_mode: LaunchMode,
    pub toast_cfg: ToastLaunchCfg,
    pub detected_tier: ToastTier,
    pub sixel_header: bool,
    pub alt_screen: bool,
    pub statusline_injected: bool,
    pub has_loop_console: bool,
    pub headless: bool,
    pub interactive_tty: bool,
    pub hub: Option<&'a Arc<ToastHub>>,
    pub status_writer: Option<&'a Arc<StatusStateWriter>>,
}

/// Resolved toast surfaces and sinks for a launch or PTY iteration (#3395).
#[derive(Debug, Clone)]
pub struct LaunchToastSurfaces {
    pub compositor_tier: ToastTier,
    pub fallback: Fallback,
    pub banner_sink: ToastSink,
    pub notice_sink: ToastSink,
}

/// Canonical single source of truth deriving `compositor_tier`, `fallback`,
/// `banner_sink`, and `notice_sink` together (#3395).
///
/// Invariant: `!notice_sink.is_discard()` iff the active renderer for this
/// launch/iteration can actually display a toast (never silently dropping
/// bridge or watchdog alerts).
pub fn resolve_toast_surfaces(inputs: &SurfaceInputs<'_>) -> LaunchToastSurfaces {
    if !inputs.toast_cfg.enabled {
        return LaunchToastSurfaces {
            compositor_tier: ToastTier::Off,
            fallback: Fallback::None,
            banner_sink: ToastSink::Discard,
            notice_sink: ToastSink::Discard,
        };
    }
    match inputs.launch_mode {
        LaunchMode::Pty => {
            let compositor_tier = match inputs.detected_tier {
                ToastTier::Off => ToastTier::Off,
                _ if inputs.sixel_header => ToastTier::Fallback,
                other => other,
            };
            let fallback = fallback_for_harness(
                inputs.harness,
                inputs
                    .status_writer
                    .filter(|_| inputs.toast_cfg.claude_statusline && inputs.statusline_injected),
            );
            let banner_sink = inputs.hub.cloned().map(ToastSink::Hub).unwrap_or_default();
            let can_render = match compositor_tier {
                ToastTier::Off => false,
                ToastTier::Kitty => true,
                ToastTier::TextCells => inputs.alt_screen || !matches!(fallback, Fallback::None),
                ToastTier::Fallback => !matches!(fallback, Fallback::None),
            };
            let notice_sink = if can_render {
                banner_sink.clone()
            } else {
                ToastSink::Discard
            };
            LaunchToastSurfaces {
                compositor_tier,
                fallback,
                banner_sink,
                notice_sink,
            }
        }
        LaunchMode::Subprocess => {
            let statusline_live = inputs.harness == Backend::Claude
                && inputs.toast_cfg.claude_statusline
                && inputs.statusline_injected
                && !inputs.headless
                && !inputs.has_loop_console
                && inputs.interactive_tty;
            let fallback = if statusline_live {
                inputs
                    .status_writer
                    .cloned()
                    .map(Fallback::StatusFile)
                    .unwrap_or(Fallback::None)
            } else {
                Fallback::None
            };
            let banner_sink = if statusline_live {
                inputs
                    .status_writer
                    .cloned()
                    .map(ToastSink::StatusFile)
                    .unwrap_or_default()
            } else {
                ToastSink::Discard
            };
            let notice_sink = banner_sink.clone();
            LaunchToastSurfaces {
                compositor_tier: ToastTier::Off,
                fallback,
                banner_sink,
                notice_sink,
            }
        }
    }
}

fn fallback_for_harness(harness: Backend, writer: Option<&Arc<StatusStateWriter>>) -> Fallback {
    match (harness, writer) {
        (Backend::Claude, Some(writer)) => Fallback::StatusFile(Arc::clone(writer)),
        (Backend::Claude, None) => Fallback::None,
        _ => Fallback::Title,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_demo_toast_is_opt_in_and_expires() {
        let now = Instant::now();
        let none = |_: &str| None;
        assert!(demo_toast(&none, now).is_none());
        let blank = |name: &str| (name == DEMO_ENV).then(|| "   ".to_string());
        assert!(demo_toast(&blank, now).is_none());
        let set = |name: &str| match name {
            DEMO_ENV => Some("hello kitty".to_string()),
            DEMO_SECS_ENV => Some("5".to_string()),
            _ => None,
        };
        let Some(ToastEvent::Show(toast)) = demo_toast(&set, now) else {
            panic!("expected a demo toast");
        };
        assert_eq!(toast.text(), "hello kitty");
        assert_eq!(toast.expires_at, Some(now + Duration::from_secs(5)));
        let bad_secs = |name: &str| match name {
            DEMO_ENV => Some("x".to_string()),
            DEMO_SECS_ENV => Some("soon".to_string()),
            _ => None,
        };
        let Some(ToastEvent::Show(toast)) = demo_toast(&bad_secs, now) else {
            panic!("expected a demo toast");
        };
        assert_eq!(
            toast.expires_at,
            Some(now + Duration::from_secs(DEMO_DEFAULT_SECS))
        );
    }

    #[test]
    fn the_injection_is_derived_from_the_state_file_path() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let writer = StatusStateWriter::new(state_path(dir.path(), 4321));
        let injection = injection_for_exe(&writer, PathBuf::from("/bin/clud")).unwrap();
        assert_eq!(injection.session_pid, 4321);
        assert_eq!(injection.state_dir, dir.path());
        assert_eq!(injection.exe, PathBuf::from("/bin/clud"));
    }

    #[test]
    fn a_failed_injection_drops_the_status_file_fallback() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let writer = Arc::new(StatusStateWriter::new(state_path(dir.path(), 1)));
        let hub = ToastHub::new();
        let enabled = ToastLaunchCfg {
            enabled: true,
            claude_statusline: true,
        };
        let injected = resolve_toast_surfaces(&SurfaceInputs {
            harness: Backend::Claude,
            launch_mode: LaunchMode::Pty,
            toast_cfg: enabled,
            detected_tier: ToastTier::Fallback,
            sixel_header: false,
            alt_screen: false,
            statusline_injected: true,
            has_loop_console: false,
            headless: false,
            interactive_tty: true,
            hub: Some(&hub),
            status_writer: Some(&writer),
        });
        let failed = resolve_toast_surfaces(&SurfaceInputs {
            harness: Backend::Claude,
            launch_mode: LaunchMode::Pty,
            toast_cfg: enabled,
            detected_tier: ToastTier::Fallback,
            sixel_header: false,
            alt_screen: false,
            statusline_injected: false,
            has_loop_console: false,
            headless: false,
            interactive_tty: true,
            hub: Some(&hub),
            status_writer: Some(&writer),
        });
        assert!(matches!(injected.fallback, Fallback::StatusFile(_)));
        assert!(!injected.notice_sink.is_discard());
        assert!(matches!(failed.fallback, Fallback::None));
        assert!(failed.notice_sink.is_discard());
    }

    #[test]
    fn claude_falls_back_to_its_status_line_and_codex_to_the_title() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let writer = Arc::new(StatusStateWriter::new(state_path(dir.path(), 1)));
        assert!(matches!(
            fallback_for_harness(Backend::Claude, Some(&writer)),
            Fallback::StatusFile(_)
        ));
        assert!(matches!(
            fallback_for_harness(Backend::Claude, None),
            Fallback::None
        ));
        assert!(matches!(
            fallback_for_harness(Backend::Codex, None),
            Fallback::Title
        ));
        assert!(matches!(
            fallback_for_harness(Backend::Antigravity, None),
            Fallback::Title
        ));
    }

    #[test]
    fn the_hidden_statusline_subcommand_parses_instead_of_passing_through() {
        let raw: Vec<String> = [
            "clud",
            "statusline",
            "--session-pid",
            "77",
            "--state-dir",
            "/tmp/state",
            "--chain-b64",
            "ZWNobyBoaQ",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let args = crate::args::Args::parse_from_raw(raw);
        match args.command {
            Some(crate::args::Command::Statusline(options)) => {
                let crate::args::StatuslineArgs {
                    session_pid,
                    state_dir,
                    chain_b64,
                } = *options;
                assert_eq!(session_pid, 77);
                assert_eq!(state_dir, PathBuf::from("/tmp/state"));
                assert_eq!(chain_b64.as_deref(), Some("ZWNobyBoaQ"));
            }
            other => panic!("expected Statusline, got {other:?}"),
        }
        assert!(
            args.passthrough.is_empty(),
            "no statusline flag may leak to the backend"
        );
    }

    #[test]
    fn sixel_header_and_main_screen_textcells_without_fallback_discard_notices_3395() {
        let hub = ToastHub::new();
        let enabled = ToastLaunchCfg {
            enabled: true,
            claude_statusline: true,
        };
        // Sixel header downgrades Kitty -> Fallback; with Claude + no injected
        // statusline (Fallback::None), notice_sink MUST be Discard.
        let sixel = resolve_toast_surfaces(&SurfaceInputs {
            harness: Backend::Claude,
            launch_mode: LaunchMode::Pty,
            toast_cfg: enabled,
            detected_tier: ToastTier::Kitty,
            sixel_header: true,
            alt_screen: false,
            statusline_injected: false,
            has_loop_console: false,
            headless: false,
            interactive_tty: true,
            hub: Some(&hub),
            status_writer: None,
        });
        assert_eq!(sixel.compositor_tier, ToastTier::Fallback);
        assert!(matches!(sixel.fallback, Fallback::None));
        assert!(sixel.notice_sink.is_discard());

        // TextCells on a main-screen TUI with Fallback::None also cannot render.
        let main_screen_cells = resolve_toast_surfaces(&SurfaceInputs {
            harness: Backend::Claude,
            launch_mode: LaunchMode::Pty,
            toast_cfg: enabled,
            detected_tier: ToastTier::TextCells,
            sixel_header: false,
            alt_screen: false,
            statusline_injected: false,
            has_loop_console: false,
            headless: false,
            interactive_tty: true,
            hub: Some(&hub),
            status_writer: None,
        });
        assert_eq!(main_screen_cells.compositor_tier, ToastTier::TextCells);
        assert!(main_screen_cells.notice_sink.is_discard());
    }

    #[test]
    fn no_cpu_banner_keeps_toasts_enabled_when_toast_settings_enabled_3395() {
        let args = Args::parse_from_raw(vec!["clud".to_string(), "--no-cpu-banner".to_string()]);
        let plan = crate::command::build_launch_plan(&args, Backend::Claude, "claude");
        let cfg = resolve_toast_launch_cfg(
            &args,
            &plan,
            ToastSettings {
                enabled: true,
                claude_statusline: true,
            },
        );
        assert!(cfg.enabled);
        assert!(cfg.claude_statusline);

        let dry_args = Args::parse_from_raw(vec!["clud".to_string(), "--dry-run".to_string()]);
        let dry_plan = crate::command::build_launch_plan(&dry_args, Backend::Claude, "claude");
        let dry_cfg = resolve_toast_launch_cfg(&dry_args, &dry_plan, ToastSettings::default());
        assert!(!dry_cfg.enabled);
    }

    fn assert_pty_surface_matches_compositor(
        inputs: &SurfaceInputs<'_>,
        now: Instant,
        hub: &Arc<ToastHub>,
    ) {
        let surfaces = resolve_toast_surfaces(inputs);
        let mut compositor =
            super::super::compositor::Compositor::new(super::super::compositor::ToastPumpOptions {
                hub: Arc::clone(hub),
                tier: surfaces.compositor_tier,
                fallback: surfaces.fallback.clone(),
                usage: None,
                rows: 24,
                cols: 80,
                image_id: 1,
                process_gear: false,
                resting_title: None,
            });
        if inputs.alt_screen {
            let _ = compositor.on_child(b"\x1b[?1049h", now);
        }
        hub.publish(ToastEvent::Show(Toast::expiring(
            "probe",
            "probe",
            Severity::Warn,
            now,
            Duration::from_secs(10),
        )));
        let _ = compositor.on_tick(now);
        let expected_live = inputs.hub.is_some() && compositor.active_target_is_visible();
        assert_eq!(
            !surfaces.notice_sink.is_discard(),
            expected_live,
            "PTY mismatch for {inputs:?}"
        );
    }

    #[test]
    fn resolve_toast_surfaces_pty_matrix_matches_compositor_3395() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let writer = Arc::new(StatusStateWriter::new(state_path(dir.path(), 99)));
        let now = Instant::now();
        let harnesses = [
            Backend::Claude,
            Backend::Codex,
            Backend::DeepSeek,
            Backend::OpenCode,
            Backend::Antigravity,
            Backend::Crush,
        ];
        let tiers = [
            ToastTier::Off,
            ToastTier::Fallback,
            ToastTier::TextCells,
            ToastTier::Kitty,
        ];
        let cfgs = [
            ToastLaunchCfg::disabled(),
            ToastLaunchCfg {
                enabled: true,
                claude_statusline: false,
            },
            ToastLaunchCfg {
                enabled: true,
                claude_statusline: true,
            },
        ];

        for harness in harnesses {
            for toast_cfg in cfgs {
                for detected_tier in tiers {
                    for bits in 0u8..8 {
                        let hub = ToastHub::new();
                        let inputs = SurfaceInputs {
                            harness,
                            launch_mode: LaunchMode::Pty,
                            toast_cfg,
                            detected_tier,
                            sixel_header: (bits & 1) != 0,
                            alt_screen: (bits & 2) != 0,
                            statusline_injected: (bits & 4) != 0,
                            has_loop_console: false,
                            headless: false,
                            interactive_tty: true,
                            hub: Some(&hub),
                            status_writer: toast_cfg.enabled.then_some(&writer),
                        };
                        assert_pty_surface_matches_compositor(&inputs, now, &hub);
                    }
                }
            }
        }

        // Missing hub or status_writer degrades cleanly to Discard when enabled.
        let hub = ToastHub::new();
        let enabled = ToastLaunchCfg {
            enabled: true,
            claude_statusline: true,
        };
        let no_hub = SurfaceInputs {
            harness: Backend::Claude,
            launch_mode: LaunchMode::Pty,
            toast_cfg: enabled,
            detected_tier: ToastTier::Kitty,
            sixel_header: false,
            alt_screen: false,
            statusline_injected: true,
            has_loop_console: false,
            headless: false,
            interactive_tty: true,
            hub: None,
            status_writer: Some(&writer),
        };
        assert!(resolve_toast_surfaces(&no_hub).notice_sink.is_discard());
        let no_writer = SurfaceInputs {
            hub: Some(&hub),
            detected_tier: ToastTier::Fallback,
            status_writer: None,
            ..no_hub
        };
        assert_pty_surface_matches_compositor(&no_writer, now, &hub);
    }

    #[test]
    fn resolve_toast_surfaces_subprocess_matrix_3395() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let writer = Arc::new(StatusStateWriter::new(state_path(dir.path(), 100)));
        let harnesses = [
            Backend::Claude,
            Backend::Codex,
            Backend::DeepSeek,
            Backend::OpenCode,
            Backend::Antigravity,
            Backend::Crush,
        ];
        let cfgs = [
            ToastLaunchCfg::disabled(),
            ToastLaunchCfg {
                enabled: true,
                claude_statusline: false,
            },
            ToastLaunchCfg {
                enabled: true,
                claude_statusline: true,
            },
        ];

        for harness in harnesses {
            for toast_cfg in cfgs {
                for bits in 0u8..32 {
                    let statusline_injected = (bits & 1) != 0;
                    let has_loop_console = (bits & 2) != 0;
                    let headless = (bits & 4) != 0;
                    let interactive_tty = (bits & 8) != 0;
                    let has_writer = (bits & 16) != 0;
                    let inputs = SurfaceInputs {
                        harness,
                        launch_mode: LaunchMode::Subprocess,
                        toast_cfg,
                        detected_tier: ToastTier::Off,
                        sixel_header: false,
                        alt_screen: false,
                        statusline_injected,
                        has_loop_console,
                        headless,
                        interactive_tty,
                        hub: None,
                        status_writer: has_writer.then_some(&writer),
                    };
                    let surfaces = resolve_toast_surfaces(&inputs);
                    let expected_live = toast_cfg.enabled
                        && toast_cfg.claude_statusline
                        && statusline_injected
                        && harness == Backend::Claude
                        && !headless
                        && !has_loop_console
                        && interactive_tty
                        && has_writer;
                    assert_eq!(
                        !surfaces.notice_sink.is_discard(),
                        expected_live,
                        "{inputs:?}"
                    );
                    assert_eq!(
                        !surfaces.banner_sink.is_discard(),
                        expected_live,
                        "{inputs:?}"
                    );
                    assert_eq!(surfaces.compositor_tier, ToastTier::Off);
                }
            }
        }
    }
}
