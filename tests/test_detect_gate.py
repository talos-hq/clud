"""#3163: capability-aware gate, attestation, CI surface, and stacking detection."""

from __future__ import annotations

import importlib.util
import json
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TOOL = ROOT / "crates/clud-bin/assets/tools/grind/detect_gate.py"


@dataclass(frozen=True)
class _AttestationSummary:
    mode: str
    fast_path_pr: bool
    binding: str
    push_supports_draft: bool
    push_supports_no_pr: bool
    push_supports_replace_head: bool


@dataclass(frozen=True)
class _StackingSummary:
    recommended: bool
    default_size: int
    holding_mode: str


@dataclass(frozen=True)
class _CiSurfaceSummary:
    pr_workflows: int
    draft_guarded_pr_workflows: int
    unfiltered_push_workflows: int


@dataclass(frozen=True)
class _DetectResult:
    kind: str
    attestation: _AttestationSummary
    stacking: _StackingSummary
    ci_surface: _CiSurfaceSummary


def _load_detect_gate():
    spec = importlib.util.spec_from_file_location("grind_detect_gate", TOOL)
    assert spec is not None
    assert spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


DG = _load_detect_gate()


def _write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def _run_detect(repo: Path, base: str = "main", land: str = "merge_queue") -> _DetectResult:
    out = DG.detect(repo, base=base, land=DG.LandMode(land)).to_wire()
    assert isinstance(out, dict)
    att = out["attestation"]
    stk = out["stacking"]
    cis = out["ci_surface"]
    return _DetectResult(
        kind=str(out["kind"]),
        attestation=_AttestationSummary(
            mode=str(att["mode"]),
            fast_path_pr=bool(att["fast_path_pr"]),
            binding=str(att["binding"]),
            push_supports_draft=bool(att["push_supports_draft"]),
            push_supports_no_pr=bool(att["push_supports_no_pr"]),
            push_supports_replace_head=bool(att["push_supports_replace_head"]),
        ),
        stacking=_StackingSummary(
            recommended=bool(stk["recommended"]),
            default_size=int(stk["default_size"]),
            holding_mode=str(stk["holding_mode"]),
        ),
        ci_surface=_CiSurfaceSummary(
            pr_workflows=int(cis["pr_workflows"]),
            draft_guarded_pr_workflows=int(cis["draft_guarded_pr_workflows"]),
            unfiltered_push_workflows=int(cis["unfiltered_push_workflows"]),
        ),
    )


def test_enforcing_fast_path_repo_uses_draft_pr_and_recommends_stack_of_5(tmp_path: Path) -> None:
    _write(
        tmp_path / "push",
        "#!/usr/bin/env bash\n# supports --draft --no-pr --replace-remote-head\n",
    )
    _write(
        tmp_path / "ci-attestations.yml",
        """\
version: 1
lanes:
  client-lint: {}
  client-test: {}
jobs:
  ci.yml:lint: [general/all/client-lint]
  ci.yml:rust-tests-linux: [rust/x86_64-unknown-linux-gnu/test]
""",
    )
    _write(
        tmp_path / ".github/workflows/ci.yml",
        """\
on:
  pull_request:
    branches: [main]
  merge_group:
jobs:
  test:
    runs-on: ubuntu-latest
""",
    )
    out = _run_detect(tmp_path)
    assert out.kind == "push_script"
    assert out.attestation.mode == "enforcing"
    assert out.attestation.fast_path_pr is True
    assert out.attestation.binding == "exact"
    assert out.attestation.push_supports_draft is True
    assert out.attestation.push_supports_no_pr is True
    assert out.attestation.push_supports_replace_head is True
    assert out.stacking.recommended is True
    assert out.stacking.default_size == 5
    assert out.stacking.holding_mode == "draft_pr"


def test_enforcing_lint_only_repo_defaults_to_branch_only(tmp_path: Path) -> None:
    _write(tmp_path / "push", "#!/usr/bin/env bash\n# supports --no-pr\n")
    _write(
        tmp_path / "ci-attestations.yml",
        """\
version: 1
lanes:
  rust: {}
jobs:
  ci.yml:lint: [rust/x86_64-unknown-linux-gnu/clippy]
""",
    )
    _write(
        tmp_path / ".github/workflows/ci.yml",
        """\
on:
  pull_request:
    types: [opened, synchronize, reopened]
  merge_group:
jobs:
  tests:
    runs-on: ubuntu-latest
""",
    )
    out = _run_detect(tmp_path)
    assert out.attestation.mode == "enforcing"
    assert out.attestation.fast_path_pr is False
    assert out.stacking.recommended is True
    assert out.stacking.default_size == 5
    assert out.stacking.holding_mode == "branch_only"


def test_shadow_input_keyed_repo_detects_shadow_and_branch_only(tmp_path: Path) -> None:
    _write(tmp_path / "push", '#!/usr/bin/env bash\nexec python -m ci.push "$@"\n')
    _write(
        tmp_path / "ci/push.py",
        "# --draft --no-pr --replace-remote-head\n",
    )
    _write(
        tmp_path / "ci-attestations.yml",
        """\
version: 1
mode: shadow
lanes:
  clippy:
    inputs: ["**/*.rs"]
jobs:
  ci.yml:lint-linux-x64: [rust/x86_64-unknown-linux-gnu/clippy]
""",
    )
    _write(
        tmp_path / ".github/workflows/ci.yml",
        """\
on:
  push:
    branches: [main]
  pull_request:
  merge_group:
jobs:
  test:
    runs-on: ubuntu-latest
""",
    )
    out = _run_detect(tmp_path)
    assert out.attestation.mode == "shadow"
    assert out.attestation.binding == "input_keyed"
    assert out.attestation.fast_path_pr is False
    assert out.attestation.push_supports_draft is True
    assert out.ci_surface.unfiltered_push_workflows == 0
    assert out.stacking.recommended is True
    assert out.stacking.default_size == 5
    assert out.stacking.holding_mode == "branch_only"


