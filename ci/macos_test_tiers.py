"""3-tier macOS test partitioning and Linux-hosted execution (TEST-006, #3423).

Partitions `x86_64-apple-darwin` Rust tests cleanly between:

- **Tier 1 (Darling on Linux — NO Docker/VM):** pure Rust library unit tests
  executed directly under Darling (`--test-threads=1`, `HOME`/`DPREFIX` on
  tmpfs). Per Experiment M1 (`forge-ci/ci.yml/docs/designs/ci-attestations-ledger.json`),
  Darling starts in ~1.3 s with no kernel module or VM boot and runs 95%+ of
  pure Rust unit tests when single-threaded with `HOME` on tmpfs.
- **Tier 2 (KVM `zackees/docker-mac-x64` on Linux):** strictly the Darwin
  kernel-surface tests (`fork`, `SIGTERM`/`SIGHUP`/`SIGQUIT`, daemon/broker
  readiness, PTY/`termios`, Unix domain sockets, `libproc`/process scan,
  `codesign`/`launchd`/`kqueue`, integration harnesses) and `x86_64-apple-darwin`
  binary smoke that Darling cannot reliably emulate.
- **Tier 3 (Real GitHub-hosted `macos-15`):** Apple signing/notarization,
  universal packaging, Gatekeeper attestation, and minimal final smoke only.

Usage:
    python -m ci.macos_test_tiers run-darling --bundle bundle
    python -m ci.macos_test_tiers prepare-kvm --bundle bundle --share-dir DIR --script-out PATH
    python -m ci.macos_test_tiers verify-kvm --collected DIR --guest-exit-code CODE
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import sys
import tempfile
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePath, PurePosixPath

from running_process.compat import TimeoutExpired

from ci import harness_plan, process
from ci.aliases import TEST_ALIASES
from ci.ci_types import EnvDict, JsonValue, StrMap

ROOT = Path(__file__).resolve().parent.parent
LOG_DIR = ROOT / "logs"

#: Darling release pinned from Experiment M1 (`forge-ci/ci.yml` ledger) and
#: verified in `forge-ci/gh-runner#1801` for Ubuntu 24.04 Noble.
DARLING_PINNED_VERSION = "v0.1.20260608"
DARLING_DEBS_URL = (
    f"https://github.com/darlinghq/darling/releases/download/{DARLING_PINNED_VERSION}"
    "/debs_20260608.zip"
)
DARLING_DEBS_SHA256 = "27469ef3932da2e91dd7fb34b70e3628a3e54b7af9fb5480051f44af35eca1fd"

#: Per-batch argv budget and timeout for Tier 1 Darling runs so any wedged test
#: surfaces its exact module/test name within 90s instead of hitting the job ceiling.
DARLING_MAX_FILTER_CHARS = 3000
DARLING_BATCH_TIMEOUT_SECS = 90.0
#: Proactively recycle `darlingserver` every N batches (~1.3 s each) so long
#: harnesses never hit Darling's ~115-spawn Mach stack/IPC slot exhaustion.
DARLING_RECYCLE_EVERY_BATCHES = 32

#: Maximum lines printed per failing KVM guest log to keep CI output readable.
KVM_MAX_FAILURE_LOG_LINES = 120
_RUST_TEST_FAILED = re.compile(r"^test (\S+) \.\.\. FAILED\s*$")

#: Harnesses whose entire contents require a real Darwin kernel (real PTYs,
#: daemons, signal delivery, orphan reaper, mock-agent binary, or CLI subprocesses).
TIER2_ONLY_HARNESSES: frozenset[str] = frozenset({"integration", "cli", "ready"})

#: Maximum filter argv budget per test invocation.
MAX_FILTER_CHARS = harness_plan.MAX_FILTER_CHARS

#: Guest HTTP base exposed by `zackees/docker-mac-x64` (`share-dir`).
GUEST_HTTP_BASE = "http://10.0.2.2:8000"

#: Required `summary.txt` stage names for Tier 2 KVM verification.
KVM_REQUIRED_CHECKS: tuple[str, ...] = (
    "arch",
    "fetch_clud",
    "version",
    "help",
    "tier2_tests",
)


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


@dataclass(frozen=True)
class TestTierAssignment:
    tier: TestTier
    rationale: str
    rule: str | None = None

    @property
    def reason(self) -> str:
        return self.rationale


@dataclass(frozen=True)
class PartitionResult:
    harness: str
    tier1: tuple[str, ...]
    tier2: tuple[str, ...]
    reasons: StrMap
    tier3_host_tools: tuple[str, ...] = ()


@dataclass(frozen=True)
class DarlingHarnessRun:
    returncode: int
    summary: dict[str, JsonValue]


@dataclass(frozen=True)
class FailureExcerpt:
    failed: list[str]
    lines: list[str]


def classify_harness(harness_path: Path) -> HarnessKind:
    """Classify a compiled cargo test harness binary by stem."""
    name = harness_plan.harness_name(harness_path)
    if name in TIER2_ONLY_HARNESSES:
        return HarnessKind.TIER2_ONLY
    return HarnessKind.PARTITIONED_LIB


def classify_test(harness_name: str, test_name: str) -> TestTierAssignment:
    """Assign a single Rust test to Tier 1 (Darling), Tier 2 (KVM), or Tier 3 (host tools)."""
    if harness_name in TIER2_ONLY_HARNESSES:
        return TestTierAssignment(
            tier=TestTier.TIER2_KVM,
            rationale=f"harness {harness_name!r} exercises Darwin kernel/PTY/daemon surface",
            rule=f"harness:{harness_name}",
        )
    for rule in TIER3_HOST_TOOL_RULES:
        if rule.matches(test_name):
            return TestTierAssignment(
                tier=TestTier.TIER3_HOST_TOOLS,
                rationale=f"{rule.category}: {rule.reason}",
                rule=rule.pattern,
            )
    for rule in TIER2_KERNEL_SURFACE_RULES:
        if rule.matches(test_name):
            return TestTierAssignment(
                tier=TestTier.TIER2_KVM,
                rationale=f"{rule.category}: {rule.reason}",
                rule=rule.pattern,
            )
    return TestTierAssignment(tier=TestTier.TIER1_DARLING, rationale="pure Rust unit test")


def partition_tests(harness_name: str, test_names: list[str]) -> PartitionResult:
    """Split a harness's `--list` tests into disjoint Tier 1, Tier 2, and Tier 3 sets."""
    tier1: list[str] = []
    tier2: list[str] = []
    tier3: list[str] = []
    reasons = StrMap()
    for name in test_names:
        assignment = classify_test(harness_name, name)
        if assignment.tier is TestTier.TIER1_DARLING:
            tier1.append(name)
        elif assignment.tier is TestTier.TIER2_KVM:
            tier2.append(name)
            reasons[name] = assignment.reason
        else:
            tier3.append(name)
            reasons[name] = assignment.reason
    return PartitionResult(
        harness=harness_name,
        tier1=tuple(tier1),
        tier2=tuple(tier2),
        reasons=reasons,
        tier3_host_tools=tuple(tier3),
    )


