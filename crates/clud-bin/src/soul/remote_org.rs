//! Pure-filesystem forge-agnostic git remote owner/org detection.
//!
//! Walks upward from `cwd` looking for `.git` (directory or linked-worktree
//! pointer + `commondir`) and parses `[remote "origin"]` `url = ...` with
//! zero subprocess spawns.

use std::fs;
use std::path::{Path, PathBuf};

/// Detected repository owner/org from `[remote "origin"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoOrg {
    /// Lowercased forge host (e.g. `github.com`, `gitlab.com`).
    pub host: String,
    /// Lowercased top-level org / owner (e.g. `talos-hq`).
    pub org: String,
    /// Repository name (last path component without `.git`).
    pub repo: String,
}

impl RepoOrg {
    /// True when the origin remote points to `github.com`.
    #[must_use]
    pub fn is_github(&self) -> bool {
        self.host == "github.com"
    }

    /// `owner/repo` display slug.
    #[must_use]
    pub fn slug(&self) -> String {
        format!("{}/{}", self.org, self.repo)
    }
}

/// Validate and normalize an `--org` slug (`[a-z0-9][a-z0-9._-]*`, max 100 chars).
pub fn validate_org_slug(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 100 {
        return Err("org name must be 1..=100 characters".to_string());
    }
    let bytes = trimmed.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(format!(
            "invalid org name `{raw}`: must start with a letter or digit"
        ));
    }
    if trimmed.contains("..")
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "invalid org name `{raw}`: use letters, digits, `-`, `_`, or `.`"
        ));
    }
    Ok(trimmed)
}

/// Detect the git origin remote's org/owner for `cwd` without spawning `git`.
#[must_use]
pub fn detect_repo_org(cwd: &Path) -> Option<RepoOrg> {
    let canonical = crate::path_norm::canonicalize_lenient(cwd);
    let git_dir = find_git_dir(&canonical)?;
    let common_dir = resolve_common_dir(&git_dir);
    let config = fs::read_to_string(common_dir.join("config")).ok()?;
    let url = origin_url_from_config(&config)?;
    parse_remote_org(&url)
}

fn find_git_dir(start: &Path) -> Option<PathBuf> {
    for ancestor in start.ancestors() {
        let dot_git = ancestor.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            let text = fs::read_to_string(&dot_git).ok()?;
            let pointer = text.trim().strip_prefix("gitdir:")?.trim();
            if pointer.is_empty() {
                return None;
            }
            let target = Path::new(pointer);
            let resolved = if target.is_absolute() {
                target.to_path_buf()
            } else {
                ancestor.join(target)
            };
            return Some(crate::path_norm::canonicalize_lenient(&resolved));
        }
    }
    None
}

fn resolve_common_dir(git_dir: &Path) -> PathBuf {
    let Ok(pointer) = fs::read_to_string(git_dir.join("commondir")) else {
        return git_dir.to_path_buf();
    };
    let trimmed = pointer.trim();
    if trimmed.is_empty() {
        return git_dir.to_path_buf();
    }
    let target = Path::new(trimmed);
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        git_dir.join(target)
    };
    crate::path_norm::canonicalize_lenient(&joined)
}

/// Extract `[remote "origin"]` `url = ...` (case-insensitive section header,
/// stripping inline `#` / `;` git config comments).
pub fn origin_url_from_config(config_text: &str) -> Option<String> {
    let mut in_origin = false;
    for raw in config_text.lines() {
        let stripped = strip_git_config_comment(raw).trim();
        if stripped.is_empty() {
            continue;
        }
        if stripped.starts_with('[') && stripped.ends_with(']') {
            let inner = &stripped[1..stripped.len() - 1];
            in_origin = is_origin_remote_header(inner);
            continue;
        }
        if in_origin {
            if let Some((key, value)) = stripped.split_once('=') {
                if key.trim().eq_ignore_ascii_case("url") {
                    let value = value.trim().trim_matches('"');
                    if !value.is_empty() {
                        return Some(value.to_string());
                    }
                }
            }
        }
    }
    None
}

