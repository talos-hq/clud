//! Pure-filesystem git worktree, repo and branch resolution for board cards.
//!
//! Reads `.git` files directly with zero subprocess spawns, normalizing paths
//! via [`crate::path_norm`] so agents in different subdirectories of the same
//! checkout resolve to the same `worktree` key while sibling git worktrees stay
//! distinct.

use std::fs;
use std::path::{Path, PathBuf};

use super::gc_service::repo_branch_probe::github_slug_from_url;

/// Resolved checkout location for an agent's working directory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct BoardLocation {
    /// Display-normalized working directory (no Windows `\\?\` prefix).
    pub cwd: String,
    /// Canonical checkout root (git worktree top-level, else normalized `cwd`).
    pub worktree: String,
    /// Cross-platform comparison key for `worktree` (`path_norm::normalize_for_key`).
    pub worktree_key: String,
    /// GitHub `owner/repo` slug from `[remote "origin"]`, when present.
    pub repo: String,
    /// Current local branch name, when on a branch (empty on detached HEAD).
    pub branch: String,
    /// True when `.git` metadata was found on disk for `cwd`.
    pub in_git_repo: bool,
}

/// Resolve `raw_cwd` into its normalized `cwd`, canonical `worktree`,
/// comparison key, and optional git `repo`/`branch`.
#[must_use]
pub(crate) fn resolve_cwd(raw_cwd: &str) -> BoardLocation {
    let trimmed = raw_cwd.trim();
    if trimmed.is_empty() {
        return BoardLocation::default();
    }
    let canonical = crate::path_norm::canonicalize_lenient(Path::new(trimmed));
    let cwd = plain_path_string(&canonical);
    let (worktree_path, git_dir) = match find_worktree_and_git_dir(&canonical) {
        Some((root, dir)) => (root, Some(dir)),
        None => (canonical, None),
    };
    let worktree = plain_path_string(&worktree_path);
    let worktree_key = crate::path_norm::normalize_for_key(&worktree_path);
    let in_git_repo = git_dir.is_some();
    let (repo, branch) = git_dir
        .as_deref()
        .map(read_git_metadata)
        .unwrap_or_default();
    BoardLocation {
        cwd,
        worktree,
        worktree_key,
        repo,
        branch,
        in_git_repo,
    }
}

/// Compute just the canonical worktree comparison key for a path (used by
/// `?cwd=` / `?worktree=` filters and grouping).
#[must_use]
pub(crate) fn worktree_key_for(raw_path: &str) -> String {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let canonical = crate::path_norm::canonicalize_lenient(Path::new(trimmed));
    let worktree_path = find_worktree_and_git_dir(&canonical)
        .map(|(root, _)| root)
        .unwrap_or(canonical);
    crate::path_norm::normalize_for_key(&worktree_path)
}

/// Normalize a caller-supplied `worktree` string into `(display, key)`.
#[must_use]
pub(crate) fn normalize_worktree(raw_worktree: &str) -> (String, String) {
    let trimmed = raw_worktree.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }
    let canonical = crate::path_norm::canonicalize_lenient(Path::new(trimmed));
    let display = plain_path_string(&canonical);
    let key = crate::path_norm::normalize_for_key(&canonical);
    (display, key)
}

fn plain_path_string(path: &Path) -> String {
    crate::path_norm::strip_verbatim(path)
        .to_string_lossy()
        .into_owned()
}

/// Walk upward from `start` for a `.git` directory or linked-worktree `.git`
/// file, returning `(worktree_root, resolved_git_dir)`.
fn find_worktree_and_git_dir(start: &Path) -> Option<(PathBuf, PathBuf)> {
    for ancestor in start.ancestors() {
        let dot_git = ancestor.join(".git");
        if dot_git.is_dir() {
            return Some((ancestor.to_path_buf(), dot_git));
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
            return Some((
                ancestor.to_path_buf(),
                crate::path_norm::canonicalize_lenient(&resolved),
            ));
        }
    }
    None
}

fn read_git_metadata(git_dir: &Path) -> (String, String) {
    let branch = fs::read_to_string(git_dir.join("HEAD"))
        .ok()
        .and_then(|head| {
            head.trim()
                .strip_prefix("ref: refs/heads/")
                .map(str::to_string)
        })
        .unwrap_or_default();
    let common_dir = resolve_common_dir(git_dir);
    let repo = fs::read_to_string(common_dir.join("config"))
        .ok()
        .and_then(|cfg| origin_slug_from_config(&cfg))
        .unwrap_or_default();
    (repo, branch)
}

