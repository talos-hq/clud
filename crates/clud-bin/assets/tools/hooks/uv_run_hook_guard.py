#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# managed-by: clud
"""uv_run_hook_guard.py — warn on bare `uv run` in agent hooks of polyglot repos.

When clud is invoked inside a repo that has BOTH a Cargo workspace AND a
Python project with a `[build-system].build-backend` declaration, this
script scans `.claude/settings.json` (incl. `settings.local.json`) and
`.codex/hooks.json` for `PreToolUse` / `PostToolUse` hook commands that
use bare `uv run …` without one of the safeguard flags
(`--no-project`, `--no-sync`, `--frozen`).

The failure mode this catches:
  - maturin-backed pyproject: every hook fire is a full Rust+PyO3 rebuild
    (minutes per call); cold-cache CI runners exceed the typical 5s hook
    timeout and the guard silently never runs.
  - setuptools-backed pyproject co-existing with Cargo: every hook fire
    is a venv re-sync (seconds per call) plus the same silent-timeout
    risk.

For each offender the script prints a yellow stderr warning naming the
config file, the hook event (PreToolUse / PostToolUse), the matcher,
and the offending command. After printing it sleeps 3 seconds so the
warning is visible before the next hook fires. Always exits 0 — this
is informational, never blocking.

The scanner also follows hook commands one level deep: if the hook
invokes a local repo script (`./ci.sh`, `bash ./test`, `./build`,
etc.) the referenced script is read and grepped for the same anti-
pattern, so a hook that wraps the offender through a shell file gets
flagged too.

Invoked via `"$CLUD_EXE" tool run hooks/uv_run_hook_guard.py` so UV_CACHE_DIR
is pinned to ~/.clud/cache/uv (issue #408 three-layer enforcement) and
managed install lifecycle preserves user edits.
"""

from __future__ import annotations

import json
import os
import re
import sys
import time
from dataclasses import dataclass
from pathlib import Path

# ANSI escape sequences. Yellow for the warning, reset to clear.
# `NO_COLOR` env var (de-facto cross-CLI standard) disables.
def _ansi(seq: str) -> str:
    if os.environ.get("NO_COLOR"):
        return ""
    return seq


YELLOW = _ansi("\x1b[33m")
BOLD = _ansi("\x1b[1m")
RESET = _ansi("\x1b[0m")

# Long-form flags that opt OUT of the project auto-sync. Presence of
# any one of these on a `uv run` invocation makes it safe.
SAFE_UV_RUN_FLAGS = {"--no-project", "--no-sync", "--frozen"}

# Hook event keys we care about.
#
# `Stop` was excluded in v0 on the reasoning that it does not pay the
# per-tool-call cost, so the rebuild penalty is smaller. #972 measured
# the opposite: two Stop fires cost ~600s and ~400s, the second dying
# with an opaque build-backend error. Frequency was never what made
# this expensive — *per-fire* cost is, and one fire that triggers a
# full native build is worse than fifty that re-sync a venv. A Stop
# hook is also the one most likely to run a "quick lint" that is
# secretly a build.
#
# `SessionStart` stays out: it fires once, before the agent works, so
# a sync there is startup cost the user is already paying.
SCANNED_EVENTS = ("PreToolUse", "PostToolUse", "Stop")

# Where the `clud-extern-repos` convention puts dependent checkouts.
#
# Two locations, mirroring `extern_root::known_roots` on the Rust side:
# `<repo>-extern/` beside the repo is current, `<repo>/.extern-repos/` is the
# pre-#986 in-tree location that existing checkouts still use. Looking in only
# one would leave the guard blind for half the users during the migration --
# and being blind is the bug this is fixing.
EXTERN_SUFFIX = "-extern"
LEGACY_EXTERN_DIR = ".extern-repos"

# File extensions we'll dereference one level when a hook command is
# a path to a local repo script. .sh / .bash for POSIX, .cmd / .bat /
# .ps1 for Windows, .py for direct python scripts (which could call
# uv run internally via subprocess).
FOLLOWABLE_SCRIPT_EXTS = {".sh", ".bash", ".cmd", ".bat", ".ps1", ".py"}