fn is_origin_remote_header(inner: &str) -> bool {
    let trimmed = inner.trim();
    let Some((section, rest)) = trimmed.split_once(char::is_whitespace) else {
        return false;
    };
    if !section.eq_ignore_ascii_case("remote") {
        return false;
    }
    let name = rest.trim().trim_matches('"');
    name.eq_ignore_ascii_case("origin")
}

fn strip_git_config_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' | ';' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

/// Parse host, top-level org/owner, and repo from HTTPS, SSH URL, or SCP git remotes.
/// For nested namespaces (e.g. GitLab `org/sub/repo.git`), returns the top-level `org`.
#[must_use]
pub fn parse_remote_org(url: &str) -> Option<RepoOrg> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (host_port, path) = if let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .or_else(|| trimmed.strip_prefix("ssh://"))
        .or_else(|| trimmed.strip_prefix("git://"))
    {
        let (authority, path) = rest.split_once('/')?;
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        (host_port, path)
    } else if let Some((left, path)) = trimmed.split_once(':') {
        // SCP syntax: `git@github.com:owner/repo.git` (avoid Windows drive `C:\...`)
        if left.len() <= 1 || left.contains('/') || left.contains('\\') {
            return None;
        }
        let host_port = left.rsplit_once('@').map_or(left, |(_, h)| h);
        (host_port, path)
    } else {
        return None;
    };

    let host = strip_port(host_port).to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let clean_path = path.trim_matches('/');
    let clean_path = clean_path.strip_suffix(".git").unwrap_or(clean_path);
    let segments: Vec<&str> = clean_path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() < 2 {
        return None;
    }
    let org = validate_org_slug(segments[0]).ok()?;
    let repo = segments[segments.len() - 1].to_string();
    Some(RepoOrg { host, org, repo })
}

fn strip_port(host_port: &str) -> &str {
    if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split_once(']').map_or(host_port, |(h, _)| h)
    } else {
        host_port.split_once(':').map_or(host_port, |(h, _)| h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;

    #[test]
    fn parses_github_gitlab_and_scp_urls() {
        assert_eq!(
            parse_remote_org("https://github.com/Talos-HQ/clud.git"),
            Some(RepoOrg {
                host: "github.com".into(),
                org: "talos-hq".into(),
                repo: "clud".into(),
            })
        );
        assert_eq!(
            parse_remote_org("git@github.com:Forge-CI/soldr.git"),
            Some(RepoOrg {
                host: "github.com".into(),
                org: "forge-ci".into(),
                repo: "soldr".into(),
            })
        );
        assert_eq!(
            parse_remote_org("ssh://git@gitlab.example.com:2222/MyOrg/subteam/app.git"),
            Some(RepoOrg {
                host: "gitlab.example.com".into(),
                org: "myorg".into(),
                repo: "app".into(),
            })
        );
        assert_eq!(parse_remote_org(r"C:\dev\repo"), None);
    }

    #[test]
    fn extracts_origin_url_case_insensitively_with_comments() {
        let cfg = r#"
[CORE]
    bare = false
[REMOTE "ORIGIN"] # primary remote
    url = https://github.com/Talos-HQ/clud.git ; trailing comment
"#;
        assert_eq!(
            origin_url_from_config(cfg).as_deref(),
            Some("https://github.com/Talos-HQ/clud.git")
        );
    }

    #[test]
    fn detects_org_from_linked_worktree_commondir() {
        let tmp = TemporaryDirectory::new().unwrap();
        let main = tmp.path().join("main");
        let wt_git = main.join(".git").join("worktrees").join("wt1");
        let wt = tmp.path().join("wt1");
        let sub = wt.join("crates").join("foo");
        fs::create_dir_all(&wt_git).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            main.join(".git").join("config"),
            "[remote \"origin\"]\n\turl = git@github.com:Talos-HQ/clud.git\n",
        )
        .unwrap();
        fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();

        let detected = detect_repo_org(&sub).unwrap();
        assert_eq!(detected.org, "talos-hq");
        assert!(detected.is_github());
    }

    #[test]
    fn validates_org_slugs() {
        assert_eq!(validate_org_slug("Talos-HQ").unwrap(), "talos-hq");
        assert!(validate_org_slug("").is_err());
        assert!(validate_org_slug("../evil").is_err());
        assert!(validate_org_slug("-flag").is_err());
    }
}
