//! Typed `sudo` client backed by [`SudoManifest`] (#3554).

pub mod manifest;

use std::time::Duration;

use crate::tools::{
    execute, execute_with_deadline, ToolError, ToolInvocation, ToolManifest, ToolOutput,
};
pub use manifest::{SudoManifest, SudoRequest, DEFAULT_SUDO_DEADLINE};

#[derive(Clone, Debug, Default)]
pub struct SudoClient {
    manifest: SudoManifest,
}

impl SudoClient {
    pub fn new() -> Self {
        Self {
            manifest: SudoManifest,
        }
    }

    pub fn render(&self, request: SudoRequest<'_>) -> ToolInvocation {
        self.manifest.render(request)
    }

    pub fn call(&self, request: SudoRequest<'_>) -> Result<ToolOutput, ToolError> {
        execute(&self.manifest, request)
    }

    pub fn call_with_deadline(
        &self,
        request: SudoRequest<'_>,
        deadline: Duration,
    ) -> Result<ToolOutput, ToolError> {
        execute_with_deadline(&self.manifest, request, deadline)
    }
}