@dataclass(frozen=True)
class Offender:
    config_path: Path
    event: str
    matcher: str
    command: str
    indirect_via: Path | None = None  # set when surfaced via a wrapper script
    # The Cargo-backed project(s) a re-sync would build (#1251): the scanned
    # root itself, or the extern checkout(s) a `$PWD`-walking hook can bind to.
    risk_roots: tuple[Path, ...] = ()

    def render(self) -> str:
        loc = (
            f"{self.config_path} → {self.event} ({self.matcher})"
            if not self.indirect_via
            else f"{self.config_path} → {self.event} ({self.matcher}) → {self.indirect_via}"
        )
        roots = ", ".join(str(root) for root in self.risk_roots)
        return (
            f"{YELLOW}{BOLD}[clud] WARNING: bare `uv run` in agent hook{RESET}\n"
            f"  {loc}\n"
            f"  command: {self.command.strip()}\n"
            f"  builds:  {roots}\n"
            f"  fix:     add `--no-project`, `--no-sync`, or `--frozen` to the uv run\n"
        )


def _is_rust_backed(root: Path) -> bool:
    """A checkout whose `uv run` is a Cargo build behind a Python front door."""
    cargo = root / "Cargo.toml"
    pyproject = root / "pyproject.toml"
    if not (cargo.is_file() and pyproject.is_file()):
        return False
    try:
        body = pyproject.read_text(encoding="utf-8")
    except OSError:
        return False
    # Permissive grep — we don't want to depend on tomllib's TOML
    # subset enforcement here, just signal whether the user has a
    # build-system that uv would resolve when it sees the file.
    return re.search(r"(?m)^\s*build-backend\s*=\s*[\"']", body) is not None


def _known_extern_roots(repo_root: Path) -> list[Path]:
    """Both extern-checkout locations, most-preferred first.

    Mirrors `extern_root::known_roots`. The sibling has no parent to live in
    when the repo is at a filesystem root, which is the one case it is absent.
    """
    roots: list[Path] = []
    name = repo_root.name
    if name and repo_root.parent != repo_root:
        roots.append(repo_root.parent / f"{name}{EXTERN_SUFFIX}")
    roots.append(repo_root / LEGACY_EXTERN_DIR)
    return roots


def _extern_rust_checkouts(repo_root: Path) -> list[Path]:
    """Rust-backed dependent projects under `.extern-repos/`.

    #972: the native build a hook triggers need not be *this* repo's. The
    `clud-extern-repos` convention puts a complete sibling project at
    `<repo>/.extern-repos/<name>/`, and a hook wrapper that resolves its
    project root by walking up from `$PWD` binds to whichever project
    contains the shell — during cross-repo work, the dependent one. So the
    parent repo can be pure Python and still have its Stop hook spend ten
    minutes compiling a dependency, which is exactly what #972 recorded.
    """
    found: list[Path] = []
    for extern in _known_extern_roots(repo_root):
        if not extern.is_dir():
            continue
        try:
            children = sorted(child for child in extern.iterdir() if child.is_dir())
        except OSError:
            continue
        found.extend(child for child in children if _is_rust_backed(child))
    return found


def _repo_qualifies(repo_root: Path) -> bool:
    """Gate: scan when a bare `uv run` here could trigger a native build.

    Either this repo is itself a Python+Rust polyglot with a build backend,
    or it has a Rust-backed dependent checkout that a `$PWD`-walking hook
    can bind to. Requiring Cargo.toml at *this* root is what made the guard
    silent through #972. Which hooks the extern case covers is narrowed per
    hook in `_risk_roots` (#1251).
    """
    return _is_rust_backed(repo_root) or bool(_extern_rust_checkouts(repo_root))


