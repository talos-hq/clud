#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""detect_gate.py: local gate, attestation, CI surface, and stacking detection for /grind.

Usage:
  detect_gate.py [--repo PATH] [--github-repo OWNER/REPO] [--base BRANCH] [--no-network]

Prints one JSON object the router copies into preflight and coordinator args
(talos-hq/clud#2873, #3163):

  {"gate": {"push": "./push" | null, "commands": [...]},
   "land": "merge_queue" | "merge" | "auto",
   "kind": "push_script" | "rust" | "scripts" | "none",
   "attestation": {"mode": "enforcing" | "shadow" | "none", "fast_path_pr": bool, ...},
   "ci_surface": {"pr_workflows": int, "draft_guarded_pr_workflows": int, ...},
   "stacking": {"recommended": bool, "default_size": 5 | 1, "holding_mode": ..., "reason": ...},
   "why": [...]}

Order of preference, fastest proof first:
  1. A `./push` script: it runs the repository's attested lanes and pushes,
     so the attestation lands on the pushed head and hosted CI can reduce
     the proven work. Nothing else is needed before it.
  2. A Rust workspace: `soldr lint --host-only` and host unit tests through
     soldr in porcelain mode. Cross-target lanes stay in hosted CI.
  3. The repository's `./lint` and `./test` scripts.

`land` is `merge_queue` when the base branch's rules include a merge queue,
`merge` when they do not, and `auto` with --no-network or when GitHub cannot
be read (the chaperone's pr_merge.py picks the right mutation either way).
Exit codes: 0 printed, 2 usage error.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NewType, TypedDict

from running_process import PIPE, RunningProcess, TimeoutExpired

# A serialized enum member, and prose, as they appear in the printed JSON.
WireTag = NewType("WireTag", str)
FreeText = NewType("FreeText", str)


class GateKind(Enum):
    PUSH_SCRIPT = "push_script"
    RUST = "rust"
    SCRIPTS = "scripts"
    NONE = "none"

    def to_wire(self) -> WireTag:
        return WireTag(self.value)


class LandMode(Enum):
    MERGE_QUEUE = "merge_queue"
    MERGE = "merge"
    AUTO = "auto"

    def to_wire(self) -> WireTag:
        return WireTag(self.value)


class AttestationMode(Enum):
    ENFORCING = "enforcing"
    SHADOW = "shadow"
    NONE = "none"

    def to_wire(self) -> WireTag:
        return WireTag(self.value)


class Binding(Enum):
    INPUT_KEYED = "input_keyed"
    EXACT = "exact"
    NONE = "none"

    def to_wire(self) -> WireTag:
        return WireTag(self.value)


class HoldingMode(Enum):
    DRAFT_PR = "draft_pr"
    BRANCH_ONLY = "branch_only"
    LOCAL_BRANCH = "local_branch"

    def to_wire(self) -> WireTag:
        return WireTag(self.value)


class GateWire(TypedDict):
    push: str | None
    commands: list[str]


class AttestationWire(TypedDict):
    mode: WireTag
    fast_path_pr: bool
    binding: WireTag
    push_supports_draft: bool
    push_supports_no_pr: bool
    push_supports_replace_head: bool
    trust_surface_paths: list[str]


class CiSurfaceWire(TypedDict):
    pr_workflows: int
    draft_guarded_pr_workflows: int
    merge_group_workflows: int
    unfiltered_push_workflows: int


class StackingWire(TypedDict):
    recommended: bool
    default_size: int
    holding_mode: WireTag
    reason: FreeText


class DetectionWire(TypedDict):
    gate: GateWire
    kind: WireTag
    land: WireTag
    attestation: AttestationWire
    ci_surface: CiSurfaceWire
    stacking: StackingWire
    why: list[str]


@dataclass(frozen=True)
class CiSurface:
    """Counts of workflow triggers in a repository's .github/workflows."""

    pr_workflows: int = 0
    draft_guarded_pr_workflows: int = 0
    merge_group_workflows: int = 0
    unfiltered_push_workflows: int = 0

    def to_wire(self) -> CiSurfaceWire:
        return {
            "pr_workflows": self.pr_workflows,
            "draft_guarded_pr_workflows": self.draft_guarded_pr_workflows,
            "merge_group_workflows": self.merge_group_workflows,
            "unfiltered_push_workflows": self.unfiltered_push_workflows,
        }


@dataclass(frozen=True)
class Attestation:
    mode: AttestationMode
    fast_path_pr: bool
    binding: Binding
    push_supports_draft: bool
    push_supports_no_pr: bool
    push_supports_replace_head: bool

    def to_wire(self) -> AttestationWire:
        return {
            "mode": self.mode.to_wire(),
            "fast_path_pr": self.fast_path_pr,
            "binding": self.binding.to_wire(),
            "push_supports_draft": self.push_supports_draft,
            "push_supports_no_pr": self.push_supports_no_pr,
            "push_supports_replace_head": self.push_supports_replace_head,
            "trust_surface_paths": list(TRUST_SURFACE_PATHS),
        }


@dataclass(frozen=True)
class Stacking:
    recommended: bool
    default_size: int
    holding_mode: HoldingMode
    reason: FreeText

    def to_wire(self) -> StackingWire:
        return {
            "recommended": self.recommended,
            "default_size": self.default_size,
            "holding_mode": self.holding_mode.to_wire(),
            "reason": self.reason,
        }


@dataclass(frozen=True)
class BaseGate:
    push: str | None
    commands: list[str]
    kind: GateKind
    why: list[str]


@dataclass(frozen=True)
class Detection:
    base_gate: BaseGate
    land: LandMode
    attestation: Attestation
    ci_surface: CiSurface
    stacking: Stacking

    def to_wire(self) -> DetectionWire:
        return {
            "gate": {"push": self.base_gate.push, "commands": self.base_gate.commands},
            "kind": self.base_gate.kind.to_wire(),
            "land": self.land.to_wire(),
            "attestation": self.attestation.to_wire(),
            "ci_surface": self.ci_surface.to_wire(),
            "stacking": self.stacking.to_wire(),
            "why": self.base_gate.why,
        }


TRUST_SURFACE_PATHS = [
    ".github/**",
    "ci-attestations.yml",
    "push",
    "ci.toml",
    "local-gate.toml",
    "Cargo.toml",
    "rust-toolchain*",
]

_YAML_KEY_SEPARATOR = ":"
_LINT_ONLY_TOKENS = ("lint", "clippy", "dylint", "rustfmt", "fmt", "format", "ruff", "static")
_DRAFT_GUARD_RE = re.compile(
    r"^\s*if\s*:\s*.*(?:\!\s*github\.event\.pull_request\.draft\b"
    r"|github\.event\.pull_request\.draft\s*==\s*false\b)",
    re.MULTILINE,
)


def _gh_stdout(argv: list[str]) -> str | None:
    try:
        res = RunningProcess.run(
            ["gh", *argv],
            stdout=PIPE,
            stderr=PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=30,
            check=False,
        )
    except (TimeoutExpired, OSError):
        return None
    return res.stdout if res.returncode == 0 else None


def parse_branch_rules(text: str) -> LandMode:
    """How GitHub's rules for the base branch say a PR lands; AUTO when unreadable."""
    try:
        rules = json.loads(text)
    except json.JSONDecodeError:
        return LandMode.AUTO
    if not isinstance(rules, list):
        return LandMode.AUTO
    if any(isinstance(r, dict) and r.get("type") == "merge_queue" for r in rules):
        return LandMode.MERGE_QUEUE
    return LandMode.MERGE


def merge_queue(github_repo: str, base: str) -> LandMode:
    rules = _gh_stdout(["api", f"repos/{github_repo}/rules/branches/{base}"])
    return parse_branch_rules(rules) if rules else LandMode.AUTO


def is_rust(repo: Path) -> bool:
    cargo = repo / "Cargo.toml"
    if not cargo.is_file():
        return False
    text = cargo.read_text(encoding="utf-8", errors="replace")
    return "[workspace]" in text or "[package]" in text


def _read_text(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8", errors="replace") if path.is_file() else ""
    except OSError:
        return ""


def _push_help_corpus(repo: Path) -> str:
    parts = [_read_text(repo / "push"), _read_text(repo / "ci" / "push.py")]
    parts.append(_read_text(repo / "ci" / "push_prooft.py"))
    return "\n".join(parts)


def _yaml_section(text: str, section: str) -> str:
    """Return indented lines under a top-level YAML mapping key."""
    lines = text.splitlines()
    collecting = False
    out: list[str] = []
    for raw in lines:
        stripped = raw.split("#", 1)[0].rstrip()
        if not stripped:
            continue
        if not raw[0].isspace():
            if stripped.startswith(f"{section}:"):
                collecting = True
                rest = stripped.split(":", 1)[1].strip()
                if rest and rest != "{}":
                    out.append(rest)
                continue
            if collecting:
                break
        elif collecting:
            out.append(stripped)
    return "\n".join(out)


def _jobs_cover_non_lint(jobs_block: str) -> bool:
    """True when ci-attestations.yml maps at least one direct non-lint (build/test) job."""
    lines = [ln for ln in jobs_block.splitlines() if ln.strip() and not ln.strip().startswith("-")]
    if not lines:
        return False
    min_indent = min(len(ln) - len(ln.lstrip()) for ln in lines)
    for line in lines:
        if len(line) - len(line.lstrip()) != min_indent:
            continue
        key = re.split(r":(?:\s|$)", line.strip(), maxsplit=1)[0].strip().lower()
        if key and not any(tok in key for tok in _LINT_ONLY_TOKENS):
            return True
    return False


def parse_declared_mode(policy: str) -> AttestationMode:
    """The policy's `mode:`; anything but an off or shadow spelling enforces."""
    match = re.search(r"(?m)^mode\s*:\s*(\S+)", policy)
    declared = match.group(1).strip("'\"").lower() if match else ""
    if declared in {"none", "off", "disabled"}:
        return AttestationMode.NONE
    return AttestationMode.SHADOW if declared == "shadow" else AttestationMode.ENFORCING


def detect_attestation(repo: Path) -> Attestation:
    corpus = _push_help_corpus(repo)
    policy = _read_text(repo / "ci-attestations.yml")
    has_producer = (repo / "push").is_file() or (repo / "ci" / "attest.py").is_file()
    mode = parse_declared_mode(policy) if policy and has_producer else AttestationMode.NONE
    binding = Binding.NONE
    fast_path_pr = False
    if mode is not AttestationMode.NONE:
        jobs_block = _yaml_section(policy, "jobs")
        if not jobs_block.strip():
            mode = AttestationMode.SHADOW
        keyed = re.search(r"(?m)^\s+inputs\s*:", _yaml_section(policy, "lanes"))
        binding = Binding.INPUT_KEYED if keyed else Binding.EXACT
        fast_path_pr = mode is AttestationMode.ENFORCING and _jobs_cover_non_lint(jobs_block)

    return Attestation(
        mode=mode,
        fast_path_pr=fast_path_pr,
        binding=binding,
        push_supports_draft="--draft" in corpus,
        push_supports_no_pr="--no-pr" in corpus,
        push_supports_replace_head="--replace-remote-head" in corpus,
    )


def _on_block(text: str) -> str:
    """Extract the `on:` trigger block from a GitHub Actions workflow."""
    m = re.search(r"(?m)^(?:\"on\"|'on'|on)\s*:(.*)$", text)
    if not m:
        return ""
    inline = m.group(1).split("#", 1)[0].strip()
    if inline:
        return inline
    start = m.end() + 1
    out: list[str] = []
    for raw in text[start:].splitlines():
        clean = raw.split("#", 1)[0].rstrip()
        if not clean:
            continue
        if not raw[0].isspace():
            break
        out.append(clean)
    return "\n".join(out)


def _trigger_subblock(on_text: str, name: str) -> str | None:
    """Return the child lines under trigger `name:` in an `on:` block, or None if absent."""
    if on_text.startswith("[") or not ("\n" in on_text or _YAML_KEY_SEPARATOR in on_text):
        return "" if re.search(rf"\b{re.escape(name)}\b", on_text) else None
    lines = on_text.splitlines()
    found_indent: int | None = None
    out: list[str] = []
    for line in lines:
        indent = len(line) - len(line.lstrip())
        stripped = line.strip()
        if found_indent is None:
            if re.match(rf"^{re.escape(name)}\s*:", stripped):
                found_indent = indent
                rest = stripped.split(":", 1)[1].strip()
                if rest:
                    out.append(rest)
        elif indent <= found_indent:
            break
        else:
            out.append(line)
    return "\n".join(out) if found_indent is not None else None


def _yaml_list_values(block: str, key: str) -> list[str] | None:
    """Parse inline `[a, b]` or block `- a` list values under `key:`."""
    inline = re.search(rf"(?m)^\s*{re.escape(key)}\s*:\s*\[([^\]]*)\]", block)
    if inline:
        return [v.strip().strip("'\"") for v in inline.group(1).split(",") if v.strip()]
    lines = block.splitlines()
    found_indent: int | None = None
    items: list[str] = []
    for line in lines:
        indent = len(line) - len(line.lstrip())
        stripped = line.strip()
        if found_indent is None:
            if re.match(rf"^{re.escape(key)}\s*:\s*$", stripped):
                found_indent = indent
        elif indent <= found_indent:
            break
        elif stripped.startswith("-"):
            val = stripped[1:].strip().strip("'\"")
            if val:
                items.append(val)
    return items if found_indent is not None else None


def _is_closed_only_pr(pr_block: str) -> bool:
    types = _yaml_list_values(pr_block, "types")
    if not types:
        return False
    return not (set(types) & {"opened", "synchronize", "reopened"})


def _matches_base(pr_block: str, base: str) -> bool:
    ignored = _yaml_list_values(pr_block, "branches-ignore")
    if ignored and any(b in {base, "*", "**"} for b in ignored):
        return False
    branches = _yaml_list_values(pr_block, "branches")
    if not branches:
        return True
    return any(b in {base, "*", "**"} for b in branches)


def _all_jobs_draft_guarded(text: str) -> bool:
    """True only when every top-level job under `jobs:` explicitly guards `!draft`."""
    jobs_block = _yaml_section(text, "jobs")
    lines = [ln for ln in jobs_block.splitlines() if ln.strip()]
    if not lines:
        return False
    min_indent = min(len(ln) - len(ln.lstrip()) for ln in lines)
    bodies: list[list[str]] = []
    for ln in lines:
        if len(ln) - len(ln.lstrip()) == min_indent and _YAML_KEY_SEPARATOR in ln:
            bodies.append([ln])
        elif bodies:
            bodies[-1].append(ln)
    return bool(bodies) and all(_DRAFT_GUARD_RE.search("\n".join(b)) for b in bodies)


def _has_filter_keys(push_block: str) -> bool:
    return bool(re.search(r"\b(?:branches|branches-ignore|tags|tags-ignore)\s*:", push_block))


def detect_ci_surface(repo: Path, *, base: str = "main") -> CiSurface:
    wf_dir = repo / ".github" / "workflows"
    pr_wfs = 0
    draft_guarded = 0
    merge_group_wfs = 0
    unfiltered_push_wfs = 0
    if not wf_dir.is_dir():
        return CiSurface()
    for path in sorted(wf_dir.iterdir()):
        if path.suffix not in {".yml", ".yaml"} or not path.is_file():
            continue
        text = _read_text(path)
        on_text = _on_block(text)
        if not on_text:
            continue
        pr_block = _trigger_subblock(on_text, "pull_request")
        is_active_pr = (
            pr_block is not None
            and not _is_closed_only_pr(pr_block)
            and _matches_base(pr_block, base)
        )
        if is_active_pr:
            pr_wfs += 1
            if _all_jobs_draft_guarded(text):
                draft_guarded += 1
        if _trigger_subblock(on_text, "merge_group") is not None:
            merge_group_wfs += 1
        push_block = _trigger_subblock(on_text, "push")
        if push_block is not None and not _has_filter_keys(push_block):
            unfiltered_push_wfs += 1
    return CiSurface(
        pr_workflows=pr_wfs,
        draft_guarded_pr_workflows=draft_guarded,
        merge_group_workflows=merge_group_wfs,
        unfiltered_push_workflows=unfiltered_push_wfs,
    )


def _select_holding_mode(attestation: Attestation, ci_surface: CiSurface) -> HoldingMode:
    pr_wfs = ci_surface.pr_workflows
    all_guarded = pr_wfs > 0 and ci_surface.draft_guarded_pr_workflows == pr_wfs
    fast_draft = attestation.fast_path_pr and attestation.push_supports_draft
    if pr_wfs == 0 or all_guarded or fast_draft:
        return HoldingMode.DRAFT_PR
    if ci_surface.unfiltered_push_workflows == 0:
        return HoldingMode.BRANCH_ONLY
    return HoldingMode.LOCAL_BRANCH


def detect_stacking(
    *,
    kind: GateKind,
    land: LandMode,
    attestation: Attestation,
    ci_surface: CiSurface,
) -> Stacking:
    has_merge_queue = land is LandMode.MERGE_QUEUE or (
        land is LandMode.AUTO and ci_surface.merge_group_workflows > 0
    )
    has_hosted_ci = has_merge_queue or ci_surface.pr_workflows > 0
    recommended = has_hosted_ci and kind is not GateKind.NONE
    holding_mode = _select_holding_mode(attestation, ci_surface)
    if recommended:
        reason = (
            f"hosted CI/queue present with {kind.to_wire()} local gate; "
            f"{holding_mode.to_wire()} holding cuts PR CI and merge-queue runs ~5x"
        )
    elif not has_hosted_ci:
        reason = "no hosted PR workflows or merge queue detected; single PRs have no CI overhead"
    else:
        reason = "no repo-level local gate detected; single PRs isolate remote CI failures"
    return Stacking(
        recommended=recommended,
        default_size=5 if recommended else 1,
        holding_mode=holding_mode,
        reason=FreeText(reason),
    )


def _detect_base_gate(repo: Path) -> BaseGate:
    why: list[str] = []
    if (repo / "push").is_file():
        why.append(
            "./push exists: it proves the attested lanes and pushes, so it is the whole gate"
        )
        return BaseGate("./push", [], GateKind.PUSH_SCRIPT, why)
    if is_rust(repo):
        why.append("Rust workspace without ./push: host lint and host unit tests through soldr")
        cmds = [
            "soldr lint --host-only",
            "SOLDR_PORCELAIN=1 soldr cargo test --workspace",
        ]
        return BaseGate(None, cmds, GateKind.RUST, why)
    cmds = [f"./{name}" for name in ("lint", "test") if (repo / name).is_file()]
    if cmds:
        why.append(
            "repository scripts; the router may narrow ./test to a faster mode from questions"
        )
        return BaseGate(None, cmds, GateKind.SCRIPTS, why)
    why.append("no ./push, Rust workspace or ./lint/./test: the worker uses its focused test only")
    return BaseGate(None, [], GateKind.NONE, why)


def detect(repo: Path, *, base: str = "main", land: LandMode = LandMode.AUTO) -> Detection:
    base_gate = _detect_base_gate(repo)
    attestation = detect_attestation(repo)
    ci_surface = detect_ci_surface(repo, base=base)
    stacking = detect_stacking(
        kind=base_gate.kind, land=land, attestation=attestation, ci_surface=ci_surface
    )
    return Detection(base_gate, land, attestation, ci_surface, stacking)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n", 1)[0])
    ap.add_argument("--repo", type=Path, default=Path.cwd())
    ap.add_argument("--github-repo", help="OWNER/REPO, to read the base branch's merge-queue rule")
    ap.add_argument("--base", default="main")
    ap.add_argument("--no-network", action="store_true")
    ns = ap.parse_args(argv)
    if not ns.repo.is_dir():
        print(f"not a directory: {ns.repo}", file=sys.stderr)
        return 2
    land = (
        LandMode.AUTO
        if ns.no_network or not ns.github_repo
        else merge_queue(ns.github_repo, ns.base)
    )
    out = detect(ns.repo.resolve(), base=ns.base, land=land)
    print(json.dumps(out.to_wire(), indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
