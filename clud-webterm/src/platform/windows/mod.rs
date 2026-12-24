//! Windows implementation of `clud-webterm` platform helpers.

pub(crate) fn default_shell_argv() -> Vec<String> {
    vec!["cmd.exe".to_string()]
}
