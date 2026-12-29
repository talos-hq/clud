"""Declarative 3-tier macOS test partition rules split from ci/macos_test_tiers.py."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum


class MatchKind(Enum):
    PREFIX = "prefix"
    SUBSTRING = "substring"


class TestTier(Enum):
    TIER1_DARLING = "tier1_darling"
    TIER2_KVM = "tier2_kvm"
    TIER3_HOST_TOOLS = "tier3_host_tools"


class HarnessKind(Enum):
    PARTITIONED_LIB = "partitioned_lib"
    TIER2_ONLY = "tier2_only"


@dataclass(frozen=True)
class PartitionRule:
    """One explicit rule routing a Darwin kernel-surface test to Tier 2 KVM."""

    pattern: str
    category: str
    rationale: str
    match_kind: MatchKind = MatchKind.PREFIX

    @property
    def reason(self) -> str:
        return self.rationale

    def matches(self, test_name: str) -> bool:
        if self.match_kind is MatchKind.PREFIX:
            prefix = self.pattern.rstrip(":")
            return test_name == prefix or test_name.startswith(f"{prefix}::")
        return self.pattern in test_name.lower()


#: Explicit, documented partition boundary inside library harnesses (`clud`, `tap`).
#: Any unit test matching a rule here executes in Tier 2 (KVM macOS Recovery guest);
#: all remaining library unit tests execute in Tier 1 (Darling on Linux, no Docker/VM).
TIER2_KERNEL_SURFACE_RULES: tuple[PartitionRule, ...] = (
    PartitionRule(
        "platform::unix::remote_shell",
        "pty",
        "real PTY session leader and SIGHUP/SIGTERM handling",
    ),
    PartitionRule(
        "platform::unix::remote_shell_tests",
        "pty",
        "real PTY session leader and SIGHUP/SIGTERM tests",
    ),
    PartitionRule(
        "platform::unix::process_identity_zombie_tests",
        "process_fork",
        "waitid(WNOWAIT) raw fork zombie liveness fixture",
    ),
    PartitionRule(
        "platform::unix::process_scan",
        "macos_kernel",
        "Darwin libproc/sysctl process-table enumeration",
    ),
    PartitionRule(
        "platform::unix::process_tree",
        "process_fork",
        "real forked descendant process-tree teardown",
    ),
    PartitionRule(
        "platform::unix::reaper_facts",
        "process_fork",
        "live process-table and session-group inspection",
    ),
    PartitionRule(
        "platform::unix::startup",
        "signals",
        "SIGTERM/SIGHUP/SIGQUIT signal-handler delivery",
    ),
    PartitionRule(
        "platform::unix::console_echo",
        "pty",
        "termios tcgetattr/tcsetattr PTY echo manipulation",
    ),
    PartitionRule(
        "platform::unix::stdio",
        "macos_kernel",
        "dup2 stderr file-descriptor redirection",
    ),
    PartitionRule(
        "platform::unix::subprocess",
        "process_fork",
        "live subprocess spawn and containment",
    ),
    PartitionRule(
        "platform::unix::runner_execution",
        "process_fork",
        "live runner subprocess execution",
    ),
    PartitionRule(
        "platform::unix::gh_broker",
        "daemon",
        "Unix broker socket readiness",
    ),
    PartitionRule(
        "platform::unix::lokr_session",
        "daemon",
        "session broker IPC socket",
    ),
    PartitionRule(
        "platform::unix::sudo_cache",
        "daemon",
        "sudo broker and TTY state",
    ),
    PartitionRule(
        "platform::unix::sudo_broker",
        "daemon",
        "sudo broker IPC socket",
    ),
    PartitionRule(
        "platform::unix::session_tmp_live",
        "daemon",
        "live session daemon and socket lifecycle",
    ),
    PartitionRule(
        "platform::unix::sync::local_socket",
        "socket",
        "Unix domain socket listener/stream IPC",
    ),
    PartitionRule(
        "platform::unix::shim_main",
        "process_fork",
        "execvp relay execution",
    ),
    PartitionRule(
        "platform::unix::app_dialog",
        "macos_kernel",
        "macOS osascript/AppKit dialog surface",
    ),
    PartitionRule(
        "platform::unix::self_install_activation",
        "process_fork",
        "login shell (zsh/bash) activation probe",
    ),
    PartitionRule(
        "daemon::server",
        "daemon",
        "live daemon server readiness and IPC",
    ),
    PartitionRule(
        "alias_link",
        "macos_kernel",
        "hardlink/mtime syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "codex_auth",
        "socket",
        "loopback TCP listener and Darwin socket options",
    ),
    PartitionRule(
        "codex_bridge",
        "socket",
        "loopback HTTP/TCP proxy server and Darwin socket options",
    ),
    PartitionRule(
        "codex_pipeline",
        "socket",
        "loopback HTTP/TCP pipeline server",
    ),
    PartitionRule(
        "codex_upstream",
        "socket",
        "loopback HTTP/TCP upstream mock server",
    ),
    PartitionRule(
        "cpu_banner",
        "macos_kernel",
        "Darwin libproc process subtree enumeration",
    ),
    PartitionRule(
        "daemon::attach",
        "pty",
        "live daemon PTY attach",
    ),
    PartitionRule(
        "daemon::checkout_claims",
        "daemon",
        "live daemon presence/checkout-claim coordination",
    ),
    PartitionRule(
        "daemon::client",
        "daemon",
        "live daemon client IPC",
    ),
    PartitionRule(
        "daemon::client_tests",
        "daemon",
        "live daemon client IPC tests",
    ),
    PartitionRule(
        "daemon::entry",
        "daemon",
        "daemon process detach and startup",
    ),
    PartitionRule(
        "daemon::entry_tests",
        "daemon",
        "daemon process detach and startup tests",
    ),
    PartitionRule(
        "daemon::foreground_handoff",
        "daemon",
        "daemon foreground process handoff",
    ),
    PartitionRule(
        "daemon::http",
        "daemon",
        "live daemon HTTP and socket server tests",
    ),
    PartitionRule(
        "daemon::http_proc_reap",
        "process_fork",
        "live daemon HTTP process-reap tests",
    ),
    PartitionRule(
        "daemon::http_proc_reap_tests",
        "process_fork",
        "live daemon HTTP process-reap tests",
    ),
    PartitionRule(
        "daemon::login_env",
        "process_fork",
        "login shell environment subprocess probe",
    ),
    PartitionRule(
        "daemon::orphan_census",
        "process_fork",
        "real forked process-group orphan census",
    ),
    PartitionRule(
        "daemon::proc_sampler",
        "macos_kernel",
        "Darwin libproc process sampler",
    ),
    PartitionRule(
        "daemon::proc_sampler_tests",
        "macos_kernel",
        "Darwin libproc process sampler tests",
    ),
    PartitionRule(
        "daemon::process_utils",
        "macos_kernel",
        "Darwin libproc PID identity and liveness probes",
    ),
    PartitionRule(
        "daemon::registry_holder",
        "daemon",
        "daemon registry file locking and process identity",
    ),
    PartitionRule(
        "daemon::rp_broker",
        "daemon",
        "running-process Unix broker socket server",
    ),
    PartitionRule(
        "daemon::session_flags",
        "daemon",
        "live daemon session-flag socket IPC",
    ),
    PartitionRule(
        "daemon::sessions",
        "daemon",
        "live daemon session registry and liveness",
    ),
    PartitionRule(
        "daemon::target_sweep",
        "macos_kernel",
        "Darwin libproc live process scan via gc::process_use (#3508)",
    ),
    PartitionRule(
        "daemon::watch_service",
        "daemon",
        "live daemon watch service threads and IPC",
    ),
    PartitionRule(
        "daemon::worker",
        "daemon",
        "live daemon worker lifecycle",
    ),
    PartitionRule(
        "daemon::worker_registry",
        "daemon",
        "live daemon worker registry and process identity",
    ),
    PartitionRule(
        "daemon::worker_shared",
        "socket",
        "loopback TcpListener and live daemon worker shared state",
    ),
    PartitionRule(
        "daemon::worker_tests",
        "daemon",
        "live daemon worker lifecycle tests",
    ),
    PartitionRule(
        "daemon::worker_wire_io",
        "daemon",
        "live daemon worker wire pipe/socket I/O",
    ),
    PartitionRule(
        "daemon_events",
        "daemon",
        "live daemon event stream and socket IPC",
    ),
    PartitionRule(
        "doctor",
        "daemon",
        "live daemon version mismatch probe",
    ),
    PartitionRule(
        "file_lock",
        "macos_kernel",
        "Darwin flock/fcntl advisory file locking",
    ),
    PartitionRule(
        "foreground_runtime",
        "pty",
        "live foreground PTY and signal runtime",
    ),
    PartitionRule(
        "gc::process_use",
        "macos_kernel",
        "Darwin libproc live process table scan (#3508)",
    ),
    PartitionRule(
        "gc::registry",
        "macos_kernel",
        "multi-threaded SQLite WAL fcntl locking (flaky under Darling)",
    ),
    PartitionRule(
        "gc::session_tmp",
        "macos_kernel",
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "gc::session_tmp_cap",
        "macos_kernel",
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "gc::session_tmp_cap_tests",
        "macos_kernel",
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "gc::session_tmp_ceiling_tests",
        "macos_kernel",
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "gc::session_tmp_continuation",
        "macos_kernel",
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "gc::target_sweep",
        "macos_kernel",
        "Darwin libproc live process scan via gc::process_use (#3508)",
    ),
    PartitionRule(
        "gc::uv_cache",
        "macos_kernel",
        "Darwin libproc live process scan via gc::process_use (#3508)",
    ),
    PartitionRule(
        "gh_broker::client",
        "daemon",
        "Unix gh broker client socket IPC",
    ),
    PartitionRule(
        "gh_broker::service",
        "macos_kernel",
        "multi-threaded SQLite WAL fcntl locking (flaky under Darling)",
    ),
    PartitionRule(
        "gh_broker::store",
        "macos_kernel",
        "multi-threaded SQLite WAL fcntl locking (flaky under Darling)",
    ),
    PartitionRule(
        "grind_directives",
        "macos_kernel",
        "concurrent multi-threaded flock advisory file locking",
    ),
    PartitionRule(
        "grind_facts",
        "macos_kernel",
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "http_client",
        "socket",
        "loopback HTTP/TCP mock server",
    ),
    PartitionRule(
        "job_orphan_reaper",
        "process_fork",
        "live process-group orphan reaper",
    ),
    PartitionRule(
        "loop_artifacts::tests::working_copy_file_copies_to_loop_dir",
        "macos_kernel",
        "fclonefileat/copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "loop_console::tests::broken_stderr_pipe_teardown_paths_do_not_panic_or_crash_3583",
        "signals",
        "subprocess spawn with broken stderr pipe hits SIGPIPE (-13) under Darling (#3583)",
    ),
    PartitionRule(
        "orphan_reaper",
        "process_fork",
        "live process-group orphan reaper",
    ),
    PartitionRule(
        "orphan_reaper_tests",
        "process_fork",
        "live process-group orphan reaper tests",
    ),
    PartitionRule(
        "platform::unix::managed_codex",
        "process_fork",
        "live managed-codex subprocess execution",
    ),
    PartitionRule(
        "platform::unix::nounset",
        "process_fork",
        "live bash nounset subprocess execution",
    ),
    PartitionRule(
        "platform::unix::process_identity",
        "macos_kernel",
        "Darwin libproc process identity probe",
    ),
    PartitionRule(
        "platform::unix::rm_tool",
        "macos_kernel",
        "cross-volume copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "platform::unix::self_install",
        "macos_kernel",
        "hardlink/mtime syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "platform::unix::session",
        "pty",
        "Unix PTY session management",
    ),
    PartitionRule(
        "platform::unix::session_registry",
        "macos_kernel",
        "Darwin libproc live session PID registry",
    ),
    PartitionRule(
        "platform::unix::test_capture",
        "macos_kernel",
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "process_identity",
        "macos_kernel",
        "Darwin libproc process identity probe",
    ),
    PartitionRule(
        "process_scan",
        "macos_kernel",
        "Darwin libproc process table scan",
    ),
    PartitionRule(
        "process_tree",
        "process_fork",
        "real forked descendant process-tree teardown",
    ),
    PartitionRule(
        "provider_auth",
        "socket",
        "loopback HTTP/TCP auth server",
    ),
    PartitionRule(
        "remote_connect::bridge",
        "socket",
        "loopback TCP/TLS bridge server",
    ),
    PartitionRule(
        "remote_connect::leader",
        "socket",
        "loopback TCP/Unix socket leader coordination",
    ),
    PartitionRule(
        "remote_connect::resume",
        "socket",
        "loopback TCP/TLS resume server",
    ),
    PartitionRule(
        "remote_connect::tests::issue_3353_proxy_model_updates_from_hello_and_state_accepted",
        "socket",
        "loopback proxy socket server test",
    ),
    PartitionRule(
        "remote_connect::tests::issue_3353_state_pending_and_control_revoked_and_prompt_mutex",
        "socket",
        "loopback proxy socket server test",
    ),
    PartitionRule(
        "remote_connect::tls",
        "socket",
        "loopback TLS socket server tests",
    ),
    PartitionRule(
        "remote_connect::tls_tests",
        "socket",
        "loopback TLS socket server tests",
    ),
    PartitionRule(
        "remote_connect::transport",
        "socket",
        "loopback TCP/TLS transport tests",
    ),
    PartitionRule(
        "resurrect",
        "macos_kernel",
        "multi-threaded SQLite WAL fcntl restore storm (flaky under Darling)",
    ),
    PartitionRule(
        "runner_execution",
        "process_fork",
        "live runner subprocess execution",
    ),
    PartitionRule(
        "runtime_cache",
        "macos_kernel",
        "fclonefileat/copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "secret_prompt::lokr",
        "daemon",
        "Unix lokr secret-broker socket IPC",
    ),
    PartitionRule(
        "secret_prompt::sudo",
        "daemon",
        "Unix sudo secret-broker socket IPC",
    ),
    PartitionRule(
        "serve_transport",
        "socket",
        "loopback HTTP/socket transport server",
    ),
    PartitionRule(
        "session::interrupt",
        "signals",
        "real signal interrupt delivery",
    ),
    PartitionRule(
        "session_registry",
        "macos_kernel",
        "Darwin libproc live session PID registry",
    ),
    PartitionRule(
        "shell::completion_guard",
        "pty",
        "PTY/terminal completion guard",
    ),
    PartitionRule(
        "shim_install",
        "macos_kernel",
        "hardlink/mtime syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "soul::cache",
        "macos_kernel",
        "fclonefileat/copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "soul::tests",
        "macos_kernel",
        "fclonefileat/copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "sqlite_open",
        "macos_kernel",
        "multi-threaded SQLite WAL fcntl locking (flaky under Darling)",
    ),
    PartitionRule(
        "sync::tests",
        "socket",
        "Unix local socket sync IPC tests",
    ),
    PartitionRule(
        "toast::statusline",
        "macos_kernel",
        "Darwin libproc live owner PID liveness checks",
    ),
    PartitionRule(
        "trash",
        "macos_kernel",
        "cross-volume copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "version_dir",
        "macos_kernel",
        "copyfile executable alias syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "voice::transcriber",
        "signals",
        "child abort()/SIGABRT crash reporting test",
    ),
    PartitionRule(
        "xai_auth",
        "socket",
        "loopback HTTP/TCP auth server",
    ),
    PartitionRule(
        "wedge_watchdog",
        "process_fork",
        "live child timeout and SIGTERM/SIGKILL watchdog",
    ),
    PartitionRule(
        "block_bad_cmd_self_kill",
        "signals",
        "self-kill signal delivery",
    ),
    PartitionRule(
        "block_bad_cmd_self_kill_tests",
        "signals",
        "self-kill signal delivery tests",
    ),
    PartitionRule(
        "remote_connect::terminal",
        "pty",
        "terminal raw-mode / PTY handling",
    ),
    PartitionRule(
        "selector::",
        "pty",
        "inline TTY raw-mode selector",
    ),
    PartitionRule(
        "tool_run",
        "process_fork",
        "tool runner subprocess execution and flock lock files",
    ),
    PartitionRule(
        "tool_run_tests",
        "process_fork",
        "live tool subprocess spawning",
    ),
    PartitionRule(
        "codesign",
        "macos_kernel",
        "Apple codesign kernel/tool surface",
        match_kind=MatchKind.SUBSTRING,
    ),
    PartitionRule(
        "launchd",
        "macos_kernel",
        "Darwin launchd service surface",
        match_kind=MatchKind.SUBSTRING,
    ),
    PartitionRule(
        "launchctl",
        "macos_kernel",
        "Darwin launchctl service surface",
        match_kind=MatchKind.SUBSTRING,
    ),
    PartitionRule(
        "kqueue",
        "macos_kernel",
        "Darwin kqueue kernel event queue",
        match_kind=MatchKind.SUBSTRING,
    ),
)


#: Explicit, documented boundary for tests requiring external host CLI tools
#: (`git`, Python 3) that exist neither in Darling (stub `xcrun` + Python 2.7)
#: nor in minimal macOS Recovery. These run natively on `test-macos-arm`
#: (`macos-15`) plus all Linux and Windows CI lanes.
TIER3_HOST_TOOL_RULES: tuple[PartitionRule, ...] = (
    PartitionRule(
        "antigravity_cli::mcp::tests::apply_soul_materializes_rules_and_session_skills_in_temp_overlay",
        "host_tool",
        "soul bundle resolution requiring native macOS host tooling",
    ),
    PartitionRule(
        "antigravity_cli::mcp::tests::external_soul_skill_cannot_overwrite_bundled_skill_case_insensitively",
        "host_tool",
        "soul bundle resolution requiring native macOS host tooling",
    ),
    PartitionRule(
        "block_bad_cmd::block_bad_cmd_stale_upstream",
        "host_tool",
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "block_bad_cmd::tests::antigravity_scanner_enforces_pre_and_post_tool_use_contracts",
        "host_tool",
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "claude_worktree_hook",
        "host_tool",
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "clud_hooks_run",
        "host_tool",
        "invokes Python 3 hook script absent from Darling (Python 2.7) and Recovery",
    ),
    PartitionRule(
        "daemon::gc_service",
        "host_tool",
        "invokes real `git` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "gate::tests",
        "host_tool",
        "invokes Python 3 fixture script absent from Darling (Python 2.7) and Recovery",
    ),
    PartitionRule(
        "gc::session_tmp_continuation::tests::fresh_direct_child_is_sized_and_reported_without_deletion",
        "host_tool",
        "allocates a multi-GiB sparse file exceeding macOS Recovery RAM disk",
    ),
    PartitionRule(
        "gc::worktree_registrations",
        "host_tool",
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "platform::unix::self_install::tests::a_world_writable_ancestor_is_rejected_with_the_chmod_to_run",
        "host_tool",
        "requires non-root uid and non-01777 home absent from macOS Recovery",
    ),
    PartitionRule(
        "platform::unix::self_install::tests::launcher_link_rejects_missing_targets_and_writable_target_directories",
        "host_tool",
        "requires non-root uid and non-01777 home absent from macOS Recovery",
    ),
    PartitionRule(
        "platform::unix::self_install::tests::owned_launcher_is_allowed_but_symlink_backup_is_rejected",
        "host_tool",
        "requires non-root uid and non-01777 home absent from macOS Recovery",
    ),
    PartitionRule(
        "rm_tool::tests",
        "host_tool",
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "worktrees::worktrees_verdict",
        "host_tool",
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
)