def batch_exact_filters(
    tests: tuple[str, ...], *, max_chars: int = MAX_FILTER_CHARS
) -> list[tuple[str, ...]]:
    """Split exact test names into argv-safe batches."""
    batches: list[tuple[str, ...]] = []
    current: list[str] = []
    size = 0
    for name in tests:
        cost = len(name) + 1
        if current and size + cost > max_chars:
            batches.append(tuple(current))
            current, size = [], 0
        current.append(name)
        size += cost
    if current:
        batches.append(tuple(current))
    return batches


def darling_env(base_env: dict[str, str], prefix_root: Path) -> EnvDict:
    """Build Darling execution env with an isolated HOME and uncreated DPREFIX.

    `DPREFIX` must NOT be pre-created as an empty directory: Darling v0.1's
    `checkPrefixDir()` treats any existing directory as already initialized and
    skips `setupPrefix()`. `TMPDIR` is pinned to `/tmp` (inside Darling's
    `$DPREFIX/tmp`) rather than a host-only path outside Darling's namespace.
    """
    home = prefix_root / "home"
    home.mkdir(parents=True, exist_ok=True)
    dprefix = prefix_root / "dprefix"
    env = EnvDict(base_env)
    env["HOME"] = str(home)
    env["TMPDIR"] = "/tmp"
    env["DPREFIX"] = str(dprefix)
    env["RUST_BACKTRACE"] = "1"
    env["CLUD_DARLING_TIER1"] = "1"
    return env


def darling_guest_path(harness: Path) -> PurePosixPath:
    """Translate a host Linux path to Darling's `/Volumes/SystemRoot/...` view."""
    posix = harness.resolve().as_posix()
    if posix.startswith("/Volumes/SystemRoot/"):
        return PurePosixPath(posix)
    return PurePosixPath("/Volumes/SystemRoot" + (posix if posix.startswith("/") else f"/{posix}"))


def darling_test_argv(darling_bin: str, harness: PurePath, tests: tuple[str, ...]) -> list[str]:
    """Build single-threaded Darling invocation for a batch of Tier 1 unit tests."""
    return [darling_bin, "shell", harness.as_posix(), "--test-threads=1", "--exact", *tests]


def _pick_darling_base() -> Path:
    """Choose a host base directory for Darling's prefix outside `/dev/shm`.

    `darlingserver` unmounts `/dev/shm` and mounts a fresh empty `tmpfs` over it
    before mounting the overlayfs prefix, so placing `DPREFIX` under `/dev/shm`
    erases the prefix before `mount("overlay", ...)` runs. Prefer `DARLING_HOME`
    (tmpfs mount on `forge-darling` Dell runners), falling back to `RUNNER_TEMP`
    or the system temp dir (ext4 on hosted `ubuntu-24.04`).
    """
    darling_home = os.environ.get("DARLING_HOME")
    if darling_home:
        candidate = Path(darling_home)
        if candidate.is_dir() and os.access(candidate, os.W_OK):
            return candidate
    return Path(os.environ.get("RUNNER_TEMP", tempfile.gettempdir()))


