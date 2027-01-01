"""Indirect process-launch bidirectional ratchet and ToolManifest boundary gate (#3554).

Mirrors ``forge-ci/soldr``'s ``indirect_launch_ratchet.py`` adapted for ``clud``:

1. **Python indirect process launches (AST):**
   - ``os.system``, ``os.popen`` and ``shell=True`` (pinned at 0).
   - ``os.exec*`` (bidirectional zero-slack baseline).
   - Indirect shell/interpreter argv (``sh``, ``bash``, ``dash``, ``zsh``,
     ``cmd``, ``powershell``, ``pwsh``, ``env``) passed to
     ``RunningProcess.run``, ``RunningProcess``, ``process.run``,
     ``process.check_output``, or local helpers (bidirectional zero-slack
     baseline).

2. **Rust production indirect shell launches:**
   - ``CommandSpec::Shell``, ``Command::new`` / ``CommandSpec::Argv`` invoking
     a shell binary outside ``#[cfg(test)]`` and the designated explicit user
     shell owners (``clud_hooks_run.rs``, ``pr_checks.rs``) — bidirectional
     zero-slack baseline.

3. **ToolManifest boundary (`crates/clud-bin/src/tools/<tool>/`):**
   - Every tool directory is declared in ``tools/mod.rs`` and vice versa.
   - Every tool package provides ``manifest.rs`` implementing ``ToolManifest``
     with ``fn render(`` and golden argv tests.
   - Zero process/argv construction or raw escape hatches outside
     ``manifest.rs`` / ``*_manifest.rs``.

Run via ``bash lint`` (see ``ci/lint.py``) or ``python -m ci.indirect_launch_ratchet --report``.
"""

from __future__ import annotations

import argparse
import ast
import re
import sys
from collections import Counter
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parent.parent
PY_PRODUCTION_DIRS = ("src", "ci", ".github/scripts", "bench", "crates/clud-bin/assets/tools")
EXEMPT_PY_SHELL_OWNERS = frozenset(
    {
        "crates/clud-bin/assets/tools/wait/until.py",
    }
)
EXEMPT_RUST_SHELL_OWNERS = frozenset(
    {
        "crates/clud-bin/src/clud_hooks_run.rs",
        "crates/clud-bin/src/pr_checks.rs",
    }
)
TOOLS_ROOT_REL = Path("crates/clud-bin/src/tools")

# Exact bidirectional zero-slack baselines. Lower or remove entries as sites
# migrate; never raise.
PY_OS_EXEC_BASELINE: dict[str, int] = {
    "ci/docker/l4_sudo_matrix/guest_suite.py": 2,
}
PY_INDIRECT_BASELINE: dict[str, int] = {
    "ci/env.py": 1,
    "ci/macos_package.py": 1,
    "ci/sign_windows_release.py": 1,
}
RUST_INDIRECT_BASELINE: dict[str, int] = {
    "crates/clud-bin/src/backend_bootstrap.rs": 2,
    "crates/clud-bin/src/platform/unix/lokr_session.rs": 1,
    "crates/clud-bin/src/secret_prompt/sudo.rs": 1,
    "crates/clud-bin/src/subprocess.rs": 1,
    "crates/clud-bin/src/toast/statusline.rs": 1,
}

# stringly-ok: executable file names, an open vocabulary
SHELL_EXECUTABLES = frozenset(
    {
        "sh",
        "bash",
        "dash",
        "zsh",
        "cmd",
        "cmd.exe",
        "powershell",
        "powershell.exe",
        "pwsh",
        "pwsh.exe",
        "env",
    }
)
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
PY_EXEC_CALLEES = frozenset(
    {
        "RunningProcess",
        "RunningProcess.run",
        "RunningProcess.run_streaming",
        "process.run",
        "process.check_output",
        "ci.process.run",
        "ci.process.check_output",
        "run",
        "_run",
        "run_cmd",
        "run_command",
        "_quiet",
        "_require",
    }
)
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
OS_ZERO_TOLERANCE_CALLEES = frozenset({"os.system", "os.popen"})
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
OS_EXEC_CALLEES = frozenset(
    {
        "os.execl",
        "os.execle",
        "os.execlp",
        "os.execlpe",
        "os.execv",
        "os.execve",
        "os.execvp",
        "os.execvpe",
    }
)
EXCLUDED_RUST_DIR_NAMES = frozenset({"tests", "target"})
MANIFEST_EXACT_NAMES = frozenset({"manifest.rs", "manifest_tests.rs"})
RUST_TOOL_CTORS = (
    "Command::new(",
    "NativeProcess::new(",
    "CommandSpec::Argv(",
    "CommandSpec::Shell(",
    "ManagedSubprocess::start(",
    "ManagedSubprocess::start_separate(",
)
RUST_ARGV_METHODS = (".arg(", ".args(")
RUST_ESCAPE_IDENTS = ("extra_args", "raw_args")

