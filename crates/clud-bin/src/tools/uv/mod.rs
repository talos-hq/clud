//! Typed `uv` client backed by [`UvManifest`] (#3554).

pub mod manifest;

use std::path::Path;
use std::time::Duration;

use crate::tools::{
    execute, execute_with_deadline, ToolError, ToolInvocation, ToolManifest, ToolOutput,
};
pub use manifest::{UvManifest, UvRequest, DEFAULT_UV_DEADLINE};

#[derive(Clone, Debug)]
pub struct UvClient {
    manifest: UvManifest,
}

impl UvClient {
    pub fn ambient() -> Self {
        Self {
            manifest: UvManifest::ambient(),
        }
    }

    pub fn in_dir(cwd: &Path) -> Self {
        Self {
            manifest: UvManifest::in_dir(cwd),
        }
    }

    pub fn render(&self, request: UvRequest<'_>) -> ToolInvocation {
        self.manifest.render(request)
    }

    pub fn call(&self, request: UvRequest<'_>) -> Result<ToolOutput, ToolError> {
        execute(&self.manifest, request)
    }

    pub fn call_with_deadline(
        &self,
        request: UvRequest<'_>,
        deadline: Duration,
    ) -> Result<ToolOutput, ToolError> {
        execute_with_deadline(&self.manifest, request, deadline)
    }
}