# A command that locates its project from the shell's cwd rather than a fixed
# path. Only these can bind to an extern checkout the agent `cd`s into (#972).
_PWD_RELATIVE = re.compile(
    r"\$\{?PWD\b|\$\(\s*pwd\s*\)|`\s*pwd\s*`|%CD%|Get-Location|\bos\.getcwd\(|\bPath\.cwd\(",
    re.IGNORECASE,
)


def _risk_roots(
    command: str, repo_root: Path, rust_root: bool, externs: list[Path]
) -> tuple[Path, ...]:
    """The Cargo-backed root(s) a bare `uv run` in this hook could build.

    #1251: a sibling checkout that merely exists does not make the parent a
    Cargo project. A fixed-path hook resolves the parent's own pyproject, so
    an extern checkout only matters for a `$PWD`-walking hook. This assumes
    the harness starts hooks in the project root, as Claude Code does.
    """
    if rust_root:
        return (repo_root,)
    if externs and _PWD_RELATIVE.search(command):
        return tuple(externs)
    return ()


@dataclass(frozen=True)
class HookEntry:
    event: str
    matcher: str
    command: str


@dataclass(frozen=True)
class HookConfig:
    path: Path
    harness: str


def _iter_hooks_from_claude(config_path: Path) -> list[HookEntry]:
    """Extract hook entries from a Claude settings.json."""
    try:
        data = json.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return []
    hooks = data.get("hooks") if isinstance(data, dict) else None
    if not isinstance(hooks, dict):
        return []
    return _iter_hooks_from_hooks_obj(hooks)


def _iter_hooks_from_codex(config_path: Path) -> list[HookEntry]:
    """Extract hook entries from a Codex hooks.json."""
    try:
        data = json.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return []
    hooks = data.get("hooks") if isinstance(data, dict) else None
    if not isinstance(hooks, dict):
        return []
    return _iter_hooks_from_hooks_obj(hooks)


def _iter_hooks_from_hooks_obj(hooks: dict) -> list[HookEntry]:
    """Common hook extractor for both config shapes.

    The two CLIs share the same schema:
        {"hooks": {"<event>": [{"matcher": "<m>", "hooks": [{"command": "<c>"}]}]}}
    """
    out: list[HookEntry] = []
    for event in SCANNED_EVENTS:
        for matcher_block in hooks.get(event) or []:
            if not isinstance(matcher_block, dict):
                continue
            matcher = str(matcher_block.get("matcher", ""))
            for entry in matcher_block.get("hooks") or []:
                if not isinstance(entry, dict):
                    continue
                command = entry.get("command")
                if isinstance(command, str) and command.strip():
                    out.append(HookEntry(event, matcher, command))
    return out


def _has_bare_uv_run(command: str) -> bool:
    """True iff `command` invokes `uv run` and lacks every safeguard flag."""
    # Word-boundary match so `aiouv run` etc. don't false-positive.
    if not re.search(r"\buv\s+run\b", command):
        return False
    # Tokenize on whitespace; checks the literal flag presence. The
    # CI-typical case is whitespace-separated args, no equals form. We
    # also handle `--foo=bar` for safety since `--no-project` is a
    # bare boolean flag (no value) so equals form isn't legal, but be
    # forgiving on the others.
    tokens = command.split()
    for flag in SAFE_UV_RUN_FLAGS:
        for tok in tokens:
            if tok == flag or tok.startswith(flag + "="):
                return False
    return True


def _resolve_referenced_script(command: str, repo_root: Path) -> Path | None:
    """If the hook command starts with a local repo script, return its path."""
    tokens = command.split()
    if not tokens:
        return None
    # Strip common shell wrappers: `bash ./foo.sh args`, `python ./bar.py`, etc.
    shell_wrappers = {"bash", "sh", "zsh", "python", "python3", "pwsh", "powershell", "cmd"} # names an agent may type; python-name-lint: allow
    i = 0
    while i < len(tokens) - 1 and tokens[i] in shell_wrappers:
        i += 1
    candidate = tokens[i]
    # Strip leading `./` and resolve under repo root.
    if candidate.startswith("./"):
        candidate = candidate[2:]
    # Reject absolute paths and `..` traversal — we only follow scripts
    # that live inside the repo we're scanning.
    if Path(candidate).is_absolute():
        return None
    if ".." in Path(candidate).parts:
        return None
    target = (repo_root / candidate).resolve()
    try:
        # Sanity: resolved path must be under repo_root.
        target.relative_to(repo_root.resolve())
    except ValueError:
        return None
    if not target.is_file():
        return None
    if target.suffix.lower() not in FOLLOWABLE_SCRIPT_EXTS:
        return None
    return target


