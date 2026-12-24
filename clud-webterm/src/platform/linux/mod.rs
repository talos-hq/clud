//! Linux implementation of `clud-webterm` platform helpers.

pub(crate) fn default_shell_argv() -> Vec<String> {
    vec![std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string())]
}
