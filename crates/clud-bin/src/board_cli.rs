//! `clud board`: operator CLI for inspecting live A2A board repo occupancy,
//! listing board agents, and releasing leases via the daemon HTTP API.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::args::{BoardArgs, BoardSubcommand};
use crate::daemon::{
    read_api_info, resolve_board_state_dir, ApiClient, BoardAgentView, BoardLeaseState,
    BoardRepoOccupancy,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize, Default)]
struct ReposResponse {
    #[serde(default)]
    repos: Vec<BoardRepoOccupancy>,
}

#[derive(Debug, Deserialize, Default)]
struct AgentsResponse {
    #[serde(default)]
    agents: Vec<BoardAgentView>,
    #[serde(default)]
    active_count: usize,
    #[serde(default)]
    idle_count: usize,
}

/// Entry point for `clud board <repos|agents|release>`.
pub fn run(explicit_state_dir: Option<&Path>, args: &BoardArgs) -> i32 {
    if let BoardSubcommand::Release { id, .. } = &args.action {
        if id.trim().is_empty() {
            eprintln!("[clud] board release: agent id must not be empty");
            return 2;
        }
    }

    let Some(state_dir) = resolve_board_state_dir(explicit_state_dir) else {
        eprintln!("[clud] board unavailable: could not resolve daemon state directory");
        return 1;
    };

    let info = read_api_info(&state_dir).ok();
    let Some(endpoint) = info.as_ref().and_then(crate::daemon::ApiInfo::endpoint) else {
        eprintln!(
            "[clud] board unavailable: daemon is not running or API listener is unavailable (state dir: {})",
            state_dir.display()
        );
        return 1;
    };

    let client = ApiClient::with_timeout(endpoint, Some(CONNECT_TIMEOUT), REQUEST_TIMEOUT);
    match &args.action {
        BoardSubcommand::Repos {
            repo,
            cwd,
            active,
            json,
        } => run_repos(&client, repo.as_deref(), cwd.as_deref(), *active, *json),
        BoardSubcommand::Agents {
            parent,
            repo,
            cwd,
            active,
            json,
        } => run_agents(
            &client,
            parent.as_deref(),
            repo.as_deref(),
            cwd.as_deref(),
            *active,
            *json,
        ),
        BoardSubcommand::Release { id, json } => run_release(&client, id.trim(), *json),
    }
}

fn run_repos(
    client: &ApiClient,
    repo: Option<&str>,
    cwd: Option<&str>,
    active: bool,
    json: bool,
) -> i32 {
    let resolved_cwd = cwd.map(resolve_cwd_filter);
    let path = build_repos_path(repo, resolved_cwd.as_deref(), active);
    let (status, value) = match client.get(&path) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("[clud] board repos failed: {err}");
            return 1;
        }
    };
    if status != 200 {
        report_api_error("board repos", status, &value);
        return 1;
    }
    if json {
        print_json(&value);
        return 0;
    }
    match serde_json::from_value::<ReposResponse>(value) {
        Ok(parsed) => {
            print!("{}", format_repos_table(&parsed.repos));
            0
        }
        Err(err) => {
            eprintln!("[clud] board repos: invalid daemon response: {err}");
            1
        }
    }
}

fn run_agents(
    client: &ApiClient,
    parent: Option<&str>,
    repo: Option<&str>,
    cwd: Option<&str>,
    active: bool,
    json: bool,
) -> i32 {
    let resolved_cwd = cwd.map(resolve_cwd_filter);
    let path = build_agents_path(parent, repo, resolved_cwd.as_deref(), active);
    let (status, value) = match client.get(&path) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("[clud] board agents failed: {err}");
            return 1;
        }
    };
    if status != 200 {
        report_api_error("board agents", status, &value);
        return 1;
    }
    if json {
        print_json(&value);
        return 0;
    }
    match serde_json::from_value::<AgentsResponse>(value) {
        Ok(parsed) => {
            print!(
                "{}",
                format_agents_table(&parsed.agents, parsed.active_count, parsed.idle_count)
            );
            0
        }
        Err(err) => {
            eprintln!("[clud] board agents: invalid daemon response: {err}");
            1
        }
    }
}

