//! Typed `docker` client backed by [`DockerManifest`] (#3554).

pub mod manifest;

use std::path::Path;
use std::time::Duration;

use crate::tools::{execute, execute_with_deadline, ToolError, ToolOutput};
pub use manifest::{DockerManifest, DockerRequest, DEFAULT_DOCKER_DEADLINE};

#[derive(Clone, Debug)]
pub struct DockerClient {
    manifest: DockerManifest,
}

impl DockerClient {
    pub fn new(program: impl Into<String>, cwd: &Path) -> Self {
        Self {
            manifest: DockerManifest::new(program, cwd),
        }
    }

    pub fn call(&self, request: DockerRequest<'_>) -> Result<ToolOutput, ToolError> {
        execute(&self.manifest, request)
    }

    pub fn call_with_deadline(
        &self,
        request: DockerRequest<'_>,
        deadline: Duration,
    ) -> Result<ToolOutput, ToolError> {
        execute_with_deadline(&self.manifest, request, deadline)
    }
}