fn resolve_common_dir(git_dir: &Path) -> PathBuf {
    let commondir_file = git_dir.join("commondir");
    let Ok(pointer) = fs::read_to_string(&commondir_file) else {
        return git_dir.to_path_buf();
    };
    let trimmed = pointer.trim();
    if trimmed.is_empty() {
        return git_dir.to_path_buf();
    }
    let path = Path::new(trimmed);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        git_dir.join(path)
    };
    crate::path_norm::canonicalize_lenient(&joined)
}

fn origin_slug_from_config(config_text: &str) -> Option<String> {
    let mut in_origin = false;
    for raw in config_text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            in_origin = compact == r#"[remote"origin"]"#;
        } else if in_origin {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim() == "url" {
                    return github_slug_from_url(value.trim());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;

    fn write_repo(root: &Path, branch: &str, origin_url: &str) {
        let git_dir = root.join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(git_dir.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
        fs::write(
            git_dir.join("config"),
            format!("[remote \"origin\"]\n\turl = {origin_url}\n"),
        )
        .unwrap();
    }

    #[test]
    fn resolves_main_checkout_and_subdirs_to_same_worktree() {
        let tmp = TemporaryDirectory::new().unwrap();
        let repo = tmp.path().join("my-repo");
        let sub_a = repo.join("crates").join("a");
        let sub_b = repo.join("tests").join("b");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        write_repo(&repo, "feat/leases", "https://github.com/talos-hq/clud.git");

        let loc_a = resolve_cwd(sub_a.to_str().unwrap());
        let loc_b = resolve_cwd(sub_b.to_str().unwrap());
        assert_eq!(loc_a.worktree, loc_b.worktree);
        assert_eq!(loc_a.worktree_key, loc_b.worktree_key);
        assert_eq!(loc_a.repo, "talos-hq/clud");
        assert_eq!(loc_a.branch, "feat/leases");
        assert_eq!(
            worktree_key_for(sub_a.to_str().unwrap()),
            loc_a.worktree_key
        );
    }

    #[test]
    fn linked_worktree_reads_origin_from_commondir_with_distinct_worktree_key() {
        let tmp = TemporaryDirectory::new().unwrap();
        let main_repo = tmp.path().join("main");
        let wt_git = main_repo.join(".git").join("worktrees").join("wt2");
        let wt_dir = tmp.path().join("wt2");
        let wt_sub = wt_dir.join("src");
        fs::create_dir_all(&wt_git).unwrap();
        fs::create_dir_all(&wt_sub).unwrap();
        write_repo(&main_repo, "main", "git@github.com:talos-hq/clud.git");
        fs::write(wt_git.join("HEAD"), "ref: refs/heads/feat/wt2\n").unwrap();
        fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();

        let main_loc = resolve_cwd(main_repo.to_str().unwrap());
        let wt_loc = resolve_cwd(wt_sub.to_str().unwrap());
        assert_eq!(main_loc.repo, "talos-hq/clud");
        assert_eq!(wt_loc.repo, "talos-hq/clud");
        assert_eq!(main_loc.branch, "main");
        assert_eq!(wt_loc.branch, "feat/wt2");
        assert_ne!(main_loc.worktree_key, wt_loc.worktree_key);
        assert_eq!(
            wt_loc.worktree_key,
            worktree_key_for(wt_dir.to_str().unwrap())
        );
    }

    #[test]
    fn non_git_and_synthetic_paths_fall_back_cleanly() {
        let tmp = TemporaryDirectory::new().unwrap();
        let plain = tmp.path().join("plain");
        fs::create_dir_all(&plain).unwrap();
        let loc = resolve_cwd(plain.to_str().unwrap());
        assert_eq!(loc.worktree, loc.cwd);
        assert!(loc.repo.is_empty());
        assert!(loc.branch.is_empty());

        let synth = resolve_cwd("/synthetic/repo/sub/");
        assert!(!synth.worktree.is_empty());
        assert_eq!(synth.worktree_key, worktree_key_for("/synthetic/repo/sub"));
    }
}