fn run_release(client: &ApiClient, id: &str, json: bool) -> i32 {
    let body = serde_json::json!({
        "id": id,
        "release": true,
    });
    let (status, value) = match client.post("/v1/board/agents", body) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("[clud] board release failed: {err}");
            return 1;
        }
    };
    if status != 200 {
        report_api_error("board release", status, &value);
        return 1;
    }
    if json {
        print_json(&value);
        return 0;
    }
    match serde_json::from_value::<BoardAgentView>(value) {
        Ok(card) => {
            println!("{}", format_release_message(id, &card));
            0
        }
        Err(err) => {
            eprintln!("[clud] board release: invalid daemon response: {err}");
            1
        }
    }
}

fn report_api_error(command: &str, status: u16, value: &Value) {
    let code = value.get("code").and_then(Value::as_str).unwrap_or("error");
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("request rejected");
    eprintln!("[clud] {command} failed: {code}: {message} (HTTP {status})");
}

fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
    );
}

fn resolve_cwd_filter(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = Path::new(trimmed);
    if path.is_relative() {
        if let Ok(current) = std::env::current_dir() {
            return current.join(path).to_string_lossy().into_owned();
        }
    }
    trimmed.to_string()
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn append_query_params(base: &str, params: &[(&str, &str)]) -> String {
    let mut out = base.to_string();
    let mut sep = '?';
    for (key, value) in params {
        if value.is_empty() {
            continue;
        }
        out.push(sep);
        sep = '&';
        out.push_str(key);
        out.push('=');
        out.push_str(&percent_encode(value));
    }
    out
}

pub(crate) fn build_repos_path(repo: Option<&str>, cwd: Option<&str>, active: bool) -> String {
    let mut params: Vec<(&str, &str)> = Vec::new();
    if let Some(r) = repo.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(("repo", r));
    }
    if let Some(c) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(("cwd", c));
    }
    if active {
        params.push(("active_only", "true"));
    }
    append_query_params("/v1/board/repos", &params)
}

pub(crate) fn build_agents_path(
    parent: Option<&str>,
    repo: Option<&str>,
    cwd: Option<&str>,
    active: bool,
) -> String {
    let mut params: Vec<(&str, &str)> = Vec::new();
    if let Some(p) = parent.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(("parent", p));
    }
    if let Some(r) = repo.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(("repo", r));
    }
    if let Some(c) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(("cwd", c));
    }
    if active {
        params.push(("active_only", "true"));
    }
    append_query_params("/v1/board/agents", &params)
}

pub(crate) fn format_duration_ms(ms: u64, ceil_secs: bool) -> String {
    let secs = if ceil_secs {
        ms.div_ceil(1000).max(1)
    } else {
        ms / 1000
    };
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let rem = secs % 60;
    if hours > 0 {
        format!("{hours}h {mins:02}m")
    } else if mins > 0 {
        format!("{mins}m {rem:02}s")
    } else {
        format!("{rem}s")
    }
}

fn format_lease_or_idle(agent: &BoardAgentView) -> String {
    if agent.state == BoardLeaseState::Active {
        format!(
            "{} left",
            format_duration_ms(agent.lease_remaining_ms, true)
        )
    } else {
        format!("idle {}", format_duration_ms(agent.idle_ms, false))
    }
}

/// Returns `true` when more than one independent active lineage occupies the
/// same worktree (parent + its own subagent is one lineage, not a conflict).
pub(crate) fn has_worktree_conflict(agents: &[BoardAgentView]) -> bool {
    let active: Vec<&BoardAgentView> = agents
        .iter()
        .filter(|a| a.state == BoardLeaseState::Active)
        .collect();
    if active.len() <= 1 {
        return false;
    }
    let by_id: HashMap<&str, &BoardAgentView> = agents.iter().map(|a| (a.id.as_str(), a)).collect();
    let mut roots: HashSet<&str> = HashSet::new();
    for agent in active {
        let mut cur = agent;
        let mut seen: HashSet<&str> = HashSet::new();
        let root = loop {
            if cur.parent.is_empty() || !seen.insert(cur.id.as_str()) {
                break cur.id.as_str();
            }
            if let Some(parent) = by_id.get(cur.parent.as_str()) {
                cur = parent;
            } else {
                break cur.parent.as_str();
            }
        };
        roots.insert(root);
    }
    roots.len() > 1
}

