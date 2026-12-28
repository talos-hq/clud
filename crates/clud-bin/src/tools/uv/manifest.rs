//! Pure argv manifest for `uv` (#3554).

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::tools::{ToolInvocation, ToolManifest};

pub const DEFAULT_UV_DEADLINE: Duration = Duration::from_secs(300);

/// Typed `uv` operations used across `clud`.
#[derive(Clone, Copy, Debug)]
pub enum UvRequest<'a> {
    Version,
    ToolInstall {
        package: &'a str,
        force: bool,
    },
    ToolUpgrade {
        package: &'a str,
    },
    RunScript {
        script: &'a Path,
        target: Option<&'a Path>,
    },
}

#[derive(Clone, Debug)]
pub struct UvManifest {
    cwd: Option<PathBuf>,
}

impl UvManifest {
    pub fn ambient() -> Self {
        Self { cwd: None }
    }

    pub fn in_dir(cwd: &Path) -> Self {
        Self {
            cwd: Some(cwd.to_path_buf()),
        }
    }
}

impl ToolManifest for UvManifest {
    type Request<'a> = UvRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> ToolInvocation {
        let mut inv = ToolInvocation::new("uv");
        if let Some(dir) = &self.cwd {
            inv = inv.cwd(dir);
        }
        match request {
            UvRequest::Version => inv.push_arg("--version"),
            UvRequest::ToolInstall { package, force } => {
                inv = inv.push_args(["tool", "install"]);
                if force {
                    inv = inv.push_arg("--force");
                }
                inv.push_arg(package)
            }
            UvRequest::ToolUpgrade { package } => inv.push_args(["tool", "upgrade", package]),
            UvRequest::RunScript { script, target } => {
                inv = inv.push_args(["run", "--script", &script.to_string_lossy()]);
                if let Some(path) = target {
                    inv = inv.push_arg(path.to_string_lossy());
                }
                inv
            }
        }
    }

    fn deadline(&self) -> Duration {
        DEFAULT_UV_DEADLINE
    }

    fn context(&self) -> &'static str {
        "uv"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_argv_for_uv_requests() {
        let manifest = UvManifest::ambient();

        let install = manifest.render(UvRequest::ToolInstall {
            package: "soldr",
            force: true,
        });
        assert_eq!(install.get_program(), "uv");
        assert_eq!(install.get_args(), ["tool", "install", "--force", "soldr"]);

        let upgrade = manifest.render(UvRequest::ToolUpgrade { package: "soldr" });
        assert_eq!(upgrade.get_args(), ["tool", "upgrade", "soldr"]);

        let run = manifest.render(UvRequest::RunScript {
            script: Path::new("/tools/guard.py"),
            target: Some(Path::new("/repo")),
        });
        assert_eq!(
            run.get_args(),
            ["run", "--script", "/tools/guard.py", "/repo"]
        );
    }
}
