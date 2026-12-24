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
import shutil
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path, PurePath
from typing import Literal

from ci import harness_plan, process

ROOT = Path(__file__).resolve().parent.parent
LOG_DIR = ROOT / "logs"

#: Darling release pinned from Experiment M1 (`forge-ci/ci.yml` ledger).
DARLING_PINNED_VERSION = "v0.1.20260608"

#: Harnesses whose entire contents require a real Darwin kernel (real PTYs,
#: daemons, signal delivery, orphan reaper, or CLI subprocess execution).
TIER2_ONLY_HARNESSES: frozenset[str] = frozenset({"integration", "cli"})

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


@dataclass(frozen=True)
class PartitionRule:
    """One explicit rule routing a Darwin kernel-surface test to Tier 2 KVM."""

    pattern: str
    category: str
    reason: str
    match_kind: Literal["prefix", "substring"] = "prefix"

    def matches(self, test_name: str) -> bool:
        if self.match_kind == "prefix":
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
        "daemon::attach",
        "pty",
        "live daemon PTY attach",
    ),
    PartitionRule(
        "daemon::client",
        "daemon",
        "live daemon client IPC",
    ),
    PartitionRule(
        "daemon::entry",
        "daemon",
        "daemon process detach and startup",
    ),
    PartitionRule(
        "daemon::worker",
        "daemon",
        "live daemon worker lifecycle",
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
        "tool_run_tests",
        "process_fork",
        "live tool subprocess spawning",
    ),
    PartitionRule(
        "codesign",
        "macos_kernel",
        "Apple codesign kernel/tool surface",
        match_kind="substring",
    ),
    PartitionRule(
        "launchd",
        "macos_kernel",
        "Darwin launchd service surface",
        match_kind="substring",
    ),
    PartitionRule(
        "launchctl",
        "macos_kernel",
        "Darwin launchctl service surface",
        match_kind="substring",
    ),
    PartitionRule(
        "kqueue",
        "macos_kernel",
        "Darwin kqueue kernel event queue",
        match_kind="substring",
    ),
)


@dataclass(frozen=True)
class TestTierAssignment:
    tier: Literal["tier1_darling", "tier2_kvm"]
    reason: str
    rule: str | None = None


@dataclass(frozen=True)
class PartitionResult:
    harness: str
    tier1: tuple[str, ...]
    tier2: tuple[str, ...]
    reasons: dict[str, str]


def classify_harness(harness_path: Path) -> Literal["partitioned_lib", "tier2_only"]:
    """Classify a compiled cargo test harness binary by stem."""
    name = harness_plan.harness_name(harness_path)
    if name in TIER2_ONLY_HARNESSES:
        return "tier2_only"
    return "partitioned_lib"


def classify_test(harness_name: str, test_name: str) -> TestTierAssignment:
    """Assign a single Rust test to Tier 1 (Darling) or Tier 2 (KVM)."""
    if harness_name in TIER2_ONLY_HARNESSES:
        return TestTierAssignment(
            tier="tier2_kvm",
            reason=f"harness {harness_name!r} exercises Darwin kernel/PTY/daemon surface",
            rule=f"harness:{harness_name}",
        )
    for rule in TIER2_KERNEL_SURFACE_RULES:
        if rule.matches(test_name):
            return TestTierAssignment(
                tier="tier2_kvm",
                reason=f"{rule.category}: {rule.reason}",
                rule=rule.pattern,
            )
    return TestTierAssignment(tier="tier1_darling", reason="pure Rust unit test")