fn order_worktree_agents(agents: &[BoardAgentView]) -> Vec<(&BoardAgentView, usize)> {
    let ids: HashSet<&str> = agents.iter().map(|a| a.id.as_str()).collect();
    let mut children: HashMap<&str, Vec<&BoardAgentView>> = HashMap::new();
    let mut roots: Vec<&BoardAgentView> = Vec::new();
    for agent in agents {
        if !agent.parent.is_empty() && ids.contains(agent.parent.as_str()) {
            children
                .entry(agent.parent.as_str())
                .or_default()
                .push(agent);
        } else {
            roots.push(agent);
        }
    }

    let mut ordered = Vec::with_capacity(agents.len());
    let mut visited: HashSet<&str> = HashSet::new();
    for root in roots {
        walk_agent_tree(root, 0, &children, &mut visited, &mut ordered);
    }
    for agent in agents {
        if !visited.contains(agent.id.as_str()) {
            walk_agent_tree(agent, 0, &children, &mut visited, &mut ordered);
        }
    }
    ordered
}

fn walk_agent_tree<'a>(
    node: &'a BoardAgentView,
    depth: usize,
    children: &HashMap<&'a str, Vec<&'a BoardAgentView>>,
    visited: &mut HashSet<&'a str>,
    ordered: &mut Vec<(&'a BoardAgentView, usize)>,
) {
    if !visited.insert(node.id.as_str()) {
        return;
    }
    ordered.push((node, depth));
    if let Some(kids) = children.get(node.id.as_str()) {
        for child in kids {
            walk_agent_tree(child, depth + 1, children, visited, ordered);
        }
    }
}

fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            if let Some(slot) = widths.get_mut(idx) {
                *slot = (*slot).max(cell.chars().count());
            }
        }
    }
    let mut out = String::new();
    write_padded_row(&mut out, headers.iter().copied(), &widths);
    for row in rows {
        write_padded_row(&mut out, row.iter().map(String::as_str), &widths);
    }
    out
}

fn write_padded_row<'a>(out: &mut String, cells: impl Iterator<Item = &'a str>, widths: &[usize]) {
    let collected: Vec<&str> = cells.collect();
    for (idx, cell) in collected.iter().enumerate() {
        if idx > 0 {
            out.push_str("  ");
        }
        out.push_str(cell);
        if idx + 1 < collected.len() {
            let width = widths.get(idx).copied().unwrap_or(0);
            let pad = width.saturating_sub(cell.chars().count());
            for _ in 0..pad {
                out.push(' ');
            }
        }
    }
    out.push('\n');
}

fn non_empty_or_dash(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "-"
    } else {
        trimmed
    }
}

/// Format `clud board repos` for human terminals.
pub(crate) fn format_repos_table(repos: &[BoardRepoOccupancy]) -> String {
    if repos.is_empty() {
        return "No repos on the board.\n".to_string();
    }
    let mut out = String::new();
    for (idx, repo) in repos.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let title = if repo.repo.is_empty() {
            "(no git repo)"
        } else {
            repo.repo.as_str()
        };
        let status = if has_worktree_conflict(&repo.agents) {
            format!(
                "CONFLICT ({} active, {} idle)",
                repo.active_count, repo.idle_count
            )
        } else if repo.occupied {
            format!("{} active, {} idle", repo.active_count, repo.idle_count)
        } else {
            format!("idle ({})", repo.idle_count)
        };
        let _ = writeln!(
            out,
            "{title}  {}  [{status}]",
            non_empty_or_dash(&repo.worktree)
        );

        let ordered = order_worktree_agents(&repo.agents);
        let rows: Vec<Vec<String>> = ordered
            .into_iter()
            .map(|(agent, depth)| {
                let agent_col = if depth > 0 {
                    format!("{}-> {}", "  ".repeat(depth), agent.id)
                } else if !agent.parent.is_empty() {
                    format!("{} (parent: {})", agent.id, agent.parent)
                } else {
                    agent.id.clone()
                };
                vec![
                    format!("  {agent_col}"),
                    agent.state.to_string(),
                    non_empty_or_dash(&agent.agent_type).to_string(),
                    non_empty_or_dash(&agent.branch).to_string(),
                    format_lease_or_idle(agent),
                    non_empty_or_dash(&agent.working_on).to_string(),
                ]
            })
            .collect();
        out.push_str(&format_table(
            &[
                "  AGENT",
                "STATE",
                "KIND",
                "BRANCH",
                "LEASE / IDLE",
                "WORKING ON",
            ],
            &rows,
        ));
    }
    out
}

