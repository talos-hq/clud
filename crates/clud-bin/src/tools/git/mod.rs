//! Typed `git` client backed by [`GitManifest`] (#3554).

pub mod manifest;

use std::path::Path;
use std::time::Duration;

use crate::tools::{execute, execute_with_deadline, ToolError, ToolManifest, ToolOutput};
pub use manifest::{GitManifest, GitRequest, DEFAULT_GIT_DEADLINE};

/// Typed client for `git` invocations bound to an optional working directory.
#[derive(Clone, Debug)]
pub struct GitClient {
    manifest: GitManifest,
}

impl GitClient {
    pub fn in_dir(cwd: &Path) -> Self {
        Self {
            manifest: GitManifest::in_dir(cwd),
        }
    }

    pub fn ambient() -> Self {
        Self {
            manifest: GitManifest::ambient(),
        }
    }

    pub fn call(&self, request: GitRequest<'_>) -> Result<ToolOutput, ToolError> {
        execute(&self.manifest, request)
    }

    pub fn call_with_deadline(
        &self,
        request: GitRequest<'_>,
        deadline: Duration,
    ) -> Result<ToolOutput, ToolError> {
        execute_with_deadline(&self.manifest, request, deadline)
    }

    /// Execute `request` and return `stdout` on exit 0, or a typed [`ToolError`]
    /// carrying a bounded stderr excerpt on failure.
    pub fn stdout_ok(&self, request: GitRequest<'_>) -> Result<String, ToolError> {
        let out = self.call(request)?;
        if out.code == 0 {
            Ok(out.stdout)
        } else {
            Err(ToolError::NonZeroExit {
                context: self.manifest.context(),
                code: out.code,
                excerpt: out.error_excerpt(),
            })
        }
    }
}