def _list_darling_tests(darling_bin: str, harness: PurePath, env: dict[str, str]) -> list[str]:
    result = process.run(
        [darling_bin, "shell", harness.as_posix(), "--list", "--format", "terse"],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
        check=False,
        timeout=60,
    )
    if result.returncode != 0:
        detail = (result.stderr or result.stdout or "").strip()
        raise RuntimeError(
            f"darling --list failed for {harness.as_posix()} (rc={result.returncode}): {detail}"
        )
    return [
        line.removesuffix(": test")
        for line in (result.stdout or "").splitlines()
        if line.endswith(": test")
    ]


def _decode_stream(data: str | bytes | None) -> str:
    if data is None:
        return ""
    if isinstance(data, bytes):
        return data.decode("utf-8", errors="replace")
    return data


def _is_darling_container_fault(returncode: int, combined: str) -> bool:
    """True when a non-zero Darling run indicates a container/runtime fault.

    Real Rust test failures always emit a `test result:` summary line and are
    never retried; container-level faults (`Failed to allocate stack` or empty
    launch failure with no `test result:` line) can recover on a fresh
    `darlingserver`.
    """
    if returncode == 0:
        return False
    if "Failed to allocate stack" in combined:
        return True
    return not any(line.startswith("test result:") for line in combined.splitlines())


def _log_darling_timeout(
    log_path: Path,
    batch_label: str,
    batch: tuple[str, ...],
    timeout: float,
    exc: BaseException,
    *,
    will_retry: bool,
) -> None:
    out = _decode_stream(getattr(exc, "stdout", None))
    err = _decode_stream(getattr(exc, "stderr", None))
    with log_path.open("a", encoding="utf-8") as handle:
        handle.write(f"\n=== {batch_label} TIMED OUT / ABORTED ({exc}) ===\n{out}\n{err}\n")
    prefix = "[tier1-darling]" if will_retry else "::error::[tier1-darling]"
    suffix = "; recycling container and retrying once" if will_retry else ""
    print(
        f"{prefix} {batch_label} timed out after {timeout:.0f}s "
        f"(tests {batch[0]} .. {batch[-1]}): {exc}{suffix}",
        flush=True,
    )
    tail = "\n".join((out + "\n" + err).splitlines()[-25:])
    if tail.strip():
        print(tail, flush=True)


def _run_darling_batch(
    darling_bin: str,
    guest_harness: PurePosixPath,
    batch: tuple[str, ...],
    env: dict[str, str],
    *,
    batch_label: str,
    log_path: Path,
    timeout: float = DARLING_BATCH_TIMEOUT_SECS,
) -> int:
    for attempt in range(2):
        try:
            res = process.run(
                darling_test_argv(darling_bin, guest_harness, batch),
                cwd=ROOT,
                env=env,
                capture_output=True,
                text=True,
                timeout=timeout,
                check=False,
            )
        except (TimeoutExpired, TimeoutError, RuntimeError) as exc:
            # `darling` is setuid-root, so running-process's timeout kill() can
            # raise RuntimeError(EPERM) when tearing down a wedged batch; `darling
            # shutdown` runs setuid-root and tears down the container cleanly.
            will_retry = attempt == 0
            _log_darling_timeout(log_path, batch_label, batch, timeout, exc, will_retry=will_retry)
            process.run([darling_bin, "shutdown"], cwd=ROOT, env=env, check=False, timeout=60)
            if will_retry:
                continue
            return 124

        combined = (res.stdout or "") + (f"\n{res.stderr}" if res.stderr else "")
        if attempt == 0 and _is_darling_container_fault(res.returncode, combined):
            print(
                f"[tier1-darling] {batch_label}: transient Darling container fault "
                f"(rc={res.returncode}); recycling container and retrying once",
                flush=True,
            )
            process.run([darling_bin, "shutdown"], cwd=ROOT, env=env, check=False, timeout=60)
            continue
        break

    with log_path.open("a", encoding="utf-8") as handle:
        handle.write(f"\n=== {batch_label} (rc={res.returncode}) ===\n{combined}\n")
    result_lines = [line for line in combined.splitlines() if line.startswith("test result:")]
    summary = " | ".join(result_lines) if result_lines else f"rc={res.returncode}"
    print(f"[tier1-darling] {batch_label} ({len(batch)} tests): {summary}", flush=True)
    if res.returncode != 0:
        extracted = _extract_failed_excerpt(combined)
        if extracted.failed:
            print(
                f"[tier1-darling] FAILED in {batch_label}: {', '.join(extracted.failed)}",
                flush=True,
            )
        if extracted.lines:
            print(f"::group::[tier1-darling] failure excerpt: {batch_label}", flush=True)
            print("\n".join(extracted.lines), flush=True)
            print("::endgroup::", flush=True)
    return res.returncode