def test_non_attested_scripts_repo_recommends_stack_of_5_with_branch_only(tmp_path: Path) -> None:
    _write(tmp_path / "lint", "#!/usr/bin/env bash\n")
    _write(tmp_path / "test", "#!/usr/bin/env bash\n")
    _write(
        tmp_path / ".github/workflows/ci.yml",
        """\
on:
  pull_request:
    branches: [main]
jobs:
  unit:
    runs-on: ubuntu-latest
""",
    )
    out = _run_detect(tmp_path, land="merge")
    assert out.kind == "scripts"
    assert out.attestation.mode == "none"
    assert out.ci_surface.pr_workflows == 1
    assert out.ci_surface.draft_guarded_pr_workflows == 0
    assert out.stacking.recommended is True
    assert out.stacking.default_size == 5
    assert out.stacking.holding_mode == "branch_only"


def test_draft_guarded_pr_workflows_allow_draft_pr_holding(tmp_path: Path) -> None:
    _write(tmp_path / "Cargo.toml", "[package]\nname = 'demo'\n")
    _write(
        tmp_path / ".github/workflows/ci.yml",
        """\
on:
  pull_request:
    branches: [main]
jobs:
  test:
    if: ${{ !github.event.pull_request.draft }}
    runs-on: ubuntu-latest
""",
    )
    out = _run_detect(tmp_path, land="merge")
    assert out.kind == "rust"
    assert out.ci_surface.pr_workflows == 1
    assert out.ci_surface.draft_guarded_pr_workflows == 1
    assert out.stacking.recommended is True
    assert out.stacking.holding_mode == "draft_pr"


def test_unfiltered_push_workflow_falls_back_to_local_branch(tmp_path: Path) -> None:
    _write(tmp_path / "Cargo.toml", "[workspace]\nmembers = []\n")
    _write(
        tmp_path / ".github/workflows/ci.yml",
        """\
on:
  push:
  pull_request:
jobs:
  test:
    runs-on: ubuntu-latest
""",
    )
    out = _run_detect(tmp_path, land="merge")
    assert out.ci_surface.unfiltered_push_workflows == 1
    assert out.stacking.holding_mode == "local_branch"


def test_zero_ci_repo_recommends_single_pr_mode(tmp_path: Path) -> None:
    _write(tmp_path / "Cargo.toml", "[package]\nname = 'lokr'\n")
    out = _run_detect(tmp_path, land="merge")
    assert out.ci_surface.pr_workflows == 0
    assert out.stacking.recommended is False
    assert out.stacking.default_size == 1
    assert out.stacking.holding_mode == "draft_pr"


def test_no_local_gate_repo_recommends_single_pr_mode(tmp_path: Path) -> None:
    _write(
        tmp_path / ".github/workflows/ci.yml",
        """\
on:
  pull_request:
jobs:
  test:
    runs-on: ubuntu-latest
""",
    )
    out = _run_detect(tmp_path, land="merge")
    assert out.kind == "none"
    assert out.stacking.recommended is False
    assert out.stacking.default_size == 1


def test_cli_no_network_prints_extended_json(tmp_path: Path, capsys) -> None:
    _write(tmp_path / "Cargo.toml", "[workspace]\nmembers = []\n")
    _write(
        tmp_path / ".github/workflows/ci.yml",
        "on:\n  pull_request:\n  merge_group:\njobs:\n  t:\n    runs-on: ubuntu-latest\n",
    )
    rc = DG.main(["--repo", str(tmp_path), "--no-network"])
    assert rc == 0
    payload = json.loads(capsys.readouterr().out)
    assert payload["land"] == "auto"
    assert payload["stacking"]["recommended"] is True
    assert payload["stacking"]["default_size"] == 5


def test_partial_draft_guard_fails_closed_to_branch_only_and_block_yaml_lists_parse(
    tmp_path: Path,
) -> None:
    _write(tmp_path / "Cargo.toml", "[package]\nname = 'demo'\n")
    _write(
        tmp_path / ".github/workflows/ci.yml",
        """\
on:
  pull_request:
    branches:
      - main
jobs:
  lint:
    if: ${{ !github.event.pull_request.draft }}
    runs-on: ubuntu-latest
  heavy_test:
    runs-on: ubuntu-latest
""",
    )
    _write(
        tmp_path / ".github/workflows/closed_only.yml",
        """\
on:
  pull_request:
    types:
      - closed
jobs:
  cleanup:
    runs-on: ubuntu-latest
""",
    )
    out = _run_detect(tmp_path, land="merge")
    assert out.ci_surface.pr_workflows == 1
    assert out.ci_surface.draft_guarded_pr_workflows == 0
    assert out.stacking.holding_mode == "branch_only"


def test_disabled_attestation_mode_is_treated_as_none(tmp_path: Path) -> None:
    _write(tmp_path / "push", "#!/usr/bin/env bash\n")
    _write(
        tmp_path / "ci-attestations.yml",
        "version: 1\nmode: disabled\njobs:\n  ci.yml:tests: [rust/test]\n",
    )
    out = _run_detect(tmp_path, land="merge")
    assert out.attestation.mode == "none"
    assert out.attestation.fast_path_pr is False
