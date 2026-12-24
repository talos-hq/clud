//! Linux half of `crate::config`: the default editor.

pub fn default_editor_command() -> Result<Vec<String>, String> {
    for candidate in ["xdg-open", "nano", "vi"] {
        if which::which(candidate).is_ok() {
            return Ok(vec![candidate.to_string()]);
        }
    }
    Err("no editor found; set EDITOR or pass --editor <cmd>".to_string())
}
