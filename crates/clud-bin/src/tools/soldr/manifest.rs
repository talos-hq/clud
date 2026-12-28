//! Pure argv manifest for `soldr` (#3554).

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::tools::{ToolInvocation, ToolManifest};

pub const DEFAULT_SOLDR_DEADLINE: Duration = Duration::from_secs(60);

/// Typed `soldr` operations used across `clud`.
#[derive(Clone, Copy, Debug)]
pub enum SoldrRequest {
    Version,
    LintRustHostOnly { has_lint_table: bool },
    CargoNextestWorkspace,
    CargoTestWorkspaceQuiet,
}

#[derive(Clone, Debug)]
pub struct SoldrManifest {
    cwd: Option<PathBuf>,
}

impl SoldrManifest {
    pub fn ambient() -> Self {
        Self { cwd: None }
    }

    pub fn in_dir(cwd: &Path) -> Self {
        Self {
            cwd: Some(cwd.to_path_buf()),
        }
    }
}

impl ToolManifest for SoldrManifest {
    type Request<'a> = SoldrRequest;

    fn render(&self, request: Self::Request<'_>) -> ToolInvocation {
        let mut inv = ToolInvocation::new("soldr");
        if let Some(dir) = &self.cwd {
            inv = inv.cwd(dir);
        }
        match request {
            SoldrRequest::Version => inv.push_arg("--version"),
            SoldrRequest::LintRustHostOnly { has_lint_table } => {
                inv = inv.push_args(["lint", "rust", "--check", "--host-only"]);
                if !has_lint_table {
                    inv = inv.push_args(["--only", "fmt", "--only", "clippy"]);
                }
                inv
            }
            SoldrRequest::CargoNextestWorkspace => {
                inv.push_args(["cargo", "nextest", "run", "--workspace"])
            }
            SoldrRequest::CargoTestWorkspaceQuiet => {
                inv.push_args(["cargo", "test", "--workspace", "--quiet"])
            }
        }
    }

    fn deadline(&self) -> Duration {
        DEFAULT_SOLDR_DEADLINE
    }

    fn context(&self) -> &'static str {
        "soldr"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_argv_for_soldr_requests() {
        let manifest = SoldrManifest::ambient();

        let ver = manifest.render(SoldrRequest::Version);
        assert_eq!(ver.get_program(), "soldr");
        assert_eq!(ver.get_args(), ["--version"]);

        let lint_default = manifest.render(SoldrRequest::LintRustHostOnly {
            has_lint_table: false,
        });
        assert_eq!(
            lint_default.get_args(),
            [
                "lint",
                "rust",
                "--check",
                "--host-only",
                "--only",
                "fmt",
                "--only",
                "clippy"
            ]
        );

        let lint_table = manifest.render(SoldrRequest::LintRustHostOnly {
            has_lint_table: true,
        });
        assert_eq!(
            lint_table.get_args(),
            ["lint", "rust", "--check", "--host-only"]
        );

        let nextest = manifest.render(SoldrRequest::CargoNextestWorkspace);
        assert_eq!(
            nextest.get_args(),
            ["cargo", "nextest", "run", "--workspace"]
        );

        let test = manifest.render(SoldrRequest::CargoTestWorkspaceQuiet);
        assert_eq!(test.get_args(), ["cargo", "test", "--workspace", "--quiet"]);
    }
}