/// Format `clud board agents` as a flat directory table.
pub(crate) fn format_agents_table(
    agents: &[BoardAgentView],
    active_count: usize,
    idle_count: usize,
) -> String {
    if agents.is_empty() {
        return "No agents on the board.\n".to_string();
    }
    let mut out = format!(
        "Board agents: {} total ({active_count} active, {idle_count} idle)\n",
        agents.len()
    );
    let rows: Vec<Vec<String>> = agents
        .iter()
        .map(|agent| {
            let location = if !agent.repo.is_empty() {
                agent.repo.clone()
            } else {
                non_empty_or_dash(&agent.worktree).to_string()
            };
            vec![
                agent.id.clone(),
                agent.state.to_string(),
                non_empty_or_dash(&agent.parent).to_string(),
                non_empty_or_dash(&agent.agent_type).to_string(),
                location,
                non_empty_or_dash(&agent.branch).to_string(),
                format_lease_or_idle(agent),
                non_empty_or_dash(&agent.working_on).to_string(),
            ]
        })
        .collect();
    out.push_str(&format_table(
        &[
            "AGENT",
            "STATE",
            "PARENT",
            "KIND",
            "REPO / WORKTREE",
            "BRANCH",
            "LEASE / IDLE",
            "WORKING ON",
        ],
        &rows,
    ));
    out
}

