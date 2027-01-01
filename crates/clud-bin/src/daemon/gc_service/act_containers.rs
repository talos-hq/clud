//! `act` job containers whose clud worktree is gone (#1878).
//!
//! A local `act` run binds the worktree it tests. When act exits without
//! cleanup (killed, timed out, `--reuse`) its container keeps running after
//! clud removes the worktree, holding volumes and memory for days. Nothing
//! ties the container to the worktree's lifetime, so the probe thread sweeps
//! them: an `act-*` container is orphaned when one of its bind sources lies
//! under a clud worktree root and no longer exists. Its own per-run volumes
//! (`<name>` and `<name>-env`) go with it; shared ones such as
//! `act-toolcache` are never touched.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::extern_repo::{log_probe_stderr, stderr_excerpt};
use crate::tools::docker::{DockerClient, DockerRequest};

/// One `act-*` container: its name and bind-mount sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActContainer {
    pub(crate) name: String,
    pub(crate) binds: Vec<PathBuf>,
}

/// Pure: the containers to remove. A container qualifies only when its name
/// starts with `act-` and some bind source is strictly under one of `roots`
/// and missing.
pub(crate) fn orphaned(
    containers: &[ActContainer],
    roots: &[PathBuf],
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<String> {
    containers
        .iter()
        .filter(|c| c.name.starts_with("act-"))
        .filter(|c| {
            c.binds.iter().any(|source| {
                roots
                    .iter()
                    .any(|root| source.starts_with(root) && source != root)
                    && !exists(source)
            })
        })
        .map(|c| c.name.clone())
        .collect()
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum DockerMountType {
    Bind,
    #[serde(other)]
    Other,
}

#[derive(serde::Deserialize)]
struct DockerMount {
    #[serde(rename = "Type")]
    mount_type: DockerMountType,
    #[serde(rename = "Source")]
    source: Option<String>,
}

/// Pure: parse `docker inspect --format '{{.Name}}\t{{json .Mounts}}'`.
/// `None` when any line is malformed: an incomplete answer removes nothing.
pub(crate) fn parse_inspect(output: &str) -> Option<Vec<ActContainer>> {
    let mut out = Vec::new();
    for line in output.lines().filter(|l| !l.trim().is_empty()) {
        let (name, mounts) = line.split_once('\t')?;
        let mounts: Vec<DockerMount> = serde_json::from_str(mounts).ok()?;
        let mut binds = Vec::new();
        for mount in mounts {
            if matches!(mount.mount_type, DockerMountType::Bind) {
                binds.push(PathBuf::from(mount.source?));
            }
        }
        out.push(ActContainer {
            name: name.trim_start_matches('/').to_string(),
            binds,
        });
    }
    Some(out)
}

/// Remove orphaned `act-*` containers for `roots`. Best effort; logs.
pub(crate) fn sweep(roots: &[PathBuf]) {
    // Production only, like the legacy-root migration: a unit test's probe
    // must never touch the host's containers.
    if cfg!(test) {
        return;
    }
    let Some(docker) = docker_path() else {
        return;
    };
    let Some(cwd) = roots
        .iter()
        .find(|r| r.is_dir())
        .cloned()
        .or_else(|| std::env::current_dir().ok())
    else {
        return;
    };
    let docker_client = DockerClient::new(&docker, &cwd);
    let Ok(ps_out) = docker_client.call_with_deadline(
        DockerRequest::PsQuiet {
            all: true,
            filter_name: Some("name=^act-"),
        },
        Duration::from_secs(5),
    ) else {
        return;
    };
    if ps_out.code != 0 {
        log_probe_stderr("docker", &["ps"], ps_out.code, &ps_out.stderr);
        return;
    }
    let ids: Vec<&str> = ps_out.stdout.split_whitespace().take(256).collect();
    if ids.is_empty() {
        return;
    }
    let Ok(inspect_out) = docker_client.call_with_deadline(
        DockerRequest::InspectFormat {
            go_template: "{{.Name}}\t{{json .Mounts}}",
            ids: &ids,
        },
        Duration::from_secs(10),
    ) else {
        return;
    };
    if inspect_out.code != 0 {
        log_probe_stderr(
            "docker",
            &["inspect"],
            inspect_out.code,
            &inspect_out.stderr,
        );
        return;
    }
    let Some(containers) = parse_inspect(&inspect_out.stdout) else {
        return;
    };
    for name in orphaned(&containers, roots, &|p| p.exists()) {
        crate::gc::delete_audit::record("gc.act-container", Path::new(&name), "act-container");
        match docker_client.call_with_deadline(
            DockerRequest::RmForce { name: &name },
            Duration::from_secs(30),
        ) {
            Ok(rm_out) if rm_out.code == 0 => {
                let env = format!("{name}-env");
                let vol_names: [&str; 2] = [&name, &env];
                match docker_client.call_with_deadline(
                    DockerRequest::VolumeRm { names: &vol_names },
                    Duration::from_secs(30),
                ) {
                    Ok(vol_out) if vol_out.code == 0 => {}
                    Ok(vol_out) => {
                        log_probe_stderr(
                            "docker",
                            &["volume", "rm"],
                            vol_out.code,
                            &vol_out.stderr,
                        );
                    }
                    Err(_) => {
                        eprintln!("[clud] gc: timed out removing volumes for act container {name}");
                    }
                }
                eprintln!("[clud] gc: removed act container {name} (its worktree is gone)");
            }
            Ok(rm_out) => {
                let excerpt = stderr_excerpt(&rm_out.stderr);
                if excerpt.is_empty() {
                    eprintln!(
                        "[clud] gc: could not remove act container {name} (exit {})",
                        rm_out.code
                    );
                } else {
                    eprintln!(
                        "[clud] gc: could not remove act container {name} (exit {}): {excerpt}",
                        rm_out.code
                    );
                }
            }
            Err(_) => eprintln!("[clud] gc: could not remove act container {name} (timeout)"),
        }
    }
}

fn docker_path() -> Option<String> {
    let path = std::env::var_os("PATH")?;
    let executable = std::env::current_exe().ok()?;
    let docker = crate::shim_registry::first_on_path("docker", &path, &executable, &[])?;
    docker.to_str().map(str::to_string)
}

#[cfg(test)]
#[path = "act_containers_tests.rs"]
mod tests;
