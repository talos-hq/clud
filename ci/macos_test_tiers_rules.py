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


class TestSurface(Enum):
    """What a rule's tests touch that Tier 1 cannot provide."""

    DAEMON = "daemon"
    HOST_TOOL = "host_tool"
    MACOS_KERNEL = "macos_kernel"
    PROCESS_FORK = "process_fork"
    PTY = "pty"
    SIGNALS = "signals"
    SOCKET = "socket"

    def to_wire(self) -> str:
        return self.value


@dataclass(frozen=True)
class PartitionRule:
    """One explicit rule routing a Darwin kernel-surface test to Tier 2 KVM."""

    pattern: str
    surface: TestSurface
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
        TestSurface.PTY,
        "real PTY session leader and SIGHUP/SIGTERM handling",
    ),
    PartitionRule(
        "platform::unix::remote_shell_tests",
        TestSurface.PTY,
        "real PTY session leader and SIGHUP/SIGTERM tests",
    ),
    PartitionRule(
        "platform::unix::process_identity_zombie_tests",
        TestSurface.PROCESS_FORK,
        "waitid(WNOWAIT) raw fork zombie liveness fixture",
    ),
    PartitionRule(
        "platform::unix::process_scan",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc/sysctl process-table enumeration",
    ),
    PartitionRule(
        "platform::unix::process_tree",
        TestSurface.PROCESS_FORK,
        "real forked descendant process-tree teardown",
    ),
    PartitionRule(
        "platform::unix::reaper_facts",
        TestSurface.PROCESS_FORK,
        "live process-table and session-group inspection",
    ),
    PartitionRule(
        "platform::unix::startup",
        TestSurface.SIGNALS,
        "SIGTERM/SIGHUP/SIGQUIT signal-handler delivery",
    ),
    PartitionRule(
        "platform::unix::console_echo",
        TestSurface.PTY,
        "termios tcgetattr/tcsetattr PTY echo manipulation",
    ),
    PartitionRule(
        "platform::unix::stdio",
        TestSurface.MACOS_KERNEL,
        "dup2 stderr file-descriptor redirection",
    ),
    PartitionRule(
        "platform::unix::subprocess",
        TestSurface.PROCESS_FORK,
        "live subprocess spawn and containment",
    ),
    PartitionRule(
        "platform::unix::runner_execution",
        TestSurface.PROCESS_FORK,
        "live runner subprocess execution",
    ),
    PartitionRule(
        "platform::unix::gh_broker",
        TestSurface.DAEMON,
        "Unix broker socket readiness",
    ),
    PartitionRule(
        "platform::unix::lokr_session",
        TestSurface.DAEMON,
        "session broker IPC socket",
    ),
    PartitionRule(
        "platform::unix::sudo_cache",
        TestSurface.DAEMON,
        "sudo broker and TTY state",
    ),
    PartitionRule(
        "platform::unix::sudo_broker",
        TestSurface.DAEMON,
        "sudo broker IPC socket",
    ),
    PartitionRule(
        "platform::unix::session_tmp_live",
        TestSurface.DAEMON,
        "live session daemon and socket lifecycle",
    ),
    PartitionRule(
        "platform::unix::sync::local_socket",
        TestSurface.SOCKET,
        "Unix domain socket listener/stream IPC",
    ),
    PartitionRule(
        "platform::unix::shim_main",
        TestSurface.PROCESS_FORK,
        "execvp relay execution",
    ),
    PartitionRule(
        "platform::unix::app_dialog",
        TestSurface.MACOS_KERNEL,
        "macOS osascript/AppKit dialog surface",
    ),
    PartitionRule(
        "platform::unix::self_install_activation",
        TestSurface.PROCESS_FORK,
        "login shell (zsh/bash) activation probe",
    ),
    PartitionRule(
        "daemon::server",
        TestSurface.DAEMON,
        "live daemon server readiness and IPC",
    ),
    PartitionRule(
        "alias_link",
        TestSurface.MACOS_KERNEL,
        "hardlink/mtime syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "codex_auth",
        TestSurface.SOCKET,
        "loopback TCP listener and Darwin socket options",
    ),
    PartitionRule(
        "codex_bridge",
        TestSurface.SOCKET,
        "loopback HTTP/TCP proxy server and Darwin socket options",
    ),
    PartitionRule(
        "codex_pipeline",
        TestSurface.SOCKET,
        "loopback HTTP/TCP pipeline server",
    ),
    PartitionRule(
        "codex_upstream",
        TestSurface.SOCKET,
        "loopback HTTP/TCP upstream mock server",
    ),
    PartitionRule(
        "cpu_banner",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc process subtree enumeration",
    ),
    PartitionRule(
        "daemon::attach",
        TestSurface.PTY,
        "live daemon PTY attach",
    ),
    PartitionRule(
        "daemon::checkout_claims",
        TestSurface.DAEMON,
        "live daemon presence/checkout-claim coordination",
    ),
    PartitionRule(
        "daemon::client",
        TestSurface.DAEMON,
        "live daemon client IPC",
    ),
    PartitionRule(
        "daemon::client_tests",
        TestSurface.DAEMON,
        "live daemon client IPC tests",
    ),
    PartitionRule(
        "daemon::entry",
        TestSurface.DAEMON,
        "daemon process detach and startup",
    ),
    PartitionRule(
        "daemon::entry_tests",
        TestSurface.DAEMON,
        "daemon process detach and startup tests",
    ),
    PartitionRule(
        "daemon::foreground_handoff",
        TestSurface.DAEMON,
        "daemon foreground process handoff",
    ),
    PartitionRule(
        "daemon::http",
        TestSurface.DAEMON,
        "live daemon HTTP and socket server tests",
    ),
    PartitionRule(
        "daemon::http_proc_reap",
        TestSurface.PROCESS_FORK,
        "live daemon HTTP process-reap tests",
    ),
    PartitionRule(
        "daemon::http_proc_reap_tests",
        TestSurface.PROCESS_FORK,
        "live daemon HTTP process-reap tests",
    ),
    PartitionRule(
        "daemon::login_env",
        TestSurface.PROCESS_FORK,
        "login shell environment subprocess probe",
    ),
    PartitionRule(
        "daemon::orphan_census",
        TestSurface.PROCESS_FORK,
        "real forked process-group orphan census",
    ),
    PartitionRule(
        "daemon::proc_sampler",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc process sampler",
    ),
    PartitionRule(
        "daemon::proc_sampler_tests",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc process sampler tests",
    ),
    PartitionRule(
        "daemon::process_utils",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc PID identity and liveness probes",
    ),
    PartitionRule(
        "daemon::registry_holder",
        TestSurface.DAEMON,
        "daemon registry file locking and process identity",
    ),
    PartitionRule(
        "daemon::rp_broker",
        TestSurface.DAEMON,
        "running-process Unix broker socket server",
    ),
    PartitionRule(
        "daemon::session_flags",
        TestSurface.DAEMON,
        "live daemon session-flag socket IPC",
    ),
    PartitionRule(
        "daemon::sessions",
        TestSurface.DAEMON,
        "live daemon session registry and liveness",
    ),
    PartitionRule(
        "daemon::target_sweep",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc live process scan via gc::process_use (#3508)",
    ),
    PartitionRule(
        "daemon::watch_service",
        TestSurface.DAEMON,
        "live daemon watch service threads and IPC",
    ),
    PartitionRule(
        "daemon::worker",
        TestSurface.DAEMON,
        "live daemon worker lifecycle",
    ),
    PartitionRule(
        "daemon::worker_registry",
        TestSurface.DAEMON,
        "live daemon worker registry and process identity",
    ),
    PartitionRule(
        "daemon::worker_shared",
        TestSurface.SOCKET,
        "loopback TcpListener and live daemon worker shared state",
    ),
    PartitionRule(
        "daemon::worker_tests",
        TestSurface.DAEMON,
        "live daemon worker lifecycle tests",
    ),
    PartitionRule(
        "daemon::worker_wire_io",
        TestSurface.DAEMON,
        "live daemon worker wire pipe/socket I/O",
    ),
    PartitionRule(
        "daemon_events",
        TestSurface.DAEMON,
        "live daemon event stream and socket IPC",
    ),
    PartitionRule(
        "doctor",
        TestSurface.DAEMON,
        "live daemon version mismatch probe",
    ),
    PartitionRule(
        "file_lock",
        TestSurface.MACOS_KERNEL,
        "Darwin flock/fcntl advisory file locking",
    ),
    PartitionRule(
        "foreground_runtime",
        TestSurface.PTY,
        "live foreground PTY and signal runtime",
    ),
    PartitionRule(
        "gc::process_use",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc live process table scan (#3508)",
    ),
    PartitionRule(
        "gc::registry",
        TestSurface.MACOS_KERNEL,
        "multi-threaded SQLite WAL fcntl locking (flaky under Darling)",
    ),
    PartitionRule(
        "gc::session_tmp",
        TestSurface.MACOS_KERNEL,
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "gc::session_tmp_cap",
        TestSurface.MACOS_KERNEL,
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "gc::session_tmp_cap_tests",
        TestSurface.MACOS_KERNEL,
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "gc::session_tmp_ceiling_tests",
        TestSurface.MACOS_KERNEL,
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "gc::session_tmp_continuation",
        TestSurface.MACOS_KERNEL,
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "gc::target_sweep",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc live process scan via gc::process_use (#3508)",
    ),
    PartitionRule(
        "gc::uv_cache",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc live process scan via gc::process_use (#3508)",
    ),
    PartitionRule(
        "gh_broker::client",
        TestSurface.DAEMON,
        "Unix gh broker client socket IPC",
    ),
    PartitionRule(
        "gh_broker::service",
        TestSurface.MACOS_KERNEL,
        "multi-threaded SQLite WAL fcntl locking (flaky under Darling)",
    ),
    PartitionRule(
        "gh_broker::store",
        TestSurface.MACOS_KERNEL,
        "multi-threaded SQLite WAL fcntl locking (flaky under Darling)",
    ),
    PartitionRule(
        "grind_directives",
        TestSurface.MACOS_KERNEL,
        "concurrent multi-threaded flock advisory file locking",
    ),
    PartitionRule(
        "grind_facts",
        TestSurface.MACOS_KERNEL,
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "http_client",
        TestSurface.SOCKET,
        "loopback HTTP/TCP mock server",
    ),
    PartitionRule(
        "job_orphan_reaper",
        TestSurface.PROCESS_FORK,
        "live process-group orphan reaper",
    ),
    PartitionRule(
        "loop_artifacts::tests::working_copy_file_copies_to_loop_dir",
        TestSurface.MACOS_KERNEL,
        "fclonefileat/copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "loop_console::tests::broken_stderr_pipe_teardown_paths_do_not_panic_or_crash_3583",
        TestSurface.SIGNALS,
        "subprocess spawn with broken stderr pipe hits SIGPIPE (-13) under Darling (#3583)",
    ),
    PartitionRule(
        "orphan_reaper",
        TestSurface.PROCESS_FORK,
        "live process-group orphan reaper",
    ),
    PartitionRule(
        "orphan_reaper_tests",
        TestSurface.PROCESS_FORK,
        "live process-group orphan reaper tests",
    ),
    PartitionRule(
        "platform::unix::managed_codex",
        TestSurface.PROCESS_FORK,
        "live managed-codex subprocess execution",
    ),
    PartitionRule(
        "platform::unix::nounset",
        TestSurface.PROCESS_FORK,
        "live bash nounset subprocess execution",
    ),
    PartitionRule(
        "platform::unix::process_identity",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc process identity probe",
    ),
    PartitionRule(
        "platform::unix::rm_tool",
        TestSurface.MACOS_KERNEL,
        "cross-volume copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "platform::unix::self_install",
        TestSurface.MACOS_KERNEL,
        "hardlink/mtime syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "platform::unix::session",
        TestSurface.PTY,
        "Unix PTY session management",
    ),
    PartitionRule(
        "platform::unix::session_registry",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc live session PID registry",
    ),
    PartitionRule(
        "platform::unix::test_capture",
        TestSurface.MACOS_KERNEL,
        "mtime/set_times syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "process_identity",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc process identity probe",
    ),
    PartitionRule(
        "process_scan",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc process table scan",
    ),
    PartitionRule(
        "process_tree",
        TestSurface.PROCESS_FORK,
        "real forked descendant process-tree teardown",
    ),
    PartitionRule(
        "provider_auth",
        TestSurface.SOCKET,
        "loopback HTTP/TCP auth server",
    ),
    PartitionRule(
        "remote_connect::bridge",
        TestSurface.SOCKET,
        "loopback TCP/TLS bridge server",
    ),
    PartitionRule(
        "remote_connect::leader",
        TestSurface.SOCKET,
        "loopback TCP/Unix socket leader coordination",
    ),
    PartitionRule(
        "remote_connect::resume",
        TestSurface.SOCKET,
        "loopback TCP/TLS resume server",
    ),
    PartitionRule(
        "remote_connect::tests::issue_3353_proxy_model_updates_from_hello_and_state_accepted",
        TestSurface.SOCKET,
        "loopback proxy socket server test",
    ),
    PartitionRule(
        "remote_connect::tests::issue_3353_state_pending_and_control_revoked_and_prompt_mutex",
        TestSurface.SOCKET,
        "loopback proxy socket server test",
    ),
    PartitionRule(
        "remote_connect::tls",
        TestSurface.SOCKET,
        "loopback TLS socket server tests",
    ),
    PartitionRule(
        "remote_connect::tls_tests",
        TestSurface.SOCKET,
        "loopback TLS socket server tests",
    ),
    PartitionRule(
        "remote_connect::transport",
        TestSurface.SOCKET,
        "loopback TCP/TLS transport tests",
    ),
    PartitionRule(
        "resurrect",
        TestSurface.MACOS_KERNEL,
        "multi-threaded SQLite WAL fcntl restore storm (flaky under Darling)",
    ),
    PartitionRule(
        "runner_execution",
        TestSurface.PROCESS_FORK,
        "live runner subprocess execution",
    ),
    PartitionRule(
        "runtime_cache",
        TestSurface.MACOS_KERNEL,
        "fclonefileat/copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "secret_prompt::lokr",
        TestSurface.DAEMON,
        "Unix lokr secret-broker socket IPC",
    ),
    PartitionRule(
        "secret_prompt::sudo",
        TestSurface.DAEMON,
        "Unix sudo secret-broker socket IPC",
    ),
    PartitionRule(
        "serve_transport",
        TestSurface.SOCKET,
        "loopback HTTP/socket transport server",
    ),
    PartitionRule(
        "session::interrupt",
        TestSurface.SIGNALS,
        "real signal interrupt delivery",
    ),
    PartitionRule(
        "session_registry",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc live session PID registry",
    ),
    PartitionRule(
        "shell::completion_guard",
        TestSurface.PTY,
        "PTY/terminal completion guard",
    ),
    PartitionRule(
        "shim_install",
        TestSurface.MACOS_KERNEL,
        "hardlink/mtime syscalls (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "soul::cache",
        TestSurface.MACOS_KERNEL,
        "fclonefileat/copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "soul::tests",
        TestSurface.MACOS_KERNEL,
        "fclonefileat/copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "sqlite_open",
        TestSurface.MACOS_KERNEL,
        "multi-threaded SQLite WAL fcntl locking (flaky under Darling)",
    ),
    PartitionRule(
        "sync::tests",
        TestSurface.SOCKET,
        "Unix local socket sync IPC tests",
    ),
    PartitionRule(
        "toast::statusline",
        TestSurface.MACOS_KERNEL,
        "Darwin libproc live owner PID liveness checks",
    ),
    PartitionRule(
        "trash",
        TestSurface.MACOS_KERNEL,
        "cross-volume copyfile syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "version_dir",
        TestSurface.MACOS_KERNEL,
        "copyfile executable alias syscall (ENOSYS on Darling overlayfs)",
    ),
    PartitionRule(
        "voice::transcriber",
        TestSurface.SIGNALS,
        "child abort()/SIGABRT crash reporting test",
    ),
    PartitionRule(
        "xai_auth",
        TestSurface.SOCKET,
        "loopback HTTP/TCP auth server",
    ),
    PartitionRule(
        "wedge_watchdog",
        TestSurface.PROCESS_FORK,
        "live child timeout and SIGTERM/SIGKILL watchdog",
    ),
    PartitionRule(
        "block_bad_cmd_self_kill",
        TestSurface.SIGNALS,
        "self-kill signal delivery",
    ),
    PartitionRule(
        "block_bad_cmd_self_kill_tests",
        TestSurface.SIGNALS,
        "self-kill signal delivery tests",
    ),
    PartitionRule(
        "remote_connect::terminal",
        TestSurface.PTY,
        "terminal raw-mode / PTY handling",
    ),
    PartitionRule(
        "selector::",
        TestSurface.PTY,
        "inline TTY raw-mode selector",
    ),
    PartitionRule(
        "tool_run",
        TestSurface.PROCESS_FORK,
        "tool runner subprocess execution and flock lock files",
    ),
    PartitionRule(
        "tool_run_tests",
        TestSurface.PROCESS_FORK,
        "live tool subprocess spawning",
    ),
    PartitionRule(
        "codesign",
        TestSurface.MACOS_KERNEL,
        "Apple codesign kernel/tool surface",
        match_kind=MatchKind.SUBSTRING,
    ),
    PartitionRule(
        "launchd",
        TestSurface.MACOS_KERNEL,
        "Darwin launchd service surface",
        match_kind=MatchKind.SUBSTRING,
    ),
    PartitionRule(
        "launchctl",
        TestSurface.MACOS_KERNEL,
        "Darwin launchctl service surface",
        match_kind=MatchKind.SUBSTRING,
    ),
    PartitionRule(
        "kqueue",
        TestSurface.MACOS_KERNEL,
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
        TestSurface.HOST_TOOL,
        "soul bundle resolution requiring native macOS host tooling",
    ),
    PartitionRule(
        "antigravity_cli::mcp::tests::external_soul_skill_cannot_overwrite_bundled_skill_case_insensitively",
        TestSurface.HOST_TOOL,
        "soul bundle resolution requiring native macOS host tooling",
    ),
    PartitionRule(
        "block_bad_cmd::block_bad_cmd_stale_upstream",
        TestSurface.HOST_TOOL,
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "block_bad_cmd::tests::antigravity_scanner_enforces_pre_and_post_tool_use_contracts",
        TestSurface.HOST_TOOL,
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "claude_worktree_hook",
        TestSurface.HOST_TOOL,
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "clud_hooks_run",
        TestSurface.HOST_TOOL,
        "invokes Python 3 hook script absent from Darling (Python 2.7) and Recovery",
    ),
    PartitionRule(
        "daemon::gc_service",
        TestSurface.HOST_TOOL,
        "invokes real `git` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "gate::tests",
        TestSurface.HOST_TOOL,
        "invokes Python 3 fixture script absent from Darling (Python 2.7) and Recovery",
    ),
    PartitionRule(
        "gc::session_tmp_continuation::tests::fresh_direct_child_is_sized_and_reported_without_deletion",
        TestSurface.HOST_TOOL,
        "allocates a multi-GiB sparse file exceeding macOS Recovery RAM disk",
    ),
    PartitionRule(
        "gc::worktree_registrations",
        TestSurface.HOST_TOOL,
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "platform::unix::self_install::tests::a_world_writable_ancestor_is_rejected_with_the_chmod_to_run",
        TestSurface.HOST_TOOL,
        "requires non-root uid and non-01777 home absent from macOS Recovery",
    ),
    PartitionRule(
        "platform::unix::self_install::tests::launcher_link_rejects_missing_targets_and_writable_target_directories",
        TestSurface.HOST_TOOL,
        "requires non-root uid and non-01777 home absent from macOS Recovery",
    ),
    PartitionRule(
        "platform::unix::self_install::tests::owned_launcher_is_allowed_but_symlink_backup_is_rejected",
        TestSurface.HOST_TOOL,
        "requires non-root uid and non-01777 home absent from macOS Recovery",
    ),
    PartitionRule(
        "rm_tool::tests",
        TestSurface.HOST_TOOL,
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
    PartitionRule(
        "worktrees::worktrees_verdict",
        TestSurface.HOST_TOOL,
        "invokes real `git init` CLI absent from Darling and macOS Recovery",
    ),
)