_CFG_TEST_LINE_RE = re.compile(r"^\s*#\[cfg\((?:test|all\([^)]*\btest\b[^)]*\))\)\]")
_MOD_DECL_RE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;")
_RUST_SHELL_CTOR_RE = re.compile(
    r"""(?:Command::new\s*\(|CommandSpec::Argv\s*\(\s*vec!\[)\s*"([^"]+)"|CommandSpec::Shell\s*\("""
)


class FindingKind(Enum):
    PY_OS_SYSTEM = "py-os-system"
    PY_SHELL_TRUE = "py-shell-true"
    PY_OS_EXEC = "py-os-exec"
    PY_INDIRECT_ARGV = "py-indirect-argv"
    RUST_INDIRECT_LAUNCH = "rust-indirect-launch"

    def to_wire(self) -> str:
        return self.value


@dataclass(frozen=True)
class Finding:
    path: str
    line: int
    kind: FindingKind
    detail: str


_IDENT_CHAR = re.compile(r"\w")


def _is_ident_char(ch: str) -> bool:
    return _IDENT_CHAR.fullmatch(ch) is not None


def _callee_name(node: ast.expr) -> str:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        parent = _callee_name(node.value)
        return f"{parent}.{node.attr}" if parent else node.attr
    return ""


def _literal_str(node: ast.expr) -> str | None:
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    return None


def _basename_lower(program: str) -> str:
    return PurePosixPath(program.replace("\\", "/")).name.lower()


def _classify_py_argv(node: ast.expr) -> str | None:
    if not isinstance(node, ast.List | ast.Tuple) or not node.elts:
        return None
    first_lit = _literal_str(node.elts[0])
    if first_lit is not None:
        base = _basename_lower(first_lit)
        if base in SHELL_EXECUTABLES:
            return f"shell:{base}"
    return None


_SHELL_KEYWORD = "shell"


def _has_shell_true(call: ast.Call) -> bool:
    return any(
        kw.arg == _SHELL_KEYWORD and isinstance(kw.value, ast.Constant) and kw.value.value is True
        for kw in call.keywords
    )


class _ArgvBindings(dict[str, str]):
    """Local variable name -> classified shell argv label within a scope."""


def _scope_argv_bindings(scope: ast.AST) -> _ArgvBindings:
    body: list[ast.stmt] = getattr(scope, "body", [])
    bindings = _ArgvBindings()
    for stmt in body:
        if (
            isinstance(stmt, ast.Assign)
            and len(stmt.targets) == 1
            and isinstance(stmt.targets[0], ast.Name)
        ):
            classified = _classify_py_argv(stmt.value)
            if classified is not None:
                bindings[stmt.targets[0].id] = classified
    return bindings


def _scan_py_call(rel_path: str, node: ast.Call, locals_map: _ArgvBindings) -> list[Finding]:
    name = _callee_name(node.func)
    if name in OS_ZERO_TOLERANCE_CALLEES:
        return [Finding(rel_path, node.lineno, FindingKind.PY_OS_SYSTEM, name)]
    if name in OS_EXEC_CALLEES:
        return [Finding(rel_path, node.lineno, FindingKind.PY_OS_EXEC, name)]
    if name not in PY_EXEC_CALLEES:
        return []
    found: list[Finding] = []
    if _has_shell_true(node):
        found.append(
            Finding(rel_path, node.lineno, FindingKind.PY_SHELL_TRUE, f"{name}(shell=True)")
        )
    if node.args:
        arg0 = node.args[0]
        classified = _classify_py_argv(arg0)
        if classified is None and isinstance(arg0, ast.Name):
            classified = locals_map.get(arg0.id)
        if classified is not None:
            found.append(
                Finding(
                    rel_path, node.lineno, FindingKind.PY_INDIRECT_ARGV, f"{name}({classified})"
                )
            )
    return found


