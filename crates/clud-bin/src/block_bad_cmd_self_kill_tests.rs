//! talos-hq/clud#3188: refuse commands that kill an ancestor of this session
//! or the user's hosting terminal.

use super::block_bad_cmd_self_kill::{
    build_protected_set, finding_for_script, format_denial, HostEnvHints, ProcessInfo,
    ProtectedSet, SELF_KILL_RULE_ID,
};
use super::tests::temp_env;
use super::*;

fn proc_row(pid: u32, parent_pid: Option<u32>, name: &str, start_time: u64) -> ProcessInfo {
    ProcessInfo {
        pid,
        parent_pid,
        name: name.into(),
        start_time,
    }
}

/// Direct PPID chain mirroring `JVLJJ-567VW` under native/direct Konsole.
fn jvljj_direct_konsole_table() -> Vec<ProcessInfo> {
    vec![
        proc_row(1, None, "systemd", 1),
        proc_row(270016, Some(1), "konsole", 1000),
        proc_row(270050, Some(270016), "bash", 1001),
        proc_row(270700, Some(270050), "clud-remote", 1040),
        proc_row(270761, Some(270700), "clud-remote-shell", 1045),
        proc_row(270765, Some(270761), "sh", 1046),
        proc_row(271000, Some(270765), "clud", 1060),
        proc_row(271100, Some(271000), "claude", 1062),
        proc_row(271500, Some(271100), "clud-cmd-scan", 1090),
        // Newly spawned Konsole windows created by the agent after session start.
        proc_row(278631, Some(1), "konsole", 1500),
        proc_row(282893, Some(1), "konsole", 1550),
    ]
}

/// Flatpak `flatpak-spawn --host` chain mirroring `JVLJJ-567VW` when
/// `konsole` (270016) is outside the host PPID tree behind `flatpak-session-helper`.
fn jvljj_flatpak_konsole_table() -> Vec<ProcessInfo> {
    vec![
        proc_row(1, None, "systemd", 1),
        proc_row(900, Some(1), "flatpak-session-helper", 50),
        proc_row(270016, Some(1), "konsole", 1000),
        proc_row(270050, Some(900), "bash", 1001),
        proc_row(270700, Some(270050), "clud-remote", 1040),
        proc_row(270761, Some(270700), "clud-remote-shell", 1045),
        proc_row(270765, Some(270761), "sh", 1046),
        proc_row(271000, Some(270765), "clud", 1060),
        proc_row(271100, Some(271000), "claude", 1062),
        proc_row(271500, Some(271100), "clud-cmd-scan", 1090),
        // Spawned later by the agent: start_time > anchor (1001).
        proc_row(278631, Some(1), "konsole", 1500),
        proc_row(282893, Some(1), "konsole", 1550),
    ]
}

fn check_with(command: &str, dialect: ShellDialect, protected: &ProtectedSet) -> Option<String> {
    let script = parse_command(command, dialect, None);
    finding_for_script(&script, protected).map(|v| format_denial(&v, protected))
}

#[test]
fn reproduces_jvljj_direct_konsole_kill_and_allows_child_only() {
    let protected = build_protected_set(
        271500,
        &jvljj_direct_konsole_table(),
        &HostEnvHints::default(),
    );
    assert!(protected.in_remote_session);
    assert!(protected.pids.contains_key(&270016));
    assert!(!protected.pids.contains_key(&282893));

    // Exact JVLJJ-567VW compound command must be blocked.
    let jvljj_cmd = "kill 270016 282893 2>/dev/null; sleep 1; ps -o pid,args -p 270016,278631,282893 2>/dev/null; flatpak ps | grep konsole";
    let reason = check_with(jvljj_cmd, ShellDialect::Posix, &protected)
        .expect("JVLJJ-567VW kill of host Konsole 270016 must be denied");
    assert!(reason.contains("[kill-session-ancestor]"), "{reason}");
    assert!(reason.contains("270016"), "{reason}");
    assert!(reason.contains("konsole"), "{reason}");
    assert!(reason.contains("clud remote connect"), "{reason}");

    // Targeting only the agent-spawned window 282893 stays allowed.
    assert!(
        check_with("kill 282893 2>/dev/null", ShellDialect::Posix, &protected).is_none(),
        "killing unrelated child Konsole 282893 should be allowed"
    );
}

