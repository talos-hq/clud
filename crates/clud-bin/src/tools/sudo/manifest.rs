//! Pure argv manifest for `sudo` (#3554).

use std::time::Duration;

use crate::tools::{ToolInvocation, ToolManifest};

pub const DEFAULT_SUDO_DEADLINE: Duration = Duration::from_secs(10);

/// Typed `sudo` operations used across `clud`.
#[derive(Clone, Copy, Debug)]
pub enum SudoRequest<'a> {
    /// Non-interactive cached-ticket validation (`sudo -n -v`).
    ValidateNonInteractive,
    /// Drop cached timestamp ticket (`sudo -k`).
    DropTicket,
    /// Non-interactive truth probe (`sudo -n true`).
    NonInteractiveTrue,
    /// Execute a command non-interactively (`sudo -n -- <command...>`).
    RunNonInteractive { command: &'a [String] },
    /// Execute a command reading password from stdin (`sudo -S -p "" -- <command...>`).
    RunStdinPassword { command: &'a [String] },
}

#[derive(Clone, Debug, Default)]
pub struct SudoManifest;

impl ToolManifest for SudoManifest {
    type Request<'a> = SudoRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> ToolInvocation {
        let inv = ToolInvocation::new("sudo");
        match request {
            SudoRequest::ValidateNonInteractive => inv.push_args(["-n", "-v"]),
            SudoRequest::DropTicket => inv.push_arg("-k"),
            SudoRequest::NonInteractiveTrue => inv.push_args(["-n", "true"]),
            SudoRequest::RunNonInteractive { command } => inv
                .push_args(["-n", "--"])
                .push_args(command.iter().cloned()),
            SudoRequest::RunStdinPassword { command } => inv
                .push_args(["-S", "-p", "", "--"])
                .push_args(command.iter().cloned()),
        }
    }

    fn deadline(&self) -> Duration {
        DEFAULT_SUDO_DEADLINE
    }

    fn context(&self) -> &'static str {
        "sudo"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_argv_for_sudo_requests() {
        let manifest = SudoManifest;

        let val = manifest.render(SudoRequest::ValidateNonInteractive);
        assert_eq!(val.get_program(), "sudo");
        assert_eq!(val.get_args(), ["-n", "-v"]);

        let drop = manifest.render(SudoRequest::DropTicket);
        assert_eq!(drop.get_args(), ["-k"]);

        let cmd = vec!["apt-get".to_string(), "update".to_string()];
        let run = manifest.render(SudoRequest::RunNonInteractive { command: &cmd });
        assert_eq!(run.get_args(), ["-n", "--", "apt-get", "update"]);

        let stdin_run = manifest.render(SudoRequest::RunStdinPassword { command: &cmd });
        assert_eq!(
            stdin_run.get_args(),
            ["-S", "-p", "", "--", "apt-get", "update"]
        );
    }
}