def _run_darling_harness(
    darling_bin: str, harness: Path, env: dict[str, str], *, log_path: Path
) -> DarlingHarnessRun:
    name = harness_plan.harness_name(harness)
    if classify_harness(harness) is HarnessKind.TIER2_ONLY:
        print(f"[tier1-darling] {harness.name}: deferred to Tier 2 KVM (tier2_only harness)")
        return DarlingHarnessRun(
            0,
            {"harness": harness.name, "classification": "tier2_only", "tier1": 0, "tier2": -1},
        )

    guest_harness = darling_guest_path(harness)
    names = _list_darling_tests(darling_bin, guest_harness, env)
    part = partition_tests(name, names)
    batches = batch_exact_filters(part.tier1, max_chars=DARLING_MAX_FILTER_CHARS)
    print(
        f"[tier1-darling] {harness.name}: {len(part.tier1)} Tier 1 unit tests "
        f"({len(batches)} batches), {len(part.tier2)} deferred to Tier 2 KVM, "
        f"{len(part.tier3_host_tools)} native-host-tool (macos-arm)",
        flush=True,
    )
    rc = 0
    for idx, batch in enumerate(batches, start=1):
        if idx > 1 and (idx - 1) % DARLING_RECYCLE_EVERY_BATCHES == 0:
            process.run([darling_bin, "shutdown"], cwd=ROOT, env=env, check=False, timeout=60)
        batch_rc = _run_darling_batch(
            darling_bin,
            guest_harness,
            batch,
            env,
            batch_label=f"{harness.name} batch {idx}/{len(batches)}",
            log_path=log_path,
        )
        if batch_rc != 0 and rc == 0:
            rc = batch_rc
    tier2_deferred: list[JsonValue] = list(sorted(part.tier2))
    tier3_deferred: list[JsonValue] = list(sorted(part.tier3_host_tools))
    summary: dict[str, JsonValue] = {
        "harness": harness.name,
        "classification": "partitioned_lib",
        "tier1": len(part.tier1),
        "tier2": len(part.tier2),
        "tier3_host_tools": len(part.tier3_host_tools),
        "tier2_deferred": tier2_deferred,
        "tier3_deferred": tier3_deferred,
    }
    return DarlingHarnessRun(rc, summary)


def run_darling_tier1(
    bundle: Path, *, darling_bin: str | None = None, tmpfs_base: Path | None = None
) -> int:
    """Execute Tier 1 pure Rust `x86_64-apple-darwin` unit tests under Darling."""
    resolved = darling_bin or shutil.which("darling")
    if not resolved:
        print(
            "::error::darling binary not found on PATH; Tier 1 requires Darling "
            f"{DARLING_PINNED_VERSION} (forge-darling runner or host install)",
            file=sys.stderr,
        )
        return 1

    manifest = json.loads((bundle / "manifest.json").read_text(encoding="utf-8"))
    if manifest.get("target") != "x86_64-apple-darwin":
        print(
            f"::error::Tier 1 Darling requires x86_64-apple-darwin bundle, got "
            f"{manifest.get('target')!r}",
            file=sys.stderr,
        )
        return 1

    harnesses = sorted(p for p in (bundle / "tests").glob("*") if p.is_file())
    if not harnesses:
        print("::error::bundle contains no test harnesses", file=sys.stderr)
        return 1

    LOG_DIR.mkdir(parents=True, exist_ok=True)
    log_path = LOG_DIR / "macos-tier1-darling.log"
    log_path.write_text("", encoding="utf-8")

    base = tmpfs_base or _pick_darling_base()
    report: list[dict[str, JsonValue]] = []
    total_tier1 = 0
    failures: list[str] = []
    scratch = Path(tempfile.mkdtemp(prefix="clud-darling-", dir=base))
    env = darling_env(os.environ.copy(), scratch)
    try:
        for harness in harnesses:
            run = _run_darling_harness(resolved, harness, env, log_path=log_path)
            report.append(run.summary)
            tier1_count = run.summary["tier1"]
            if isinstance(tier1_count, int):
                total_tier1 += tier1_count
            if run.returncode != 0:
                failures.append(f"{harness.name} (rc={run.returncode})")
    finally:
        process.run([resolved, "shutdown"], cwd=ROOT, env=env, check=False, timeout=60)
        # Setuid-root Darling leaves root-owned overlayfs workdirs
        # (`dprefix.workdir/work`). Use `shutil.rmtree(..., ignore_errors=True)`
        # instead of `TemporaryDirectory`, whose Python 3.11 `onerror` calls
        # `os.chmod` on parent dirs even when `ignore_cleanup_errors=True`.
        shutil.rmtree(scratch, ignore_errors=True)

    (LOG_DIR / "macos-tier1-darling-partition.json").write_text(
        json.dumps({"target": manifest["target"], "harnesses": report}, indent=2) + "\n",
        encoding="utf-8",
    )
    if total_tier1 == 0:
        print("::error::Tier 1 Darling executed zero unit tests", file=sys.stderr)
        return 1
    if failures:
        print(f"::error::Tier 1 Darling failures: {', '.join(failures)}", file=sys.stderr)
        return 1
    print(f"[tier1-darling] PASS: {total_tier1} pure x86_64-apple-darwin unit tests passed")
    return 0


