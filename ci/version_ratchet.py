#!/usr/bin/env python
"""GEN-046 version-gated policy ratchets and feature-flag GC (`ci/version_ratchet.py`).

Binds two version-gated lifecycle surfaces to typed numeric `SemVer` read from
`Cargo.toml` (`[workspace.package].version`) and `pyproject.toml` (`[project].version`):

1. `ci/py_lint_baseline.json` (`version_caps`): freezes `PY-002` debt at version `N`
   and enforces burn-down caps at `at_version` milestones down to `max_total: 0`.
2. `ci/feature_flags.json` (`feature_gates`): tracks temporary rollout switches
   (`{ id, introduced_at, promote_at, owner_issue, paths }`) and fails CI once
   `current_version >= promote_at` until the flag is promoted/removed and deleted
   from the manifest.
"""

from __future__ import annotations

import argparse
import itertools
import json
import re
import sys
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol, cast

import tomllib

from ci.ci_types import parse_object

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_BASELINE_PATH = ROOT / "ci" / "py_lint_baseline.json"
DEFAULT_FLAGS_PATH = ROOT / "ci" / "feature_flags.json"


class _JsonMapping(Protocol):
    def __getitem__(self, key: str, /) -> object: ...

    def __contains__(self, key: object, /) -> bool: ...


_SEMVER_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)(?:[-+].*)?$")


@dataclass(frozen=True, order=True)
class SemVer:
    """Numerically ordered `major.minor.patch` semantic version."""

    major: int
    minor: int
    patch: int

    @classmethod
    def parse(cls, raw: str) -> SemVer:
        match = _SEMVER_RE.fullmatch(raw.strip())
        if match is None:
            raise ValueError(f"invalid SemVer: {raw!r}")
        return cls(int(match.group(1)), int(match.group(2)), int(match.group(3)))

    def __str__(self) -> str:
        return f"{self.major}.{self.minor}.{self.patch}"


@dataclass(frozen=True)
class VersionCap:
    """One tightening debt ceiling triggered at `at_version`."""

    at_version: SemVer
    max_total: int
    issue: str


@dataclass(frozen=True)
class FeatureGate:
    """One version-gated feature flag scheduled for promotion/GC at `promote_at`."""

    id: str
    introduced_at: SemVer
    promote_at: SemVer
    owner_issue: str
    paths: tuple[str, ...] = ()


@dataclass(frozen=True)
class RatchetReport:
    """Typed result of evaluating version-gated policy ratchets and feature gates."""

    current_version: SemVer
    baseline_total: int
    violations: tuple[str, ...]

    @property
    def ok(self) -> bool:
        return not self.violations


def parse_cargo_version(text: str) -> SemVer:
    raw = parse_object(tomllib.loads(text)).child("workspace").child("package").text("version")
    if raw is None:
        raise ValueError("Cargo.toml missing [workspace.package].version")
    return SemVer.parse(raw)


def parse_pyproject_version(text: str) -> SemVer | None:
    raw = parse_object(tomllib.loads(text)).child("project").text("version")
    return None if raw is None else SemVer.parse(raw)


