//! Native approval: no stdin, environment, hook metadata, or reusable token.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kernal_api::gfx::{
    self, App, Event, Frame, Key, Placement, TextRole, TextStyle, Theme, ThemeMode, WindowOptions,
};

use super::{Failure, Preview, APPROVAL_LIFETIME};

pub(super) fn approve(preview: &Preview) -> Result<(), Failure> {
    approve_with(
        preview,
        crate::platform::secret_prompt::graphics_available(),
        |options, app| gfx::run(options, app).map_err(|_| Failure::Unavailable),
    )
}

fn approve_with(
    preview: &Preview,
    graphics_available: bool,
    run_window: impl FnOnce(WindowOptions, ApprovalApp) -> Result<(), Failure>,
) -> Result<(), Failure> {
    if crate::secret_prompt::real_ui_disabled() || !graphics_available {
        return Err(Failure::Unavailable);
    }
    let accepted = Arc::new(AtomicBool::new(false));
    let options = WindowOptions::new("clud settings approval")
        .size(680.0, 520.0)
        .placement(Placement::Centered)
        .theme(Theme::with_mode(ThemeMode::FollowSystem));
    let app = ApprovalApp {
        preview: preview.clone(),
        accepted: Arc::clone(&accepted),
        first_frame: true,
        focus_approve: false,
    };
    run_window(options, app)?;
    if accepted.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err(Failure::Cancelled)
    }
}

struct ApprovalApp {
    preview: Preview,
    accepted: Arc<AtomicBool>,
    first_frame: bool,
    /// Keyboard focus starts on Cancel so an accidental Enter never approves.
    /// Tab toggles focus between Cancel and Approve; Enter activates the
    /// focused action; Escape always cancels.
    focus_approve: bool,
}

impl App for ApprovalApp {
    fn frame(&mut self, frame: &mut Frame<'_>) {
        if self.first_frame {
            self.first_frame = false;
            frame.request_focus();
        }
        if self.preview.created.elapsed() > APPROVAL_LIFETIME {
            frame.close();
            return;
        }
        for event in frame.events() {
            if let Event::Key {
                key, pressed: true, ..
            } = event
            {
                match key {
                    Key::Escape => {
                        frame.close();
                        return;
                    }
                    Key::Tab => {
                        self.focus_approve = !self.focus_approve;
                    }
                    Key::Enter => {
                        self.accepted.store(self.focus_approve, Ordering::Release);
                        frame.close();
                        return;
                    }
                    _ => {}
                }
            }
        }
        if let Some(decision) = draw(frame, &self.preview) {
            self.accepted.store(decision, Ordering::Release);
            frame.close();
            return;
        }
        frame.request_repaint_after(Duration::from_secs(1));
    }
}

fn draw(frame: &mut Frame<'_>, preview: &Preview) -> Option<bool> {
    frame.heading(if preview.roots {
        "Approve deletion roots change"
    } else {
        "Approve settings change"
    });
    frame.label(&format!("File: {}", preview.target.display()));
    frame.label(&format!("Reason: {}", preview.reason));
    if preview.roots {
        frame.styled_label(
            "This changes where safe-rm can delete. Review every path and reason.",
            TextStyle {
                role: TextRole::Warning,
                strong: true,
                ..TextStyle::default()
            },
        );
    }
    frame.space(6.0);
    let decision = frame.horizontal(|frame| {
        let cancel = frame.secondary_button("Cancel");
        let accept = frame.primary_button(if preview.roots {
            "Approve deletion roots"
        } else {
            "Approve change"
        });
        if cancel {
            Some(false)
        } else if accept {
            Some(true)
        } else {
            None
        }
    });
    frame.separator();
    let scroll_height = frame.available_height().max(120.0);
    frame.scroll(scroll_height, |frame| draw_changes(frame, preview));
    decision
}

fn draw_changes(frame: &mut Frame<'_>, preview: &Preview) {
    for change in &preview.changes {
        frame.styled_label(
            &change.pointer,
            TextStyle {
                strong: true,
                ..TextStyle::default()
            },
        );
        frame.label("Before");
        let before = change.before.as_ref().map_or_else(
            || "<missing>".into(),
            |value| serde_json::to_string_pretty(value).unwrap_or_default(),
        );
        frame.code_box(&before);
        frame.label("After");
        let after = change.after.as_ref().map_or_else(
            || "<missing>".into(),
            |value| serde_json::to_string_pretty(value).unwrap_or_default(),
        );
        frame.code_box(&after);
        frame.separator();
    }
}

#[cfg(test)]
mod tests {
    use super::super::Change;
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::Instant;

    #[test]
    fn settings_approval_renders_offscreen_via_kernal_api_gfx() {
        let preview = Preview {
            target: PathBuf::from("/tmp/settings.json"),
            reason: "User requested it".into(),
            changes: vec![Change {
                pointer: "/web_term/enabled".into(),
                before: Some(json!(true)),
                after: Some(json!(false)),
            }],
            roots: false,
            created: Instant::now(),
        };
        let accepted = Arc::new(AtomicBool::new(false));
        let mut app = ApprovalApp {
            preview,
            accepted: Arc::clone(&accepted),
            first_frame: true,
            focus_approve: false,
        };
        let options = WindowOptions::new("clud settings approval").size(680.0, 520.0);
        let image = gfx::snapshot(&options, &mut app).expect("offscreen settings approval render");
        assert_eq!(image.width(), 680);
        assert_eq!(image.height(), 520);
        assert!(!accepted.load(Ordering::Acquire));
    }

    #[test]
    fn approve_short_circuits_when_real_ui_disabled_3545() {
        assert!(crate::secret_prompt::real_ui_disabled());
        let preview = Preview {
            target: PathBuf::from("/tmp/settings.json"),
            reason: "User requested it".into(),
            changes: vec![Change {
                pointer: "/web_term/enabled".into(),
                before: Some(json!(true)),
                after: Some(json!(false)),
            }],
            roots: false,
            created: Instant::now(),
        };
        let mut ran = false;
        let result = approve_with(&preview, true, |_options, _app| {
            ran = true;
            Ok(())
        });
        assert!(
            matches!(result, Err(Failure::Unavailable)),
            "approve must fail closed as Unavailable when real_ui_disabled() is true, got {result:?}"
        );
        assert!(
            !ran,
            "approve must never invoke gfx::run or frame.request_focus() when real_ui_disabled() is true"
        );
        assert!(matches!(approve(&preview), Err(Failure::Unavailable)));
    }
}