def _rule_grep_lines(rules: tuple[PartitionRule, ...]) -> list[str]:
    lines: list[str] = []
    for rule in rules:
        if rule.match_kind is MatchKind.PREFIX:
            # Exact test paths (containing `::tests::`) match themselves verbatim;
            # module prefixes append `::` so sibling modules don't collide.
            base = rule.pattern.rstrip(":")
            lines.append(base if "::tests::" in base else f"{base}::")
        else:
            lines.append(rule.pattern)
    return lines


def _tier2_pattern_lines() -> list[str]:
    return _rule_grep_lines(TIER2_KERNEL_SURFACE_RULES)


def _tier3_pattern_lines() -> list[str]:
    return _rule_grep_lines(TIER3_HOST_TOOL_RULES)


def _kvm_tier2_only_lines(name: str) -> list[str]:
    bin_path = f"/tmp/work/target/debug/deps/{name}"
    if harness_plan.is_split(Path(name)):
        return [
            f'printf "[kvm] fetching %s\\n" "{name}"',
            f'if curl -fsS -o "{bin_path}" "{GUEST_HTTP_BASE}/{name}"; then',
            f'  chmod +x "{bin_path}"',
            f'  "{bin_path}" --list --format terse 2>/dev/null \\',
            f'    | sed -n "s/: test$//p" > "/tmp/work/{name}.list"',
            f"  for cat in $(awk -F:: '{{print $1}}' \"/tmp/work/{name}.list\" | sort -u); do",
            f'    grep "^${{cat}}::" "/tmp/work/{name}.list" > "/tmp/work/{name}.${{cat}}" || true',
            f'    if [ -s "/tmp/work/{name}.${{cat}}" ]; then',
            f'      run_batch_list "{bin_path}" "/tmp/work/{name}.${{cat}}" \\',
            f'        "/tmp/results/{name}-${{cat}}.log" "{name}:${{cat}}"',
            "    fi",
            "  done",
            f'  rm -f "{bin_path}" "/tmp/work/{name}.list" /tmp/work/{name}.*',
            "  rm -rf /tmp/work/tmp/* 2>/dev/null || true",
            f'  printf "[kvm] done %s (%s)\\n" "{name}" "$(df -h /tmp | tail -n 1)"',
            "else",
            "  TIER2_OK=1",
            "fi",
        ]
    return [
        f'printf "[kvm] fetching %s\\n" "{name}"',
        f'if curl -fsS -o "{bin_path}" "{GUEST_HTTP_BASE}/{name}"; then',
        f'  chmod +x "{bin_path}"',
        f'  printf "[kvm] running %s\\n" "{name}"',
        f'  "{bin_path}" --test-threads=1 \\',
        f'    > "/tmp/results/{name}.log" 2>&1 || TIER2_OK=1',
        f'  rm -f "{bin_path}"',
        "  rm -rf /tmp/work/tmp/* 2>/dev/null || true",
        f'  printf "[kvm] done %s (%s)\\n" "{name}" "$(df -h /tmp | tail -n 1)"',
        "else",
        "  TIER2_OK=1",
        "fi",
    ]


