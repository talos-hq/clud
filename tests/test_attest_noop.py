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
        if name in ("true", "false"):
            return name == "true"
        if name in self.context:
            return self.context[name]
        if name.startswith(("steps.", "needs.")):
            return ""
        raise KeyError(f"unknown expression name {name!r}")

    def truthy(self, expression: str | bool | None) -> bool:
        if expression is None:
            return True
        if isinstance(expression, bool):
            return expression
        text = expression.strip()
        if text.startswith("${{") and text.endswith("}}"):
            text = text[3:-2]
        parts: list[str] = []
        names: dict[str, Any] = {}
        for token in _TOKEN.findall(text):
            if token.isspace():
                continue
            if token.startswith("'"):
                parts.append(repr(token[1:-1].replace("''", "'")))
            elif token in {"&&", "||", "!", "==", "!=", "(", ")", ","}:
                parts.append({"&&": " and ", "||": " or ", "!": " not "}.get(token, token))
            elif token in {"success", "failure", "always", "cancelled", "contains", "format"}:
                parts.append(f"_{token}")
            else:
                key = f"v{len(names)}"
                names[key] = self.value(token)
                parts.append(key)
        functions = {
            "_success": lambda: True,
            "_failure": lambda: False,
            "_always": lambda: True,
            "_cancelled": lambda: False,
            "_contains": lambda hay, needle: str(needle) in str(hay),
            "_format": lambda fmt, *args: fmt.format(*args),
        }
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
        "needs.cache-maint.result": cache_maint,
        "needs.static.outputs.mode": "minimal",
        "needs.static.outputs.skip_lint": skip_lint,
    }
    assert _Expr(context).truthy(lint["if"]) is expected


def test_lint_job_runs_single_soldr_lint_pass_and_retired_dylint_workflow_is_gone() -> None:
    assert not (WORKFLOWS / "_dylint.yml").exists()
    ci = _load("ci.yml")
    assert "dylint" not in ci["jobs"]
    assert "lint-linux-x64" not in ci["jobs"]
    steps = ci["jobs"]["lint"]["steps"]
    assert any(
        "soldr lint --check --cross-dylint" in str(step.get("run", "")) for step in steps
    )


def test_the_attested_decision_matches_the_lint_only_definition() -> None:
    """The early decision in _build-target.yml still matches its lint-only test."""
    text = (WORKFLOWS / "_build-target.yml").read_text(encoding="utf-8")
    lint_only = re.search(r"LINT_ONLY: \$\{\{ (.+) \}\}", text)
    attested = re.search(r"ATTESTED: \$\{\{ inputs\.attested && (.+) \}\}", text)
    assert lint_only is not None
    assert attested is not None
    assert attested.group(1) == lint_only.group(1)