#[test]
fn reproduces_jvljj_flatpak_spawn_host_konsole_via_env_and_start_time() {
    let hints = HostEnvHints {
        remote_client_pid: Some(270700),
        konsole_active: true,
        // Flatpak PID namespace reports pid=2 inside sandbox, NOT host 270016.
        konsole_dbus_service: Some("org.kde.konsole-2".into()),
        ..HostEnvHints::default()
    };
    let protected = build_protected_set(271500, &jvljj_flatpak_konsole_table(), &hints);
    assert!(protected.in_remote_session);
    assert!(
        protected.pids.contains_key(&270016),
        "pre-existing host Konsole 270016 must be protected even behind flatpak-spawn"
    );
    assert!(
        !protected.pids.contains_key(&282893),
        "post-session Konsole 282893 must remain killable"
    );
    assert!(
        !protected.pids.contains_key(&2),
        "sandbox-namespaced PID 2 must not be trusted when PID 2 is not konsole"
    );

    let jvljj_cmd = "kill 270016 282893 2>/dev/null; sleep 1";
    let reason = check_with(jvljj_cmd, ShellDialect::Posix, &protected)
        .expect("Flatpak host Konsole 270016 must be blocked");
    assert!(reason.contains("270016"), "{reason}");

    assert!(
        check_with("kill 282893", ShellDialect::Posix, &protected).is_none(),
        "killing post-session Konsole 282893 alone must be allowed"
    );

    let flatpak_reason = check_with(
        "flatpak kill org.kde.konsole",
        ShellDialect::Posix,
        &protected,
    )
    .expect("flatpak kill of hosting Konsole app must be blocked");
    assert!(
        flatpak_reason.contains("org.kde.konsole"),
        "{flatpak_reason}"
    );
    assert!(
        check_with(
            "flatpak kill org.mozilla.firefox",
            ShellDialect::Posix,
            &protected
        )
        .is_none(),
        "flatpak kill of unrelated app must stay allowed"
    );
}

#[test]
fn blocks_posix_kill_broadcasts_pgids_and_wrappers() {
    let protected = build_protected_set(
        271500,
        &jvljj_direct_konsole_table(),
        &HostEnvHints::default(),
    );

    for command in [
        "kill 0",
        "kill -9 0",
        "kill -TERM 0",
        "kill -9 -1",
        "kill -TERM -1",
        "kill -- -1",
        "kill -s KILL -1",
        "kill -TERM -270761",
        "kill -9 -270016",
        "kill -- -270700",
        "/bin/kill -9 270761",
        "env kill -TERM 271100",
        "command kill 271000",
        "builtin kill -9 270050",
        "sudo kill -9 270016",
        "kill $$",
        "kill -9 $PPID",
    ] {
        let reason = check_with(command, ShellDialect::Posix, &protected)
            .unwrap_or_else(|| panic!("{command} should be denied"));
        assert!(
            reason.contains("[kill-session-ancestor]"),
            "{command}: {reason}"
        );
    }
}

#[test]
fn allows_liveness_probes_signal_lists_and_unrelated_pids() {
    let protected = build_protected_set(
        271500,
        &jvljj_direct_konsole_table(),
        &HostEnvHints::default(),
    );

    for command in [
        "kill -0 270016",
        "kill -s 0 270016",
        "kill --signal=0 270761",
        "kill -l",
        "kill -L",
        "kill --list",
        "kill -p 270016",
        "kill 282893",
        "kill -9 282893",
        "kill -1 282893", // -1 is SIGHUP, NOT broadcast target -1!
        "kill -TERM -282893",
        "echo kill 270016",
    ] {
        assert!(
            check_with(command, ShellDialect::Posix, &protected).is_none(),
            "{command} should be allowed"
        );
    }
}

#[test]
fn blocks_pkill_and_killall_matching_ancestors_without_blocking_unrelated() {
    let protected = build_protected_set(
        271500,
        &jvljj_direct_konsole_table(),
        &HostEnvHints::default(),
    );

    for command in [
        "killall konsole",
        "killall -9 clud",
        "killall bash",
        "pkill konsole",
        "pkill -9 claude",
        "pkill -x clud-remote",
        "pkill -f konsole",
        "pkill -f clud-remote",
        "pkill -s 270761",
        "pkill -g 270016",
        "pkill --session=270761",
        "pkill 'foo|konsole'",
    ] {
        let reason = check_with(command, ShellDialect::Posix, &protected)
            .unwrap_or_else(|| panic!("{command} should be denied"));
        assert!(
            reason.contains("[kill-session-ancestor]"),
            "{command}: {reason}"
        );
    }

    for command in [
        "killall -0 konsole",
        "killall -l",
        "killall firefox",
        "pkill -0 konsole",
        "pkill -f 'hermes setup'",
        "pkill -f 'my-dev-server.py'",
        "pkill -x worker",
    ] {
        assert!(
            check_with(command, ShellDialect::Posix, &protected).is_none(),
            "{command} should be allowed"
        );
    }
}