def build_kvm_guest_script(harness_names: list[str], tier2_only_names: list[str]) -> str:
    """Emit POSIX-sh / bash-3.2 guest script for `zackees/docker-mac-x64` Tier 2.

    Stages binaries under `/tmp/work/target/debug/` and harnesses under
    `/tmp/work/target/debug/deps/` with `CARGO_TARGET_DIR=/tmp/work/target` and
    `clud`'s argv[0] alias symlinks so Rust integration helpers (like
    `mock_agent_path()`) resolve prebuilt binaries without invoking `cargo`.
    Emits per-batch stdout progress for `docker-mac-x64`'s heartbeat monitor and
    deletes each finished harness binary to preserve macOS Recovery `/tmp` RAM
    disk headroom.
    """
    alias_list = " ".join(TEST_ALIASES)
    lines = [
        "#!/bin/sh",
        "set +e",
        # macOS Ventura Recovery defaults to idle system/display sleep ~10 min
        # after the last keyboard event (~766-770s post-boot), freezing guest
        # processes and heartbeat POSTs. Disable sleep for this shell's lifetime.
        "pmset -a sleep 0 displaysleep 0 disksleep 0 >/dev/null 2>&1 || true",
        "if command -v caffeinate >/dev/null 2>&1; then",
        '  caffeinate -dimsu -w "$$" >/dev/null 2>&1 &',
        "fi",
        "mkdir -p /tmp/results /tmp/work/target/debug/deps /tmp/work/home /tmp/work/tmp",
        "mkdir -p /tmp/work/secret-store && chmod 700 /tmp/work/secret-store",
        "SUMMARY=/tmp/results/summary.txt",
        ': > "$SUMMARY"',
        "FAIL=0",
        "HOME=/tmp/work/home",
        "TMPDIR=/tmp/work/tmp",
        "RUST_BACKTRACE=1",
        "export HOME TMPDIR RUST_BACKTRACE",
        'printf "[kvm] start (%s)\\n" "$(df -h /tmp | tail -n 1)"',
        "",
        "record() {",
        '  if [ -n "$3" ]; then',
        "    detail=$(printf '%s' \"$3\" | tr '\\n\\r' '  ' | cut -c1-400)",
        '    printf \'%s=%s:%s\\n\' "$1" "$2" "$detail" >> "$SUMMARY"',
        "  else",
        '    printf \'%s=%s\\n\' "$1" "$2" >> "$SUMMARY"',
        "  fi",
        '  if [ "$2" = fail ]; then FAIL=1; fi',
        "}",
        "",
        "run_batch_list() {",
        '  _bin="$1"',
        '  _list="$2"',
        '  _log="$3"',
        '  _label="$4"',
        '  _total=$(wc -l < "$_list" | tr -d " ")',
        "  _idx=0",
        '  : > "$_log"',
        '  printf "[kvm] %s: %s tests\\n" "$_label" "$_total"',
        '  while [ "$_idx" -lt "$_total" ]; do',
        "    _start=$((_idx + 1))",
        "    _end=$((_idx + 50))",
        '    if [ "$_end" -gt "$_total" ]; then _end="$_total"; fi',
        '    sed -n "${_start},${_end}p" "$_list" > /tmp/work/_batch.txt',
        "    _first=$(head -n 1 /tmp/work/_batch.txt)",
        "    _last=$(tail -n 1 /tmp/work/_batch.txt)",
        '    printf "[kvm] %s [%s..%s/%s] %s .. %s\\n" \\',
        '      "$_label" "$_start" "$_end" "$_total" "$_first" "$_last"',
        '    xargs -n 50 "$_bin" --test-threads=1 --exact \\',
        '      < /tmp/work/_batch.txt >> "$_log" 2>&1 || TIER2_OK=1',
        '    _idx="$_end"',
        "  done",
        "  rm -f /tmp/work/_batch.txt",
        "}",
        "",
        "ARCH=$(uname -m)",
        'if [ "$ARCH" = x86_64 ]; then record arch pass "$ARCH"; else record arch fail "$ARCH"; fi',
        "",
        "BIN_DIR=/tmp/work/target/debug",
        f'if curl -fsS -o "$BIN_DIR/clud" "{GUEST_HTTP_BASE}/clud"; then',
        '  chmod +x "$BIN_DIR/clud"',
        f"  for alias_name in {alias_list}; do",
        '    ln -sf "$BIN_DIR/clud" "$BIN_DIR/$alias_name"',
        "  done",
        "  record fetch_clud pass",
        "else",
        '  record fetch_clud fail "curl clud failed"',
        "fi",
        "",
        'if [ -x "$BIN_DIR/clud" ]; then',
        '  VOUT=$("$BIN_DIR/clud" --version 2>&1)',
        '  case "$VOUT" in',
        '    "clud "*) record version pass "$VOUT" ;;',
        '    *) record version fail "$VOUT" ;;',
        "  esac",
        '  if "$BIN_DIR/clud" --help >/tmp/results/help.out 2>&1; then',
        "    record help pass",
        "  else",
        '    record help fail "clud --help failed"',
        "  fi",
        "else",
        '  record version fail "missing clud"',
        '  record help fail "missing clud"',
        "fi",
        "",
        f'curl -fsS -o /tmp/work/tier2-patterns.txt "{GUEST_HTTP_BASE}/tier2-patterns.txt" || true',
        f'curl -fsS -o /tmp/work/tier3-patterns.txt "{GUEST_HTTP_BASE}/tier3-patterns.txt" || true',
        "for helper in mock-agent daemon-stub clud-ctrlc-probe tap; do",
        f'  curl -fsS -o "$BIN_DIR/$helper" "{GUEST_HTTP_BASE}/$helper" \\',
        '    && chmod +x "$BIN_DIR/$helper" || true',
        "done",
        "CARGO_TARGET_DIR=/tmp/work/target",
        'CLUD_TEST_BIN_DIR="$BIN_DIR"',
        'CLUD_TEST_BINARY="$BIN_DIR/clud"',
        'CLUD_TEST_BLOCK_BAD_CMD_BINARY="$BIN_DIR/clud-block-bad-cmd"',
        'CLUD_TEST_MOCK_AGENT_BINARY="$BIN_DIR/mock-agent"',
        "CLUD_TEST_TIMEOUT_SCALE=4",
        "CLUD_TEST_NO_SECRET_UI=1",
        'PATH="$BIN_DIR:$PATH"',
        "export CARGO_TARGET_DIR CLUD_TEST_BIN_DIR CLUD_TEST_BINARY",
        "export CLUD_TEST_BLOCK_BAD_CMD_BINARY CLUD_TEST_MOCK_AGENT_BINARY",
        "export CLUD_TEST_TIMEOUT_SCALE CLUD_TEST_NO_SECRET_UI PATH",
        'printf "[kvm] helpers staged (%s)\\n" "$(df -h /tmp | tail -n 1)"',
        "",
        "TIER2_OK=0",
    ]
    for name in tier2_only_names:
        lines.extend(_kvm_tier2_only_lines(name))
    # Route unit-harness NativeSecretStore probes to a temp test vault so
    # `foreground_runtime` tests never invoke macOS Recovery's uninitialized
    # Security.framework Keychain (which can block on a GUI unlock modal).
    lines.extend(
        [
            "CLUD_INTEGRATION_TESTS=1",
            "CLUD_TEST_SECRET_STORE_DIR=/tmp/work/secret-store",
            "export CLUD_INTEGRATION_TESTS CLUD_TEST_SECRET_STORE_DIR",
        ]
    )
    for name in harness_names:
        bin_path = f"/tmp/work/target/debug/deps/{name}"
        lines.extend(
            [
                f'printf "[kvm] fetching %s\\n" "{name}"',
                f'if curl -fsS -o "{bin_path}" "{GUEST_HTTP_BASE}/{name}"; then',
                f'  chmod +x "{bin_path}"',
                f'  "{bin_path}" --list --format terse 2>/dev/null \\',
                f'    | sed -n "s/: test$//p" > "/tmp/work/{name}.list"',
                f'  grep -F -f /tmp/work/tier2-patterns.txt "/tmp/work/{name}.list" \\',
                "    | grep -v -F -f /tmp/work/tier3-patterns.txt \\",
                f'    > "/tmp/work/{name}.tier2" || true',
                f'  if [ -s "/tmp/work/{name}.tier2" ]; then',
                f'    run_batch_list "{bin_path}" "/tmp/work/{name}.tier2" \\',
                f'      "/tmp/results/{name}.log" "{name}"',
                "  fi",
                f'  rm -f "{bin_path}" "/tmp/work/{name}.list" "/tmp/work/{name}.tier2"',
                "  rm -rf /tmp/work/tmp/* 2>/dev/null || true",
                f'  printf "[kvm] done %s (%s)\\n" "{name}" "$(df -h /tmp | tail -n 1)"',
                "else",
                "  TIER2_OK=1",
                "fi",
            ]
        )
    lines.extend(
        [
            'if [ "$TIER2_OK" -eq 0 ]; then',
            "  record tier2_tests pass",
            "else",
            '  record tier2_tests fail "one or more Tier 2 Darwin kernel tests failed"',
            "fi",
            'printf "[kvm] complete FAIL=%s (%s)\\n" "$FAIL" "$(df -h /tmp | tail -n 1)"',
            'exit "$FAIL"',
            "",
        ]
    )
    return "\n".join(lines)


