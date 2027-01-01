//! Typed `gh` client backed by [`GhManifest`] (#3554).

pub mod manifest;

use std::path::Path;
use std::time::Duration;

use crate::tools::{execute, execute_with_deadline, ToolError, ToolOutput};
pub use manifest::{GhManifest, GhRequest, PrStateFilter, DEFAULT_GH_DEADLINE};

#[derive(Clone, Debug)]
pub struct GhClient {
    manifest: GhManifest,
}

impl GhClient {
    pub fn in_dir(cwd: &Path) -> Self {
        Self {
            manifest: GhManifest::in_dir(cwd),
        }
    }

    pub fn ambient() -> Self {
        Self {
            manifest: GhManifest::ambient(),
        }
    }

    pub fn call(&self, request: GhRequest<'_>) -> Result<ToolOutput, ToolError> {
        execute(&self.manifest, request)
    }

    pub fn call_with_deadline(
        &self,
        request: GhRequest<'_>,
        deadline: Duration,
    ) -> Result<ToolOutput, ToolError> {
        execute_with_deadline(&self.manifest, request, deadline)
    }
}
