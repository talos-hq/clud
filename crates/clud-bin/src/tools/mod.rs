//! Typed external tool manifests + bundled Python tools registry (#3554).
//!
//! Callers pass typed request enums and receive structured output or typed
//! errors; argv assembly lives strictly inside `tools/<tool>/manifest.rs`
//! (enforced by `ban_tool_argv_outside_manifest` Dylint and
//! `tool_manifest_guard`).

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use running_process::{
    NativeProcess, ProcessConfig, ProcessError, StderrMode, StdinMode, StreamKind,
};

use crate::subprocess;
use crate::win_creation_flags::invisible_helper_creationflags;

pub mod bundled;
pub mod docker;
pub mod gh;
pub mod git;
pub mod soldr;
pub mod sudo;
pub mod uv;

pub use bundled::*;

/// Pure rendered invocation produced by [`ToolManifest::render`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolInvocation {
    program: String,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    env: Option<Vec<(String, String)>>,
}

impl ToolInvocation {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: None,
        }
    }

    pub fn push_arg(mut self, value: impl Into<String>) -> Self {
        self.args.push(value.into());
        self
    }

    pub fn push_args<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(values.into_iter().map(Into::into));
        self
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn env(mut self, pairs: Vec<(String, String)>) -> Self {
        self.env = Some(pairs);
        self
    }

    pub fn get_program(&self) -> &str {
        &self.program
    }

    pub fn get_args(&self) -> &[String] {
        &self.args
    }

    pub fn to_argv(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(1 + self.args.len());
        out.push(self.program.clone());
        out.extend(self.args.iter().cloned());
        out
    }
}

/// Captured exit status and separate stdout/stderr streams from one tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl ToolOutput {
    /// Bounded diagnostic excerpt from stderr (falling back to stdout when stderr is empty).
    pub fn error_excerpt(&self) -> String {
        const LIMIT: usize = 512;
        let primary = self.stderr.trim();
        let text = if primary.is_empty() {
            self.stdout.trim()
        } else {
            primary
        };
        if text.len() <= LIMIT {
            return text.to_string();
        }
        let mut end = LIMIT;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &text[..end])
    }
}

/// Typed failure from executing a [`ToolManifest`] request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolError {
    Spawn {
        context: &'static str,
        message: String,
    },
    Timeout {
        context: &'static str,
        timeout: Duration,
    },
    Wait {
        context: &'static str,
        message: String,
    },
    NonZeroExit {
        context: &'static str,
        code: i32,
        excerpt: String,
    },
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { context, message } => write!(f, "{context}: spawn failed: {message}"),
            Self::Timeout { context, timeout } => {
                write!(f, "{context}: timed out after {}s", timeout.as_secs())
            }
            Self::Wait { context, message } => write!(f, "{context}: wait failed: {message}"),
            Self::NonZeroExit {
                context,
                code,
                excerpt,
            } => write!(f, "{context} failed (exit {code}): {excerpt}"),
        }
    }
}

impl std::error::Error for ToolError {}

/// Implement per external CLI tool, never per caller (#3554).
///
/// `render` MUST remain pure and side-effect-free: no process spawning,
/// no filesystem mutation, and no network I/O.
pub trait ToolManifest {
    type Request<'a>;
    fn render(&self, request: Self::Request<'_>) -> ToolInvocation;
    fn deadline(&self) -> Duration;
    fn context(&self) -> &'static str;
}

/// Execute a registered [`ToolManifest`] request under its default deadline.
pub fn execute<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
) -> Result<ToolOutput, ToolError> {
    execute_with_deadline(manifest, request, manifest.deadline())
}

/// Execute a registered [`ToolManifest`] request under an explicit deadline.
///
/// Always captures stdout and stderr on separate pipes via
/// `running_process::NativeProcess`, kills and reaps on timeout, and never
/// swallows stderr.
pub fn execute_with_deadline<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
    deadline: Duration,
) -> Result<ToolOutput, ToolError> {
    let invocation = manifest.render(request);
    let context = manifest.context();
    let process = NativeProcess::new(ProcessConfig {
        command: subprocess::command_spec_for_subprocess(invocation.to_argv()),
        cwd: invocation.cwd,
        env: invocation.env,
        capture: true,
        stderr_mode: StderrMode::Pipe,
        creationflags: invisible_helper_creationflags(),
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().map_err(|err| ToolError::Spawn {
        context,
        message: err.to_string(),
    })?;
    let code = match subprocess::wait_or_terminate(&process, deadline) {
        Ok(code) => code,
        Err(ProcessError::Timeout) => {
            return Err(ToolError::Timeout {
                context,
                timeout: deadline,
            });
        }
        Err(err) => {
            return Err(ToolError::Wait {
                context,
                message: err.to_string(),
            });
        }
    };
    let stdout =
        String::from_utf8_lossy(&process.drain_stream_raw(StreamKind::Stdout)).into_owned();
    let stderr =
        String::from_utf8_lossy(&process.drain_stream_raw(StreamKind::Stderr)).into_owned();
    Ok(ToolOutput {
        code,
        stdout,
        stderr,
    })
}