def read_workspace_version(repo_root: Path = ROOT) -> SemVer:
    """Read and verify lockstep SemVer across `Cargo.toml` and `pyproject.toml`."""
    cargo_ver = parse_cargo_version((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    pyproject_path = repo_root / "pyproject.toml"
    if pyproject_path.is_file():
        py_ver = parse_pyproject_version(pyproject_path.read_text(encoding="utf-8"))
        if py_ver is not None and py_ver != cargo_ver:
            raise ValueError(f"version mismatch: Cargo.toml={cargo_ver} vs pyproject.toml={py_ver}")
    return cargo_ver


def parse_baseline_total(doc: _JsonMapping) -> int:
    """Return total baselined violation count across all rules in `py_lint_baseline.json`."""
    rules = doc["rules"] if "rules" in doc else None
    if not isinstance(rules, dict):
        return 0
    total = 0
    for rule_map in cast(dict[str, object], rules).values():
        if isinstance(rule_map, dict):
            for count in cast(dict[str, object], rule_map).values():
                if isinstance(count, int) and not isinstance(count, bool):
                    total += count
    return total


def parse_version_caps(doc: _JsonMapping) -> tuple[VersionCap, ...]:
    """Parse typed `version_caps` milestones from a ratchet baseline document."""
    raw_caps = doc["version_caps"] if "version_caps" in doc else None
    if raw_caps is None:
        return ()
    if not isinstance(raw_caps, list):
        raise ValueError("version_caps must be a list")
    caps: list[VersionCap] = []
    for item in cast(list[object], raw_caps):
        if not isinstance(item, dict):
            raise ValueError("each version_caps entry must be an object")
        m = cast(dict[str, object], item)
        at_raw = m.get("at_version")
        max_raw = m.get("max_total")
        issue_raw = m.get("issue")
        if not isinstance(at_raw, str) or not isinstance(max_raw, int) or isinstance(max_raw, bool):
            raise ValueError(f"invalid version_cap entry: {item!r}")
        if not isinstance(issue_raw, str) or not issue_raw.strip():
            raise ValueError(f"version_cap missing issue: {item!r}")
        caps.append(
            VersionCap(
                at_version=SemVer.parse(at_raw),
                max_total=max_raw,
                issue=issue_raw.strip(),
            )
        )
    return tuple(caps)


def parse_feature_gates(doc: _JsonMapping) -> tuple[FeatureGate, ...]:
    """Parse typed `feature_gates` from `ci/feature_flags.json`."""
    raw_gates = doc["feature_gates"] if "feature_gates" in doc else None
    if raw_gates is None:
        return ()
    if not isinstance(raw_gates, list):
        raise ValueError("feature_gates must be a list")
    gates: list[FeatureGate] = []
    for item in cast(list[object], raw_gates):
        if not isinstance(item, dict):
            raise ValueError("each feature_gates entry must be an object")
        m = cast(dict[str, object], item)
        gate_id = m.get("id")
        intro = m.get("introduced_at")
        promote = m.get("promote_at")
        owner = m.get("owner_issue")
        raw_paths = m.get("paths", [])
        if (
            not isinstance(gate_id, str)
            or not gate_id.strip()
            or not isinstance(intro, str)
            or not isinstance(promote, str)
            or not isinstance(owner, str)
            or not owner.strip()
            or not isinstance(raw_paths, list)
        ):
            raise ValueError(f"invalid feature_gate entry: {item!r}")
        paths = tuple(str(p) for p in cast(list[object], raw_paths))
        gates.append(
            FeatureGate(
                id=gate_id.strip(),
                introduced_at=SemVer.parse(intro),
                promote_at=SemVer.parse(promote),
                owner_issue=owner.strip(),
                paths=paths,
            )
        )
    return tuple(gates)


@dataclass(frozen=True)
class DebtBaseline:
    """The parts of `py_lint_baseline.json` the ratchet reads."""

    total: int
    caps: tuple[VersionCap, ...]


def parse_debt_baseline(text: str) -> DebtBaseline:
    doc = json.loads(text)
    return DebtBaseline(parse_baseline_total(doc), parse_version_caps(doc))


def parse_feature_flags(text: str) -> tuple[FeatureGate, ...]:
    doc = json.loads(text)
    return parse_feature_gates(doc)


def validate_version_caps_schema(caps: Sequence[VersionCap]) -> list[str]:
    """Ensure caps have strictly increasing SemVer and non-increasing `max_total` ending at 0."""
    errors: list[str] = []
    if not caps:
        return ["version_caps must declare at least one milestone terminating at max_total=0"]
    for prev, cur in itertools.pairwise(caps):
        if cur.at_version <= prev.at_version:
            errors.append(
                f"version_caps must strictly increase: {cur.at_version} <= {prev.at_version}"
            )
        if cur.max_total > prev.max_total:
            errors.append(
                f"version_caps max_total must not increase: {cur.max_total} > {prev.max_total}"
            )
    if caps[-1].max_total != 0:
        errors.append(f"final version_cap must terminate at max_total=0, got {caps[-1].max_total}")
    return errors


def validate_feature_gates_schema(gates: Sequence[FeatureGate]) -> list[str]:
    """Ensure every feature gate has `promote_at > introduced_at`."""
    errors: list[str] = []
    for gate in gates:
        if gate.promote_at <= gate.introduced_at:
            errors.append(
                f"feature gate {gate.id!r}: promote_at ({gate.promote_at}) must be > "
                f"introduced_at ({gate.introduced_at})"
            )
    return errors


def evaluate_version_caps(
    current: SemVer, actual_total: int, caps: Sequence[VersionCap]
) -> list[str]:
    """Return violations for active caps (`current >= at_version`) exceeded by `actual_total`."""
    violations: list[str] = []
    for cap in caps:
        if current >= cap.at_version and actual_total > cap.max_total:
            violations.append(
                f"GEN-046 ratchet breach at v{current}: actual_total={actual_total} exceeds "
                f"max_total={cap.max_total} required at v{cap.at_version} ({cap.issue})"
            )
    return violations


def evaluate_expired_gates(current: SemVer, gates: Sequence[FeatureGate]) -> list[str]:
    """Return violations for any feature gate whose `promote_at` milestone has been reached."""
    violations: list[str] = []
    for gate in gates:
        if current >= gate.promote_at:
            paths = f" [{', '.join(gate.paths)}]" if gate.paths else ""
            violations.append(
                f"GEN-046 expired feature gate {gate.id!r} at v{current}: "
                f"promote_at=v{gate.promote_at} reached ({gate.owner_issue}){paths}; "
                "promote to always-on or remove the flag and delete this manifest entry"
            )
    return violations


def check_repo(
    repo_root: Path = ROOT,
    *,
    current_version: SemVer | None = None,
    baseline_path: Path | None = None,
    flags_path: Path | None = None,
) -> RatchetReport:
    """Evaluate version-gated lint baseline caps and feature-flag GC deadlines."""
    version = read_workspace_version(repo_root) if current_version is None else current_version
    b_path = (
        (repo_root / "ci" / "py_lint_baseline.json") if baseline_path is None else baseline_path
    )
    f_path = (repo_root / "ci" / "feature_flags.json") if flags_path is None else flags_path

    violations: list[str] = []
    total = 0
    if baseline_path is not None or b_path.is_file():
        baseline = parse_debt_baseline(b_path.read_text(encoding="utf-8"))
        total = baseline.total
        violations.extend(validate_version_caps_schema(baseline.caps))
        violations.extend(evaluate_version_caps(version, total, baseline.caps))

    if f_path.is_file():
        gates = parse_feature_flags(f_path.read_text(encoding="utf-8"))
        violations.extend(validate_feature_gates_schema(gates))
        violations.extend(evaluate_expired_gates(version, gates))

    return RatchetReport(
        current_version=version,
        baseline_total=total,
        violations=tuple(violations),
    )


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Check GEN-046 version-gated ratchets and flags.")
    parser.add_argument("--repo", type=Path, default=ROOT)
    parser.add_argument("--current-version", default=None)
    args = parser.parse_args(list(argv) if argv is not None else None)

    override = SemVer.parse(args.current_version) if args.current_version else None
    report = check_repo(args.repo, current_version=override)
    if report.ok:
        print(
            f"version-ratchet: OK at v{report.current_version} "
            f"(py_lint_baseline total={report.baseline_total})"
        )
        return 0
    for msg in report.violations:
        print(f"version-ratchet: {msg}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