def scan_python_source(rel_path: str, source: str) -> list[Finding]:
    tree = ast.parse(source, filename=rel_path)
    seen: set[Finding] = set()
    scopes: list[ast.AST] = [tree]
    for node in ast.walk(tree):
        if isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef):
            scopes.append(node)
    for scope in scopes:
        bindings = _scope_argv_bindings(scope)
        for node in ast.walk(scope):
            if isinstance(node, ast.Call):
                for item in _scan_py_call(rel_path, node, bindings):
                    if (
                        item.kind is FindingKind.PY_INDIRECT_ARGV
                        and rel_path in EXEMPT_PY_SHELL_OWNERS
                    ):
                        continue
                    seen.add(item)
    return sorted(seen, key=lambda item: (item.line, item.kind.to_wire(), item.detail))


def _skip_cfg_test_item(lines: list[str], start: int) -> int:
    total = len(lines)
    j = start + 1
    while j < total:
        stripped = lines[j].strip()
        if not stripped or stripped.startswith("#[") or stripped.startswith("//"):
            j += 1
            continue
        break
    depth = 0
    saw_brace = False
    while j < total:
        code = lines[j].split("//", 1)[0]
        depth += code.count("{") - code.count("}")
        if "{" in code:
            saw_brace = True
        j += 1
        if (saw_brace and depth <= 0) or (not saw_brace and ";" in code):
            break
    return j


def _strip_rust_cfg_test(source: str) -> str:
    lines = source.splitlines(keepends=True)
    out: list[str] = []
    i = 0
    while i < len(lines):
        if _CFG_TEST_LINE_RE.match(lines[i]):
            end = _skip_cfg_test_item(lines, i)
            out.extend(["\n"] * (end - i))
            i = end
        else:
            out.append(lines[i])
            i += 1
    return "".join(out)


def scan_rust_source(rel_path: str, source: str) -> list[Finding]:
    if rel_path in EXEMPT_RUST_SHELL_OWNERS:
        return []
    prod = _strip_rust_cfg_test(source)
    findings: list[Finding] = []
    for match in _RUST_SHELL_CTOR_RE.finditer(prod):
        lineno = prod[: match.start()].count("\n") + 1
        line = prod.splitlines()[lineno - 1]
        if line.lstrip().startswith("//"):
            continue
        program = match.group(1)
        if program is None:
            findings.append(
                Finding(rel_path, lineno, FindingKind.RUST_INDIRECT_LAUNCH, "CommandSpec::Shell")
            )
            continue
        base = _basename_lower(program)
        if base in SHELL_EXECUTABLES:
            findings.append(
                Finding(rel_path, lineno, FindingKind.RUST_INDIRECT_LAUNCH, f"shell:{base}")
            )
    return findings


def _contains_standalone_token(line: str, token: str) -> bool:
    start = 0
    while True:
        pos = line.find(token, start)
        if pos < 0:
            return False
        if pos == 0 or not _is_ident_char(line[pos - 1]):
            return True
        start = pos + len(token)


def _contains_ident(line: str, ident: str) -> bool:
    start = 0
    while True:
        pos = line.find(ident, start)
        if pos < 0:
            return False
        end = pos + len(ident)
        left_ok = pos == 0 or not _is_ident_char(line[pos - 1])
        right_ok = end == len(line) or not _is_ident_char(line[end])
        if left_ok and right_ok:
            return True
        start = end


def _is_manifest_file(name: str) -> bool:
    return (
        name in MANIFEST_EXACT_NAMES
        or name.endswith("_manifest.rs")
        or name.endswith("_manifest_tests.rs")
    )


