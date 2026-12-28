//! Pure argv manifest for `git` (#3554).

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::tools::{ToolInvocation, ToolManifest};

pub const DEFAULT_GIT_DEADLINE: Duration = Duration::from_secs(30);

/// Typed `git` operations used across `clud`.
#[derive(Clone, Copy, Debug)]
pub enum GitRequest<'a> {
    WorktreeListPorcelain,
    WorktreeMove {
        from: &'a Path,
        to: &'a Path,
    },
    WorktreeRemove {
        force: bool,
        path: &'a Path,
    },
    StatusPorcelain,
    StatusPorcelainNoLocks,
    RevParseAbbrevRef {
        rev: &'a str,
    },
    RevParseShowToplevel,
    RevParseGitCommonDir {
        absolute: bool,
    },
    RevParseVerifyQuiet {
        rev: &'a str,
    },
    RevListCount {
        range: &'a str,
    },
    RevListCountNotRemotes {
        rev: &'a str,
    },
    ForEachRefUpstreamTrack {
        ref_name: &'a str,
    },
    ConfigGet {
        key: &'a str,
    },
    RemoteGetUrl {
        remote: &'a str,
    },
    SymbolicRefShort {
        name: &'a str,
    },
    MergeBaseIsAncestor {
        ancestor: &'a str,
        descendant: &'a str,
    },
    LsFilesErrorUnmatch {
        path: &'a str,
    },
    LsFilesDebug,
    CheckIgnoreQuiet {
        path: &'a Path,
    },
    AddPath {
        path: &'a Path,
    },
    SafeShallowClone {
        source: &'a str,
        branch: Option<&'a str>,
        target: &'a Path,
    },
}

#[derive(Clone, Debug)]
pub struct GitManifest {
    cwd: Option<PathBuf>,
}

impl GitManifest {
    pub fn in_dir(cwd: &Path) -> Self {
        Self {
            cwd: Some(cwd.to_path_buf()),
        }
    }

    pub fn ambient() -> Self {
        Self { cwd: None }
    }
}

fn render_git_args(inv: ToolInvocation, request: GitRequest<'_>) -> ToolInvocation {
    match request {
        GitRequest::WorktreeListPorcelain => inv.push_args(["worktree", "list", "--porcelain"]),
        GitRequest::WorktreeMove { from, to } => inv.push_args([
            "worktree",
            "move",
            &from.to_string_lossy(),
            &to.to_string_lossy(),
        ]),
        GitRequest::WorktreeRemove { force, path } => {
            let inv = inv.push_args(["worktree", "remove"]);
            let inv = if force { inv.push_arg("--force") } else { inv };
            inv.push_arg(path.to_string_lossy())
        }
        GitRequest::StatusPorcelain => inv.push_args(["status", "--porcelain"]),
        GitRequest::StatusPorcelainNoLocks => inv.push_args([
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ]),
        GitRequest::RevParseAbbrevRef { rev } => inv.push_args(["rev-parse", "--abbrev-ref", rev]),
        GitRequest::RevParseShowToplevel => inv.push_args(["rev-parse", "--show-toplevel"]),
        GitRequest::RevParseGitCommonDir { absolute } => {
            if absolute {
                inv.push_args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            } else {
                inv.push_args(["rev-parse", "--git-common-dir"])
            }
        }
        GitRequest::RevParseVerifyQuiet { rev } => {
            inv.push_args(["rev-parse", "--verify", "--quiet", rev])
        }
        GitRequest::RevListCount { range } => inv.push_args(["rev-list", "--count", range]),
        GitRequest::RevListCountNotRemotes { rev } => {
            inv.push_args(["rev-list", "--count", rev, "--not", "--remotes"])
        }
        GitRequest::ForEachRefUpstreamTrack { ref_name } => {
            inv.push_args(["for-each-ref", "--format=%(upstream:track)", ref_name])
        }
        GitRequest::ConfigGet { key } => inv.push_args(["config", "--get", key]),
        GitRequest::RemoteGetUrl { remote } => inv.push_args(["remote", "get-url", remote]),
        GitRequest::SymbolicRefShort { name } => inv.push_args(["symbolic-ref", "--short", name]),
        GitRequest::MergeBaseIsAncestor {
            ancestor,
            descendant,
        } => inv.push_args(["merge-base", "--is-ancestor", ancestor, descendant]),
        GitRequest::LsFilesErrorUnmatch { path } => {
            inv.push_args(["ls-files", "--error-unmatch", "--", path])
        }
        GitRequest::LsFilesDebug => inv.push_args(["ls-files", "--debug"]),
        GitRequest::CheckIgnoreQuiet { path } => {
            inv.push_args(["check-ignore", "--quiet", &path.to_string_lossy()])
        }
        GitRequest::AddPath { path } => inv.push_args(["add", &path.to_string_lossy()]),
        GitRequest::SafeShallowClone {
            source,
            branch,
            target,
        } => render_safe_clone(inv, source, branch, target),
    }
}

fn render_safe_clone(
    inv: ToolInvocation,
    source: &str,
    branch: Option<&str>,
    target: &Path,
) -> ToolInvocation {
    let inv = inv.push_args([
        "-c",
        "core.symlinks=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "protocol.file.allow=never",
        "-c",
        "protocol.fd.allow=never",
        "clone",
        "--depth",
        "1",
        "--no-recurse-submodules",
    ]);
    let inv = match branch {
        Some(b) => inv.push_args(["--branch", b]),
        None => inv,
    };
    inv.push_args(["--", source, &target.to_string_lossy()])
}

impl ToolManifest for GitManifest {
    type Request<'a> = GitRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> ToolInvocation {
        let mut inv = ToolInvocation::new("git");
        if let Some(dir) = &self.cwd {
            inv = inv.cwd(dir);
        }
        render_git_args(inv, request)
    }

    fn deadline(&self) -> Duration {
        DEFAULT_GIT_DEADLINE
    }

    fn context(&self) -> &'static str {
        "git"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_argv_for_git_requests() {
        let manifest = GitManifest::in_dir(Path::new("/repo"));

        let wt = manifest.render(GitRequest::WorktreeListPorcelain);
        assert_eq!(wt.get_program(), "git");
        assert_eq!(wt.get_args(), ["worktree", "list", "--porcelain"]);

        let common = manifest.render(GitRequest::RevParseGitCommonDir { absolute: true });
        assert_eq!(
            common.get_args(),
            ["rev-parse", "--path-format=absolute", "--git-common-dir"]
        );

        let ls = manifest.render(GitRequest::LsFilesErrorUnmatch { path: "foo.rs" });
        assert_eq!(
            ls.get_args(),
            ["ls-files", "--error-unmatch", "--", "foo.rs"]
        );

        let clone = manifest.render(GitRequest::SafeShallowClone {
            source: "https://example.test/repo.git",
            branch: Some("main"),
            target: Path::new("/tmp/out"),
        });
        assert_eq!(clone.get_program(), "git");
        assert_eq!(
            clone.get_args(),
            [
                "-c",
                "core.symlinks=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "protocol.ext.allow=never",
                "-c",
                "protocol.file.allow=never",
                "-c",
                "protocol.fd.allow=never",
                "clone",
                "--depth",
                "1",
                "--no-recurse-submodules",
                "--branch",
                "main",
                "--",
                "https://example.test/repo.git",
                "/tmp/out",
            ]
        );
    }
}
