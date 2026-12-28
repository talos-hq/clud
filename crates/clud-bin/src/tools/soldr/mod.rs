//! Typed `soldr` client backed by [`SoldrManifest`] (#3554).

pub mod manifest;

use std::path::Path;
use std::time::Duration;

use crate::tools::{
    execute, execute_with_deadline, ToolError, ToolInvocation, ToolManifest, ToolOutput,
};
pub use manifest::{SoldrManifest, SoldrRequest, DEFAULT_SOLDR_DEADLINE};

#[derive(Clone, Debug)]
pub struct SoldrClient {
    manifest: SoldrManifest,
}

impl SoldrClient {
    pub fn ambient() -> Self {
        Self {
            manifest: SoldrManifest::ambient(),
        }
    }

    pub fn in_dir(cwd: &Path) -> Self {
        Self {
            manifest: SoldrManifest::in_dir(cwd),
        }
    }

    pub fn render(&self, request: SoldrRequest) -> ToolInvocation {
        self.manifest.render(request)
    }

    pub fn call(&self, request: SoldrRequest) -> Result<ToolOutput, ToolError> {
        execute(&self.manifest, request)
    }

    pub fn call_with_deadline(
        &self,
        request: SoldrRequest,
        deadline: Duration,
    ) -> Result<ToolOutput, ToolError> {
        execute_with_deadline(&self.manifest, request, deadline)
    }
}