#[test]
fn blocks_windows_taskkill_and_powershell_stop_process() {
    let table = vec![
        proc_row(500, None, "WindowsTerminal.exe", 1000),
        proc_row(510, Some(500), "pwsh.exe", 1005),
        proc_row(520, Some(510), "clud.exe", 1010),
        proc_row(530, Some(520), "claude.exe", 1015),
        proc_row(540, Some(530), "clud-cmd-scan.exe", 1020),
        proc_row(9999, Some(530), "notepad.exe", 1500),
    ];
    let protected = build_protected_set(540, &table, &HostEnvHints::default());

    for (cmd, dialect) in [
        ("taskkill /F /PID 500", ShellDialect::Cmd),
        ("taskkill /PID:520 /T", ShellDialect::Cmd),
        ("taskkill /F /IM WindowsTerminal.exe", ShellDialect::Cmd),
        ("taskkill /IM clud.exe", ShellDialect::Cmd),
        ("Stop-Process -Id 500 -Force", ShellDialect::PowerShell),
        ("Stop-Process -Id 9999,520 -Force", ShellDialect::PowerShell),
        (
            "Stop-Process -Name WindowsTerminal -Force",
            ShellDialect::PowerShell,
        ),
        ("spps -Name claude", ShellDialect::PowerShell),
        ("kill -Id 510 -Force", ShellDialect::PowerShell),
    ] {
        let reason = check_with(cmd, dialect, &protected)
            .unwrap_or_else(|| panic!("{cmd} should be denied"));
        assert!(
            reason.contains("[kill-session-ancestor]"),
            "{cmd}: {reason}"
        );
    }

    for (cmd, dialect) in [
        ("taskkill /F /PID 9999", ShellDialect::Cmd),
        ("taskkill /F /IM notepad.exe", ShellDialect::Cmd),
        ("Stop-Process -Id 9999 -Force", ShellDialect::PowerShell),
        (
            "Stop-Process -Name notepad -Force",
            ShellDialect::PowerShell,
        ),
    ] {
        assert!(
            check_with(cmd, dialect, &protected).is_none(),
            "{cmd} should be allowed"
        );
    }
}

#[test]
fn live_evaluate_command_blocks_killing_own_self_and_parent_and_honors_override() {
    let self_pid = std::process::id();
    let kill_self = format!("kill {self_pid}");
    let mut blocked = None;
    temp_env(BAD_CMD_OVERRIDE_ENV, "unrelated-rule:reason", || {
        blocked = evaluate_command(&kill_self, None, false, &[]).reason;
    });
    let reason = blocked.expect("evaluate_command must block killing our own live process");
    assert!(reason.contains("[kill-session-ancestor]"), "{reason}");
    assert!(reason.contains(&self_pid.to_string()), "{reason}");

    // Live parent PID (when present and > 1) must also be blocked.
    let snapshot = crate::process_tree::TopologySnapshot::capture();
    if let Some(&parent_pid) = snapshot.parent_map().get(&self_pid) {
        if parent_pid > 1 {
            let kill_parent = format!("kill {parent_pid} 99999999 2>/dev/null; sleep 1");
            let mut parent_blocked = None;
            temp_env(BAD_CMD_OVERRIDE_ENV, "unrelated-rule:reason", || {
                parent_blocked = evaluate_command(&kill_parent, None, false, &[]).reason;
            });
            let reason = parent_blocked.expect("evaluate_command must block killing live parent");
            assert!(reason.contains(&parent_pid.to_string()), "{reason}");
        }
    }

    // Real-env audited override must bypass and log acceptance.
    let override_val = format!("{SELF_KILL_RULE_ID}:intentional test teardown");
    let mut eval = CommandEvaluation::default();
    temp_env(BAD_CMD_OVERRIDE_ENV, &override_val, || {
        eval = evaluate_command(&kill_self, None, false, &[]);
    });
    assert!(
        eval.reason.is_none(),
        "override should allow kill_self: {:?}",
        eval.reason
    );
    assert!(
        eval.log_messages
            .iter()
            .any(|m| m.contains("BAD_CMD_OVERRIDE accepted") && m.contains(SELF_KILL_RULE_ID)),
        "expected override log message, got {:?}",
        eval.log_messages
    );
}
