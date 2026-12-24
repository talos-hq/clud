"""An attested PR skips the single `lint` job cleanly at the job level (forge-ci/ci.yml#623).

`ci-lint gate --attested-workflow ci.yml` re-verifies the PR/queue attestation
directly, so an attested `lint` job skips without allocating a runner at all
(`if: ... && needs.static.outputs.skip_lint != 'true'`), while unattested PRs,
main pushes, nightlies, and releases execute `soldr lint --check --cross-dylint`.
"""

from __future__ import annotations

import re
from pathlib import Path
from typing import Any

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"

_TOKEN = re.compile(r"\s+|'(?:[^']|'')*'|&&|\|\||==|!=|!|\(|\)|,|[A-Za-z_][A-Za-z0-9_.\-]*")


def _load(name: str) -> dict[str, Any]:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


class _Expr:
    """Evaluate the GitHub expression subset these workflows' `if:` use."""

    def __init__(self, context: dict[str, Any]) -> None:
        self.context = context

    def value(self, name: str) -> Any:
        if name == "true":
            return True
        if name == "false":
            return False
        return self.context.get(name, "")

    def _translate_token(self, token: str, functions: dict[str, Any], names: dict[str, Any]) -> str:
        ops = {"&&": "and", "||": "or", "!": "not "}
        if token.isspace():
            return " "
        if token in ops:
            return ops[token]
        if token in ("==", "!=", "(", ")", ",") or token.startswith("'") or token in functions:
            return token
        ident = f"_v{len(names)}"
        names[ident] = self.value(token)
        return ident

    def truthy(self, expression: str | bool | None) -> bool:
        if expression is None:
            return True
        if isinstance(expression, bool):
            return expression
        text = expression.strip()
        if text.startswith("${{") and text.endswith("}}"):
            text = text[3:-2].strip()
        parts: list[str] = []
        names: dict[str, Any] = {}
        functions = {
            "always": lambda: True,
            "cancelled": lambda: False,
            "success": lambda: True,
            "contains": lambda a, b: str(b).lower() in str(a).lower(),
            "format": lambda fmt, *args: fmt.format(*args),
        }
        position = 0
        for match in _TOKEN.finditer(text):
            assert match.start() == position, f"unsupported syntax in {text!r} at {position}"
            position = match.end()
            parts.append(self._translate_token(match.group(0), functions, names))
        assert position == len(text), f"trailing syntax in {text!r}"
        return bool(eval("".join(parts), {"__builtins__": {}}, {**functions, **names}))


@pytest.mark.parametrize(
    ("skip_lint", "cache_maint", "expected"),
    [
        ("true", "skipped", False),
        ("true", "success", False),
        ("false", "skipped", True),
        ("", "skipped", True),
        ("", "success", True),
        ("false", "failure", False),
    ],
)
def test_lint_job_skips_only_when_attested_and_otherwise_runs(
    skip_lint: str, cache_maint: str, expected: bool
) -> None:
    lint = _load("ci.yml")["jobs"]["lint"]
    context = {
        "needs.static.result": "success",
        "needs.static-checks.result": "success",
        "needs.cache-maint.result": cache_maint,
        "needs.static.outputs.mode": "minimal",
        "needs.static.outputs.skip_lint": skip_lint,
    }
    assert _Expr(context).truthy(lint["if"]) is expected


def test_lint_pool_skips_when_attested_and_runs_when_unattested() -> None:
    lint_pool = _load("ci.yml")["jobs"]["lint-pool"]
    base = {
        "needs.static.result": "success",
        "needs.static.outputs.mode": "minimal",
    }
    cond = lint_pool["if"]
    assert _Expr({**base, "needs.static.outputs.skip_lint": "true"}).truthy(cond) is False
    assert _Expr({**base, "needs.static.outputs.skip_lint": "false"}).truthy(cond) is True
    assert _Expr({**base, "needs.static.outputs.skip_lint": ""}).truthy(cond) is True


def test_lint_job_runs_single_soldr_lint_pass_and_retired_dylint_workflow_is_gone() -> None:
    assert not (WORKFLOWS / "_dylint.yml").exists()
    ci = _load("ci.yml")
    assert "dylint" not in ci["jobs"]
    assert "lint-linux-x64" not in ci["jobs"]
    steps = ci["jobs"]["lint"]["steps"]
    assert any(
        "soldr lint rust --check --cross-dylint" in str(step.get("run", "")) for step in steps
    )
    assert not any(step.get("name") == "Test dylint crates" for step in steps)
    dylint_test_steps = ci["jobs"]["dylint-crates"]["steps"]
    assert any(step.get("name") == "Test dylint crates" for step in dylint_test_steps)
    assert any(
        "soldr cargo test --locked" in str(step.get("run", "")) for step in dylint_test_steps
    )


def test_the_attested_decision_matches_the_lint_only_definition() -> None:
    """The early decision in _build-target.yml still matches its lint-only test."""
    text = (WORKFLOWS / "_build-target.yml").read_text(encoding="utf-8")
    lint_only = re.search(r"LINT_ONLY: \$\{\{ (.+) \}\}", text)
    attested = re.search(r"ATTESTED: \$\{\{ inputs\.attested && (.+) \}\}", text)
    assert lint_only is not None
    assert attested is not None
    assert attested.group(1) == lint_only.group(1)