def prepare_kvm_tier2(
    bundle: Path, share_dir: Path, script_out: Path, github_output: Path | None = None
) -> Path:
    """Stage binaries, Tier 2 harnesses, and guest script for `zackees/docker-mac-x64`."""
    manifest = json.loads((bundle / "manifest.json").read_text(encoding="utf-8"))
    if manifest.get("target") != "x86_64-apple-darwin":
        raise ValueError(f"Tier 2 KVM expects x86_64-apple-darwin, got {manifest.get('target')!r}")

    share_dir.mkdir(parents=True, exist_ok=True)
    bin_dir = bundle / "target" / manifest["profile_dir"]
    for binary in manifest.get("binaries", ()):
        src = bin_dir / binary
        if src.is_file():
            shutil.copy2(src, share_dir / binary)

    partitioned_names: list[str] = []
    tier2_only_names: list[str] = []
    for harness in sorted(p for p in (bundle / "tests").glob("*") if p.is_file()):
        shutil.copy2(harness, share_dir / harness.name)
        if classify_harness(harness) is HarnessKind.TIER2_ONLY:
            tier2_only_names.append(harness.name)
        else:
            partitioned_names.append(harness.name)

    (share_dir / "tier2-patterns.txt").write_text(
        "\n".join(_tier2_pattern_lines()) + "\n", encoding="utf-8"
    )
    (share_dir / "tier3-patterns.txt").write_text(
        "\n".join(_tier3_pattern_lines()) + "\n", encoding="utf-8"
    )
    script = build_kvm_guest_script(partitioned_names, tier2_only_names)
    script_out.parent.mkdir(parents=True, exist_ok=True)
    script_out.write_text(script, encoding="utf-8")
    if github_output is not None:
        delimiter = "CLUD_MACOS_KVM_SCRIPT_EOF"
        with github_output.open("a", encoding="utf-8") as handle:
            handle.write(f"script<<{delimiter}\n{script}\n{delimiter}\n")
    return script_out


