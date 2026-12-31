//! Pure argv manifest for `gh` (#3554).

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::tools::{ToolInvocation, ToolManifest};

pub const DEFAULT_GH_DEADLINE: Duration = Duration::from_secs(30);

/// `gh pr list --state` filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrStateFilter {
    All,
}

impl PrStateFilter {
    pub const fn flag(self) -> &'static str {
        match self {
            Self::All => "all",
        }
    }
}

/// Typed `gh` operations used across `clud`.
#[derive(Clone, Copy, Debug)]
pub enum GhRequest<'a> {
    PrList {
        state: PrStateFilter,
        limit: Option<u32>,
        head: Option<&'a str>,
        json_fields: &'a str,
    },
    ApiJq {
        endpoint: &'a str,
        jq: &'a str,
    },
    Api {
        endpoint: &'a str,
    },
    AuthStatus,
    Version,
}

#[derive(Clone, Debug)]
pub struct GhManifest {
    cwd: Option<PathBuf>,
}

impl GhManifest {
    pub fn in_dir(cwd: &Path) -> Self {
        Self {
            cwd: Some(cwd.to_path_buf()),
        }
    }

    pub fn ambient() -> Self {
        Self { cwd: None }
    }
}

impl ToolManifest for GhManifest {
    type Request<'a> = GhRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> ToolInvocation {
        let mut inv = ToolInvocation::new("gh");
        if let Some(dir) = &self.cwd {
            inv = inv.cwd(dir);
        }
        match request {
            GhRequest::PrList {
                state,
                limit,
                head,
                json_fields,
            } => {
                inv = inv.push_args(["pr", "list", "--state", state.flag()]);
                if let Some(n) = limit {
                    inv = inv.push_args(["--limit", &n.to_string()]);
                }
                if let Some(branch) = head {
                    inv = inv.push_args(["--head", branch]);
                }
                inv.push_args(["--json", json_fields])
            }
            GhRequest::ApiJq { endpoint, jq } => inv.push_args(["api", endpoint, "--jq", jq]),
            GhRequest::Api { endpoint } => inv.push_args(["api", endpoint]),
            GhRequest::AuthStatus => inv.push_args(["auth", "status"]),
            GhRequest::Version => inv.push_arg("--version"),
        }
    }

    fn deadline(&self) -> Duration {
        DEFAULT_GH_DEADLINE
    }

    fn context(&self) -> &'static str {
        "gh"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_argv_for_gh_requests() {
        let manifest = GhManifest::in_dir(Path::new("/repo"));

        let list = manifest.render(GhRequest::PrList {
            state: PrStateFilter::All,
            limit: Some(500),
            head: None,
            json_fields: "number,state",
        });
        assert_eq!(list.get_program(), "gh");
        assert_eq!(
            list.get_args(),
            [
                "pr",
                "list",
                "--state",
                "all",
                "--limit",
                "500",
                "--json",
                "number,state"
            ]
        );

        let head = manifest.render(GhRequest::PrList {
            state: PrStateFilter::All,
            limit: None,
            head: Some("feat/x"),
            json_fields: "number",
        });
        assert_eq!(
            head.get_args(),
            ["pr", "list", "--state", "all", "--head", "feat/x", "--json", "number"]
        );

        let api = manifest.render(GhRequest::ApiJq {
            endpoint: "repos/{owner}/{repo}",
            jq: ".delete_branch_on_merge",
        });
        assert_eq!(
            api.get_args(),
            [
                "api",
                "repos/{owner}/{repo}",
                "--jq",
                ".delete_branch_on_merge"
            ]
        );
    }
}