# stringly: edge
def _audit_tool_manifest_file(tool_name: str, tool_dir: Path) -> list[str]:
    from ci.banned_imports import _rust_code_only

    manifest_path = tool_dir / "manifest.rs"
    if not manifest_path.is_file():
        return [
            f"tools/{tool_name}: missing required manifest.rs implementing ToolManifest (#3554)"
        ]
    text = manifest_path.read_text(encoding="utf-8")
    masked = _rust_code_only(text)
    violations: list[str] = []
    if "ToolManifest for " not in masked or "fn render(" not in masked:
        violations.append(
            f"tools/{tool_name}/manifest.rs: must implement ToolManifest "
            "with fn render(...) (#3554)"
        )
    has_golden = (
        "#[test]" in text
        and (".render(" in text or "render_" in text)
        and ("get_args" in text or "get_program" in text)
    )
    if not has_golden:
        violations.append(f"tools/{tool_name}/manifest.rs: missing golden argv unit tests (#3554)")
    return violations


def _audit_tool_client_file(tools_root: Path, rs_file: Path) -> list[str]:
    from ci.banned_imports import _rust_code_only

    rel = f"tools/{rs_file.relative_to(tools_root).as_posix()}"
    scoped = _strip_rust_cfg_test(rs_file.read_text(encoding="utf-8"))
    masked = _rust_code_only(scoped)
    violations: list[str] = []
    for lineno, line in enumerate(masked.splitlines(), start=1):
        for ctor in RUST_TOOL_CTORS:
            if _contains_standalone_token(line, ctor):
                violations.append(f"{rel}:{lineno}: `{ctor}` forbidden outside manifest.rs (#3554)")
        for method in RUST_ARGV_METHODS:
            if method in line:
                violations.append(
                    f"{rel}:{lineno}: `{method}` forbidden outside manifest.rs (#3554)"
                )
        for escape in RUST_ESCAPE_IDENTS:
            if _contains_ident(line, escape):
                violations.append(
                    f"{rel}:{lineno}: raw argv escape hatch `{escape}` "
                    "forbidden in tool clients (#3554)"
                )
    return violations


def audit_tool_manifest_boundary(tools_root: Path) -> list[str]:
    from ci.banned_imports import _rust_code_only

    mod_rs = tools_root / "mod.rs"
    if not mod_rs.is_file():
        return [f"{tools_root}: missing tools/mod.rs"]
    masked = _rust_code_only(mod_rs.read_text(encoding="utf-8"))
    declared = {
        match.group(1)
        for line in masked.splitlines()
        if (match := _MOD_DECL_RE.match(line)) is not None
    }
    actual_dirs = sorted(entry.name for entry in tools_root.iterdir() if entry.is_dir())
    violations: list[str] = []
    for name in actual_dirs:
        if name not in declared:
            violations.append(f"tools/{name}: orphaned tool directory not declared in tools/mod.rs")
    for mod_name in sorted(declared):
        if not (tools_root / mod_name).is_dir() and not (tools_root / f"{mod_name}.rs").is_file():
            violations.append(f"tools/mod.rs: declares `mod {mod_name};` but no module exists")
    for tool_name in actual_dirs:
        tool_dir = tools_root / tool_name
        violations.extend(_audit_tool_manifest_file(tool_name, tool_dir))
        for rs_file in sorted(tool_dir.rglob("*.rs")):
            if not _is_manifest_file(rs_file.name):
                violations.extend(_audit_tool_client_file(tools_root, rs_file))
    return violations


def is_python_production_file(rel: str) -> bool:
    name = PurePosixPath(rel).name
    return not (name.startswith("test_") or name.endswith("_test.py"))


def is_rust_production_file(rel: str) -> bool:
    if "/src/" not in f"/{rel}":
        return False
    if rel.endswith("_tests.rs") or rel.endswith("/tests.rs"):
        return False
    return EXCLUDED_RUST_DIR_NAMES.isdisjoint(rel.split("/"))