def partition_tests(harness_name: str, test_names: list[str]) -> PartitionResult:
    """Split a harness's `--list` tests into disjoint Tier 1 and Tier 2 sets."""
    tier1: list[str] = []
    tier2: list[str] = []
    reasons: dict[str, str] = {}
    for name in test_names:
        assignment = classify_test(harness_name, name)
        if assignment.tier == "tier1_darling":
            tier1.append(name)
        else:
            tier2.append(name)
            reasons[name] = assignment.reason
    return PartitionResult(
        harness=harness_name,
        tier1=tuple(tier1),
        tier2=tuple(tier2),
        reasons=reasons,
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


def darling_env(base_env: dict[str, str], tmpfs_root: Path) -> dict[str, str]:
    """Build Darling execution env with HOME, TMPDIR, and DPREFIX on tmpfs."""
    home = tmpfs_root / "home"
    tmp_dir = tmpfs_root / "tmp"
    dprefix = tmpfs_root / "dprefix"
    for directory in (home, tmp_dir, dprefix):
        directory.mkdir(parents=True, exist_ok=True)
    env = dict(base_env)
    env["HOME"] = str(home)
    env["TMPDIR"] = str(tmp_dir)
    env["DPREFIX"] = str(dprefix)
    env["RUST_BACKTRACE"] = "1"
    env["CLUD_DARLING_TIER1"] = "1"
    return env


def darling_test_argv(darling_bin: str, harness: PurePath, tests: tuple[str, ...]) -> list[str]:
    """Build single-threaded Darling invocation for a batch of Tier 1 unit tests."""
    return [darling_bin, "shell", harness.as_posix(), "--test-threads=1", "--exact", *tests]


def _pick_tmpfs_base() -> Path:
    shm = Path("/dev/shm")
    if shm.is_dir() and os.access(shm, os.W_OK):
        return shm
    return Path(os.environ.get("RUNNER_TEMP", tempfile.gettempdir()))


def _list_darling_tests(darling_bin: str, harness: PurePath, env: dict[str, str]) -> list[str]:
    result = process.run(
        [darling_bin, "shell", harness.as_posix(), "--list", "--format", "terse"],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return [
        line.removesuffix(": test")
        for line in (result.stdout or "").splitlines()
        if line.endswith(": test")
    ]


def _run_darling_harness(
    darling_bin: str, harness: Path, env: dict[str, str]
) -> tuple[int, dict[str, object]]:
    name = harness_plan.harness_name(harness)
    if classify_harness(harness) == "tier2_only":
        print(f"[tier1-darling] {harness.name}: deferred to Tier 2 KVM (tier2_only harness)")
        return 0, {"harness": harness.name, "classification": "tier2_only", "tier1": 0, "tier2": -1}

    names = _list_darling_tests(darling_bin, harness, env)
    part = partition_tests(name, names)
    print(
        f"[tier1-darling] {harness.name}: {len(part.tier1)} Tier 1 unit tests, "
        f"{len(part.tier2)} deferred to Tier 2 KVM",
        flush=True,
    )
    rc = 0
    for batch in batch_exact_filters(part.tier1):
        res = process.run(darling_test_argv(darling_bin, harness, batch), cwd=ROOT, env=env)
        if res.returncode != 0:
            rc = res.returncode
            break
    summary = {
        "harness": harness.name,
        "classification": "partitioned_lib",
        "tier1": len(part.tier1),
        "tier2": len(part.tier2),
        "tier2_deferred": sorted(part.tier2),
    }
    return rc, summary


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

    base = tmpfs_base or _pick_tmpfs_base()
    report: list[dict[str, object]] = []
    total_tier1 = 0
    failures: list[str] = []
    with tempfile.TemporaryDirectory(prefix="clud-darling-", dir=base) as scratch:
        env = darling_env(os.environ.copy(), Path(scratch))
        for harness in harnesses:
            rc, entry = _run_darling_harness(resolved, harness, env)
            report.append(entry)
            total_tier1 += int(entry["tier1"])
            if rc != 0:
                failures.append(f"{harness.name} (rc={rc})")

    LOG_DIR.mkdir(parents=True, exist_ok=True)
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


def _tier2_pattern_lines() -> list[str]:
    return [rule.pattern for rule in TIER2_KERNEL_SURFACE_RULES]


def build_kvm_guest_script(harness_names: list[str], tier2_only_names: list[str]) -> str:
    """Emit POSIX-sh / bash-3.2 guest script for `zackees/docker-mac-x64` Tier 2."""
    lines = [
        "#!/bin/sh",
        "set +e",
        "mkdir -p /tmp/results /tmp/work/bin /tmp/work/tests /tmp/work/home /tmp/work/tmp",
        "SUMMARY=/tmp/results/summary.txt",
        ': > "$SUMMARY"',
        "FAIL=0",
        "HOME=/tmp/work/home",
        "TMPDIR=/tmp/work/tmp",
        "export HOME TMPDIR",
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
        "ARCH=$(uname -m)",
        'if [ "$ARCH" = x86_64 ]; then record arch pass "$ARCH"; else record arch fail "$ARCH"; fi',
        "",
        f'if curl -fsS -o /tmp/work/bin/clud "{GUEST_HTTP_BASE}/clud"; then',
        "  chmod +x /tmp/work/bin/clud",
        "  record fetch_clud pass",
        "else",
        '  record fetch_clud fail "curl clud failed"',
        "fi",
        "",
        "if [ -x /tmp/work/bin/clud ]; then",
        "  VOUT=$(/tmp/work/bin/clud --version 2>&1)",
        '  case "$VOUT" in',
        '    "clud "*) record version pass "$VOUT" ;;',
        '    *) record version fail "$VOUT" ;;',
        "  esac",
        "  if /tmp/work/bin/clud --help >/tmp/results/help.out 2>&1; then",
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
        "for helper in mock-agent daemon-stub clud-ctrlc-probe tap; do",
        f'  curl -fsS -o "/tmp/work/bin/$helper" "{GUEST_HTTP_BASE}/$helper" \\',
        '    && chmod +x "/tmp/work/bin/$helper" || true',
        "done",
        "CLUD_TEST_BIN_DIR=/tmp/work/bin",
        "CLUD_TEST_BINARY=/tmp/work/bin/clud",
        "CLUD_TEST_MOCK_AGENT_BINARY=/tmp/work/bin/mock-agent",
        "export CLUD_TEST_BIN_DIR CLUD_TEST_BINARY CLUD_TEST_MOCK_AGENT_BINARY",
        "",
        "TIER2_OK=0",
    ]
    for name in tier2_only_names:
        lines.extend(
            [
                f'if curl -fsS -o "/tmp/work/tests/{name}" "{GUEST_HTTP_BASE}/{name}"; then',
                f'  chmod +x "/tmp/work/tests/{name}"',
                f'  "/tmp/work/tests/{name}" --test-threads=1 \\',
                f'    > "/tmp/results/{name}.log" 2>&1 || TIER2_OK=1',
                "else",
                "  TIER2_OK=1",
                "fi",
            ]
        )
    for name in harness_names:
        lines.extend(
            [
                f'if curl -fsS -o "/tmp/work/tests/{name}" "{GUEST_HTTP_BASE}/{name}"; then',
                f'  chmod +x "/tmp/work/tests/{name}"',
                f'  "/tmp/work/tests/{name}" --list --format terse 2>/dev/null \\',
                f'    | sed -n "s/: test$//p" > "/tmp/work/{name}.list"',
                f'  grep -F -f /tmp/work/tier2-patterns.txt "/tmp/work/{name}.list" \\',
                f'    > "/tmp/work/{name}.tier2" || true',
                f'  if [ -s "/tmp/work/{name}.tier2" ]; then',
                f'    xargs -n 50 "/tmp/work/tests/{name}" --test-threads=1 --exact \\',
                f'      < "/tmp/work/{name}.tier2" > "/tmp/results/{name}.log" 2>&1 || TIER2_OK=1',
                "  fi",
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
        if classify_harness(harness) == "tier2_only":
            tier2_only_names.append(harness.name)
        else:
            partitioned_names.append(harness.name)

    (share_dir / "tier2-patterns.txt").write_text(
        "\n".join(_tier2_pattern_lines()) + "\n", encoding="utf-8"
    )
    script = build_kvm_guest_script(partitioned_names, tier2_only_names)
    script_out.parent.mkdir(parents=True, exist_ok=True)
    script_out.write_text(script, encoding="utf-8")
    if github_output is not None:
        delimiter = "CLUD_MACOS_KVM_SCRIPT_EOF"
        with github_output.open("a", encoding="utf-8") as handle:
            handle.write(f"script<<{delimiter}\n{script}\n{delimiter}\n")
    return script_out


def verify_kvm_tier2(collected_dir: Path, guest_exit_code: int) -> dict[str, str]:
    """Verify the Tier 2 KVM guest `summary.txt` and exit code."""
    summary_path = collected_dir / "summary.txt"
    if not summary_path.is_file():
        raise RuntimeError(f"missing KVM guest summary at {summary_path}")
    results: dict[str, str] = {}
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

    args = parser.parse_args(argv)
    if args.command == "run-darling":
        return run_darling_tier1(args.bundle, darling_bin=args.darling_bin)
    if args.command == "prepare-kvm":
        prepare_kvm_tier2(args.bundle, args.share_dir, args.script_out, args.github_output)
        return 0
    try:
        verify_kvm_tier2(args.collected, args.guest_exit_code)
    except RuntimeError as exc:
        print(f"::error::{exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