def _archive_kvm_logs(collected_dir: Path, logs_dir: Path) -> list[Path]:
    """Copy every collected KVM guest artifact into `logs_dir/macos-kvm`."""
    if not collected_dir.is_dir():
        return []
    dest = logs_dir / "macos-kvm"
    dest.mkdir(parents=True, exist_ok=True)
    copied: list[Path] = []
    for item in sorted(collected_dir.iterdir()):
        if item.is_file():
            target = dest / item.name
            shutil.copy2(item, target)
            copied.append(target)
    return copied


def _extract_failed_excerpt(text: str) -> FailureExcerpt:
    lines = text.splitlines()
    failed = [m.group(1) for line in lines if (m := _RUST_TEST_FAILED.match(line))]
    excerpt_start: int | None = None
    for idx, line in enumerate(lines):
        if line == "failures:" or "panicked at" in line or "... FAILED" in line:
            excerpt_start = idx
            break
    if excerpt_start is None:
        return FailureExcerpt(failed, [])
    return FailureExcerpt(failed, lines[excerpt_start : excerpt_start + KVM_MAX_FAILURE_LOG_LINES])


def _print_kvm_diagnostics(collected_dir: Path, *, show_failures: bool) -> None:
    if not collected_dir.is_dir():
        print(f"[tier2-kvm] collected dir missing: {collected_dir}", flush=True)
        return
    summary_path = collected_dir / "summary.txt"
    if summary_path.is_file():
        print("[tier2-kvm] === summary.txt ===", flush=True)
        print(summary_path.read_text(encoding="utf-8", errors="replace").rstrip(), flush=True)
    for log_path in sorted(collected_dir.glob("*.log")):
        text = log_path.read_text(encoding="utf-8", errors="replace")
        result_lines = [line for line in text.splitlines() if line.startswith("test result:")]
        extracted = _extract_failed_excerpt(text)
        summary = " | ".join(result_lines) if result_lines else f"{len(text.splitlines())} lines"
        print(f"[tier2-kvm] {log_path.name}: {summary}", flush=True)
        if not (show_failures or extracted.failed):
            continue
        if extracted.failed:
            print(
                f"[tier2-kvm] FAILED in {log_path.name}: {', '.join(extracted.failed)}",
                flush=True,
            )
        if extracted.lines:
            print(f"::group::[tier2-kvm] failure excerpt: {log_path.name}", flush=True)
            print("\n".join(extracted.lines), flush=True)
            print("::endgroup::", flush=True)


def verify_kvm_tier2(
    collected_dir: Path, guest_exit_code: int, *, logs_dir: Path | None = None
) -> StrMap:
    """Archive guest logs, print diagnostics, and verify KVM `summary.txt` + exit code."""
    _archive_kvm_logs(collected_dir, logs_dir or LOG_DIR)
    _print_kvm_diagnostics(collected_dir, show_failures=(guest_exit_code != 0))

    summary_path = collected_dir / "summary.txt"
    if not summary_path.is_file():
        raise RuntimeError(f"missing KVM guest summary at {summary_path}")
    results = StrMap()
    for line in summary_path.read_text(encoding="utf-8", errors="replace").splitlines():
        if "=" not in line:
            continue
        key, value = line.split("=", 1)
        results[key.strip()] = value.strip()

    failures: list[str] = []
    for check in KVM_REQUIRED_CHECKS:
        status = results.get(check)
        if status is None:
            failures.append(f"{check}: missing from summary.txt")
        elif status != "pass" and not status.startswith("pass:"):
            failures.append(f"{check}: {status}")
    if guest_exit_code != 0:
        failures.append(f"guest exit-code={guest_exit_code}")
    if failures:
        raise RuntimeError("Tier 2 KVM macOS check failed:\n  - " + "\n  - ".join(failures))
    print(f"[tier2-kvm] PASS: {len(KVM_REQUIRED_CHECKS)} Darwin kernel/smoke checks passed")
    return results


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)

    darling_p = sub.add_parser("run-darling")
    darling_p.add_argument("--bundle", type=Path, required=True)
    darling_p.add_argument("--darling-bin", default=None)

    prep_p = sub.add_parser("prepare-kvm")
    prep_p.add_argument("--bundle", type=Path, required=True)
    prep_p.add_argument("--share-dir", type=Path, required=True)
    prep_p.add_argument("--script-out", type=Path, required=True)
    prep_p.add_argument("--github-output", type=Path, default=None)

    verify_p = sub.add_parser("verify-kvm")
    verify_p.add_argument("--collected", type=Path, required=True)
    verify_p.add_argument("--guest-exit-code", type=int, required=True)
    verify_p.add_argument("--logs-dir", type=Path, default=LOG_DIR)

    args = parser.parse_args(argv)
    if args.command == "run-darling":
        return run_darling_tier1(args.bundle, darling_bin=args.darling_bin)
    if args.command == "prepare-kvm":
        prepare_kvm_tier2(args.bundle, args.share_dir, args.script_out, args.github_output)
        return 0
    try:
        verify_kvm_tier2(args.collected, args.guest_exit_code, logs_dir=args.logs_dir)
    except RuntimeError as exc:
        print(f"::error::{exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