/// Format `clud board release <id>` confirmation text.
pub(crate) fn format_release_message(id: &str, card: &BoardAgentView) -> String {
    if card.worktree.is_empty() && card.cwd.is_empty() {
        format!("[clud] board lease for {id} is idle (no active lease found)")
    } else {
        let loc = if !card.worktree.is_empty() {
            card.worktree.as_str()
        } else {
            card.cwd.as_str()
        };
        format!(
            "[clud] released board lease for {} ({loc}, state: {})",
            card.id, card.state
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Args, Command};

    fn sample_agent(id: &str, parent: &str, state: &str) -> BoardAgentView {
        BoardAgentView {
            id: id.to_string(),
            parent: parent.to_string(),
            cwd: "/work/repo".to_string(),
            worktree: "/work/repo".to_string(),
            agent_type: "claude".to_string(),
            repo: "talos-hq/clud".to_string(),
            branch: "main".to_string(),
            working_on: "implementing feature".to_string(),
            state: state.into(),
            lease_remaining_ms: if state == "active" { 245_000 } else { 0 },
            idle_ms: if state == "active" { 0 } else { 90_000 },
            ..BoardAgentView::default()
        }
    }

    #[test]
    fn parses_board_repos_agents_and_release_cli_args() {
        let repos = Args::try_parse_from([
            "clud",
            "board",
            "repos",
            "--repo",
            "talos-hq/clud",
            "--cwd",
            "/tmp/wt",
            "--active",
            "--json",
        ])
        .expect("parse board repos");
        match repos.command {
            Some(Command::Board(board)) => match board.action {
                BoardSubcommand::Repos {
                    repo,
                    cwd,
                    active,
                    json,
                } => {
                    assert_eq!(repo.as_deref(), Some("talos-hq/clud"));
                    assert_eq!(cwd.as_deref(), Some("/tmp/wt"));
                    assert!(active);
                    assert!(json);
                }
                other => panic!("unexpected subcommand: {other:?}"),
            },
            other => panic!("unexpected command: {other:?}"),
        }

        let agents = Args::try_parse_from([
            "clud",
            "board",
            "agents",
            "--parent",
            "root-1",
            "--repo",
            "talos-hq/clud",
            "--active",
        ])
        .expect("parse board agents");
        match agents.command {
            Some(Command::Board(board)) => match board.action {
                BoardSubcommand::Agents {
                    parent,
                    repo,
                    cwd,
                    active,
                    json,
                } => {
                    assert_eq!(parent.as_deref(), Some("root-1"));
                    assert_eq!(repo.as_deref(), Some("talos-hq/clud"));
                    assert_eq!(cwd, None);
                    assert!(active);
                    assert!(!json);
                }
                other => panic!("unexpected subcommand: {other:?}"),
            },
            other => panic!("unexpected command: {other:?}"),
        }

        let release = Args::try_parse_from(["clud", "board", "release", "agent-a", "--json"])
            .expect("parse board release");
        match release.command {
            Some(Command::Board(board)) => match board.action {
                BoardSubcommand::Release { id, json } => {
                    assert_eq!(id, "agent-a");
                    assert!(json);
                }
                other => panic!("unexpected subcommand: {other:?}"),
            },
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn query_paths_percent_encode_filters_and_active_flag() {
        assert_eq!(build_repos_path(None, None, false), "/v1/board/repos");
        assert_eq!(
            build_repos_path(Some("talos-hq/clud"), Some("/tmp/my repo"), true),
            "/v1/board/repos?repo=talos-hq%2Fclud&cwd=%2Ftmp%2Fmy%20repo&active_only=true"
        );
        assert_eq!(
            build_agents_path(Some("parent/1"), Some("talos-hq/clud"), None, true),
            "/v1/board/agents?parent=parent%2F1&repo=talos-hq%2Fclud&active_only=true"
        );
    }

    #[test]
    fn duration_formatting_covers_seconds_minutes_and_hours() {
        assert_eq!(format_duration_ms(400, true), "1s");
        assert_eq!(format_duration_ms(400, false), "0s");
        assert_eq!(format_duration_ms(125_000, true), "2m 05s");
        assert_eq!(format_duration_ms(3_900_000, false), "1h 05m");
    }

    #[test]
    fn conflict_detection_distinguishes_subagent_family_from_independent_peers() {
        let parent = sample_agent("agent-a", "", "active");
        let child = sample_agent("agent-a/explore-1", "agent-a", "active");
        assert!(!has_worktree_conflict(&[parent.clone(), child.clone()]));

        let peer = sample_agent("agent-b", "", "active");
        assert!(has_worktree_conflict(&[parent.clone(), peer]));

        let idle_peer = sample_agent("agent-b", "", "idle");
        assert!(!has_worktree_conflict(&[parent, idle_peer]));
    }

    #[test]
    fn repos_table_formats_conflict_subagents_and_empty_state() {
        assert_eq!(format_repos_table(&[]), "No repos on the board.\n");

        let parent = sample_agent("agent-a", "", "active");
        let child = sample_agent("agent-a/explore-1", "agent-a", "active");
        let peer = sample_agent("agent-b", "", "active");
        let idle = sample_agent("agent-c", "", "idle");
        let row = BoardRepoOccupancy {
            repo: "talos-hq/clud".to_string(),
            worktree: "/work/repo".to_string(),
            occupied: true,
            active_count: 3,
            idle_count: 1,
            agents: vec![parent, peer, child, idle],
        };
        let rendered = format_repos_table(&[row]);
        assert!(rendered.contains("talos-hq/clud"));
        assert!(rendered.contains("CONFLICT (3 active, 1 idle)"));
        assert!(rendered.contains("-> agent-a/explore-1"));
        assert!(rendered.contains("4m 05s left"));
        assert!(rendered.contains("idle 1m 30s"));
    }

    #[test]
    fn agents_table_and_release_message_format_cleanly() {
        assert_eq!(format_agents_table(&[], 0, 0), "No agents on the board.\n");

        let active = sample_agent("agent-a", "", "active");
        let mut idle = sample_agent("agent-b", "agent-a", "idle");
        idle.working_on = "reviewing".to_string();
        let rendered = format_agents_table(&[active, idle.clone()], 1, 1);
        assert!(rendered.contains("Board agents: 2 total (1 active, 1 idle)"));
        assert!(rendered.contains("agent-a"));
        assert!(rendered.contains("agent-b"));
        assert!(rendered.contains("reviewing"));

        assert_eq!(
            format_release_message("agent-b", &idle),
            "[clud] released board lease for agent-b (/work/repo, state: idle)"
        );
        let missing = BoardAgentView {
            id: "ghost".to_string(),
            state: "idle".into(),
            ..BoardAgentView::default()
        };
        assert_eq!(
            format_release_message("ghost", &missing),
            "[clud] board lease for ghost is idle (no active lease found)"
        );
    }
}