def _scan_referenced_script(
    script_path: Path,
) -> list[str]:
    """Return command-like lines inside `script_path` that contain bare uv run."""
    try:
        body = script_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return []
    hits: list[str] = []
    for line in body.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if _has_bare_uv_run(stripped):
            hits.append(stripped)
    return hits


def scan(repo_root: Path) -> list[Offender]:  # noqa: C901
    """Run the full scan, returning every offender found."""
    rust_root = _is_rust_backed(repo_root)
    externs = _extern_rust_checkouts(repo_root)
    if not (rust_root or externs):
        return []

    configs: list[HookConfig] = [
        HookConfig(repo_root / ".claude" / "settings.json", "claude"),
        HookConfig(repo_root / ".claude" / "settings.local.json", "claude"),
        HookConfig(repo_root / ".codex" / "hooks.json", "codex"),
    ]

    offenders: list[Offender] = []
    for config in configs:
        config_path = config.path
        if not config_path.is_file():
            continue
        if config.harness == "claude":
            entries = _iter_hooks_from_claude(config_path)
        else:
            entries = _iter_hooks_from_codex(config_path)
        for entry in entries:
            event, matcher, command = entry.event, entry.matcher, entry.command
            if _has_bare_uv_run(command):
                roots = _risk_roots(command, repo_root, rust_root, externs)
                if roots:
                    offenders.append(
                        Offender(
                            config_path=config_path,
                            event=event,
                            matcher=matcher,
                            command=command,
                            risk_roots=roots,
                        )
                    )
                continue
            # The hook doesn't directly call uv run, but it might
            # wrap a local script that does. Dereference one level.
            target = _resolve_referenced_script(command, repo_root)
            if target is None:
                continue
            try:
                # The cwd walk and the `uv run` are usually on different lines.
                body = target.read_text(encoding="utf-8", errors="replace")
            except OSError:
                body = ""
            for hit in _scan_referenced_script(target):
                roots = _risk_roots(f"{command}\n{body}", repo_root, rust_root, externs)
                if not roots:
                    continue
                offenders.append(
                    Offender(
                        config_path=config_path,
                        event=event,
                        matcher=matcher,
                        command=hit,
                        indirect_via=target,
                        risk_roots=roots,
                    )
                )
    return offenders


def main(argv: list[str]) -> int:
    # Single optional arg: the repo root. Defaults to CWD so the
    # clud-side caller doesn't have to compute it.
    repo_root = Path(argv[1]).resolve() if len(argv) > 1 else Path.cwd().resolve()
    offenders = scan(repo_root)
    if not offenders:
        return 0
    sys.stderr.write(
        f"{YELLOW}{BOLD}[clud] uv_run_hook_guard: detected {len(offenders)} "
        f"bare `uv run` invocation(s) in agent hooks that can resolve a "
        f"Cargo-backed Python project (see `builds:` per hook).{RESET}\n"
        "Bare `uv run` walks the tree to pyproject.toml, finds the "
        "build-backend, and triggers a project re-sync (full maturin "
        "rebuild on maturin-backed projects) on every hook fire — "
        "minutes per call, often silently failing past the hook "
        "timeout. Fix each one below.\n\n"
    )
    for off in offenders:
        sys.stderr.write(off.render())
    sys.stderr.write("\n")
    sys.stderr.flush()
    # 3-second pause so the user actually sees the warning before
    # the next tool call obliterates the scrollback.
    time.sleep(3)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
