//! macOS half of `crate::config`: the default editor.

pub fn default_editor_command() -> Result<Vec<String>, String> {
    Ok(vec!["open".to_string(), "-t".to_string()])
}
