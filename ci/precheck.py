"""Run the merge queue's "Policy precheck (ci-lint)" locally, for `./push`.

Only the queue runs that check on a pull request, so a violation it finds shows
up as an ejection after a green PR. The command and the ci-lint commit are the
queue's: `ci.toml`'s `linter` pin, which `ci.yml` checks out
(tests/test_precheck.py holds the two together).

    python -m ci.precheck
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

import tomllib

from ci import process

ROOT = Path(__file__).resolve().parents[1]
TIMEOUT_SECONDS = 900
PYTHON_VERSION = "3.13"
# The queue's own command; ci-lint is not a linter `soldr lint` can run.
PRECHECK = (
    "python",
    "-P",
    "-m",
    "ci_lint",
    "precheck",
    "--local",
    "--repo",
    ".",
)  # ci-lint: allow GEN-039 queue gate
_SUMMARY = re.compile(r"^ci-lint precheck: (\d+) violation\(s\).*$", re.MULTILINE)
_FINDING = re.compile(r"^\[[A-Z]+-[0-9A-Za-z]+\] VIOLATION ")


def parse_linter_pin(ci_toml: str) -> str:
    data = tomllib.loads(ci_toml)
    pin = str(data.get("linter", ""))
    if not re.fullmatch(r"[\w.-]+/ci\.yml@[0-9a-f]{40}", pin):
        raise RuntimeError(f"ci.toml linter pin must be owner/ci.yml@<sha>, got {pin!r}")
    return pin


def linter_pin(root: Path = ROOT) -> str:
    return parse_linter_pin((root / "ci.toml").read_text(encoding="utf-8"))


def command(pin: str) -> list[str]:
    return [
        "uv",
        "run",
        "--no-project",
        "--python",
        PYTHON_VERSION,
        "--with",
        "pyyaml",
        "--with",
        f"git+https://github.com/{pin}",
        *PRECHECK,
    ]


def findings(output: str) -> list[str]:
    """Each violation as ci-lint prints it: the rule and place, what, and fix."""
    blocks: list[str] = []
    collecting = False
    for line in output.splitlines():
        if _FINDING.match(line):
            blocks.append(line)
            collecting = True
        elif collecting and line.startswith("    "):
            blocks[-1] += f"\n{line}"
        else:
            collecting = False
    return blocks


def report(returncode: int, output: str) -> str:
    """The one block `./push` prints for a finished precheck."""
    summary = _SUMMARY.search(output)
    if returncode == 0 and summary:
        return f"precheck passed: {summary.group(0)}"
    found = findings(output)
    if found:
        head = f"precheck FAILED: the merge queue would eject this PR for {len(found)} violation(s)"
        return "\n".join([head, *found])
    tail = "\n".join(output.splitlines()[-20:])
    return f"precheck did not run to a verdict (exit {returncode}); its last lines:\n{tail}"


def main() -> int:
    done = process.run(
        command(linter_pin()),
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
        timeout=TIMEOUT_SECONDS,
    )
    output = f"{done.stdout or ''}\n{done.stderr or ''}"
    print(f"./push: {report(done.returncode, output)}", flush=True)
    return done.returncode


if __name__ == "__main__":
    sys.exit(main())