def collect_repo_findings(repo_root: Path = ROOT) -> list[Finding]:
    findings: list[Finding] = []
    for py_dir in PY_PRODUCTION_DIRS:
        base = repo_root / py_dir
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.py")):
            rel = path.relative_to(repo_root).as_posix()
            if is_python_production_file(rel):
                findings.extend(
                    scan_python_source(rel, path.read_text(encoding="utf-8", errors="replace"))
                )
    crates_dir = repo_root / "crates"
    if crates_dir.is_dir():
        for path in sorted(crates_dir.glob("*/src/**/*.rs")):
            rel = path.relative_to(repo_root).as_posix()
            if is_rust_production_file(rel):
                findings.extend(
                    scan_rust_source(rel, path.read_text(encoding="utf-8", errors="replace"))
                )
    return findings


def evaluate_ratchet(actual: dict[str, int], baseline: dict[str, int], label: str) -> list[str]:
    errors: list[str] = []
    for path, count in sorted(actual.items()):
        expected = baseline.get(path, 0)
        if count > expected:
            errors.append(f"  {path}: found {count} {label} site(s) (baseline: {expected})")
        elif count < expected:
            errors.append(
                f"  {path}: found {count} {label} site(s), below baseline {expected} "
                f"— lower `{path!r}: {expected}` to `{count}`"
            )
    for path, expected in sorted(baseline.items()):
        if expected > 0 and path not in actual:
            errors.append(
                f"  {path}: baseline expects {expected} {label} site(s) but found 0 "
                "— remove stale entry"
            )
    return errors


def check_repo(repo_root: Path = ROOT) -> list[str]:
    findings = collect_repo_findings(repo_root)
    failures: list[str] = []
    py_exec_counts: Counter[str] = Counter()
    py_indirect_counts: Counter[str] = Counter()
    rust_indirect_counts: Counter[str] = Counter()

    for item in findings:
        if item.kind in (FindingKind.PY_OS_SYSTEM, FindingKind.PY_SHELL_TRUE):
            failures.append(
                f"Forbidden Python shell launch (zero tolerance, #3554): "
                f"{item.path}:{item.line} `{item.detail}`"
            )
        elif item.kind is FindingKind.PY_OS_EXEC:
            py_exec_counts[item.path] += 1
        elif item.kind is FindingKind.PY_INDIRECT_ARGV:
            py_indirect_counts[item.path] += 1
        elif item.kind is FindingKind.RUST_INDIRECT_LAUNCH:
            rust_indirect_counts[item.path] += 1

    for label, actual, baseline in (
        ("Python os.exec*", dict(py_exec_counts), PY_OS_EXEC_BASELINE),
        ("Python indirect shell", dict(py_indirect_counts), PY_INDIRECT_BASELINE),
        ("Rust indirect shell", dict(rust_indirect_counts), RUST_INDIRECT_BASELINE),
    ):
        errs = evaluate_ratchet(actual, baseline, label)
        if errs:
            failures.append(f"{label} ratchet mismatch (#3554):\n" + "\n".join(errs))

    boundary = audit_tool_manifest_boundary(repo_root / TOOLS_ROOT_REL)
    if boundary:
        failures.append("ToolManifest boundary violations (#3554):\n  " + "\n  ".join(boundary))
    return failures


def _print_report(repo_root: Path = ROOT) -> None:
    findings = collect_repo_findings(repo_root)
    print(f"indirect_launch_ratchet: {len(findings)} finding(s)")
    for item in findings:
        print(f"  - [{item.kind.value}] {item.path}:{item.line}: {item.detail}")
    boundary = audit_tool_manifest_boundary(repo_root / TOOLS_ROOT_REL)
    print(f"ToolManifest boundary violations: {len(boundary)}")
    for msg in boundary:
        print(f"  - {msg}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Indirect launch ratchet + ToolManifest gate.")
    parser.add_argument("--report", action="store_true", help="print inventory and exit 0")
    args = parser.parse_args(argv)
    if args.report:
        _print_report()
        return 0
    failures = check_repo()
    if not failures:
        print("indirect_launch_ratchet: OK (all ratchets matched and ToolManifest boundary clean).")
        return 0
    for msg in failures:
        print(msg, file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
