//! Pure argv manifest for `docker` (#3554).

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::tools::{ToolInvocation, ToolManifest};

pub const DEFAULT_DOCKER_DEADLINE: Duration = Duration::from_secs(30);

/// Typed `docker` operations used across `clud`.
#[derive(Clone, Copy, Debug)]
pub enum DockerRequest<'a> {
    PsQuiet {
        all: bool,
        filter_name: Option<&'a str>,
    },
    InspectFormat {
        /// A Go template, passed to `--format` as is.
        go_template: &'a str,
        ids: &'a [&'a str],
    },
    RmForce {
        name: &'a str,
    },
    VolumeRm {
        names: &'a [&'a str],
    },
}

#[derive(Clone, Debug)]
pub struct DockerManifest {
    program: String,
    cwd: Option<PathBuf>,
}

impl DockerManifest {
    pub fn new(program: impl Into<String>, cwd: &Path) -> Self {
        Self {
            program: program.into(),
            cwd: Some(cwd.to_path_buf()),
        }
    }
}

impl ToolManifest for DockerManifest {
    type Request<'a> = DockerRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> ToolInvocation {
        let mut inv = ToolInvocation::new(&self.program);
        if let Some(dir) = &self.cwd {
            inv = inv.cwd(dir);
        }
        match request {
            DockerRequest::PsQuiet { all, filter_name } => {
                inv = inv.push_arg("ps");
                if all {
                    inv = inv.push_arg("--all");
                }
                inv = inv.push_arg("--quiet");
                if let Some(filter) = filter_name {
                    inv = inv.push_args(["--filter", filter]);
                }
                inv
            }
            DockerRequest::InspectFormat { go_template, ids } => inv
                .push_args(["inspect", "--format", go_template])
                .push_args(ids.iter().copied()),
            DockerRequest::RmForce { name } => inv.push_args(["rm", "--force", name]),
            DockerRequest::VolumeRm { names } => inv
                .push_args(["volume", "rm"])
                .push_args(names.iter().copied()),
        }
    }

    fn deadline(&self) -> Duration {
        DEFAULT_DOCKER_DEADLINE
    }

    fn context(&self) -> &'static str {
        "docker"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_argv_for_docker_requests() {
        let manifest = DockerManifest::new("/usr/bin/docker", Path::new("/tmp"));

        let ps = manifest.render(DockerRequest::PsQuiet {
            all: true,
            filter_name: Some("name=^act-"),
        });
        assert_eq!(ps.get_program(), "/usr/bin/docker");
        assert_eq!(
            ps.get_args(),
            ["ps", "--all", "--quiet", "--filter", "name=^act-"]
        );

        let inspect = manifest.render(DockerRequest::InspectFormat {
            go_template: "{{json .Mounts}}",
            ids: &["abc", "def"],
        });
        assert_eq!(
            inspect.get_args(),
            ["inspect", "--format", "{{json .Mounts}}", "abc", "def"]
        );

        let rm = manifest.render(DockerRequest::RmForce { name: "act-1" });
        assert_eq!(rm.get_args(), ["rm", "--force", "act-1"]);

        let vol = manifest.render(DockerRequest::VolumeRm {
            names: &["act-1", "act-1-env"],
        });
        assert_eq!(vol.get_args(), ["volume", "rm", "act-1", "act-1-env"]);
    }
}
