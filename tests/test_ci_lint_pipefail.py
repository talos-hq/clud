"""Exercise the hosted lint fallback under the runner's default bash -e."""

from __future__ import annotations

from pathlib import Path

import pytest
import yaml

from ci import process
from ci.platforms import IS_LINUX
from clud import _env

WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml"
_LINT = "lint rust --check --cross-dylint"
_RETRY = [_LINT, "daemon stop", _LINT]
_STUB = """
soldr() {
  echo "$*" >> calls
  if [[ "$*" == "daemon stop" ]]; then
    touch restarted
    return 0
  fi
  if [[ -f restarted ]]; then return "$RETRY_STATUS"; fi
  if [[ "$CASE" == success ]]; then return 0; fi
  if [[ "$CASE" == disconnect ]]; then
    echo "lost the connection to the soldr daemon" >&2
  fi
  return 42
}
"""


@pytest.mark.skipif(not IS_LINUX, reason="Linux workflow runners")
@pytest.mark.parametrize(
    ("case", "retry_status", "expected_status", "calls"),
    [
        ("success", 0, 0, [_LINT]),
        ("lint-error", 0, 1, [_LINT]),
        ("disconnect", 0, 0, _RETRY),
        ("disconnect", 42, 42, _RETRY),
    ],
)
def test_soldr_lint_status(
    tmp_path: Path, case: str, retry_status: int, expected_status: int, calls: list[str]
) -> None:
    steps = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]["lint"]["steps"]
    script = next(step["run"] for step in steps if step.get("name") == "Run soldr lint")
    env = _env.snapshot() | {
        "RUNNER_TEMP": str(tmp_path),
        "CASE": case,
        "RETRY_STATUS": str(retry_status),
    }
    result = process.run(
        ["bash", "-ec", _STUB + script],
        cwd=tmp_path,
        env=_env.child_env(env),
        check=False,
        capture_output=True,
        text=True,
    )
    assert result.returncode == expected_status, result.stderr
    assert (tmp_path / "calls").read_text(encoding="utf-8").splitlines() == calls
