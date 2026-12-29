"""Process regressions for the session-scoped gh alias (#1518)."""

from __future__ import annotations

import json
import os
import shutil
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest

from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from tests import process
from tests.shim_env import session_env, session_key_names


def _binary(name: str) -> Path:
    suffix = ".exe" if IS_WINDOWS else ""
    clud = os.environ.get("CLUD_TEST_BINARY")
    candidate = (
        Path(clud).with_name(name + suffix)
        if clud
        else Path(__file__).resolve().parents[1] / "target" / "debug" / (name + suffix)
    )
    assert candidate.is_file(), candidate
    return candidate


def _alias(tmp_path: Path, name: str = "gh") -> Path:
    """A session alias in its own directory, as `activate_rm` installs it.

    The real gh must live elsewhere: a target inside the alias directory is a
    stale session by contract (#1546) and passes through.
    """
    shim_dir = tmp_path / "shim"
    shim_dir.mkdir(exist_ok=True)
    alias = shim_dir / name
    shutil.copy2(_binary("clud-shim"), alias)
    return alias


def _session(alias: Path) -> EnvDict:
    return session_env(_binary("clud-shim"), alias.parent)


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording fixtures")
@pytest.mark.parametrize(
    ("args", "code", "body", "checks", "expected", "delegated"),
    [
        (
            ["pr", "checks", "7", "--watch"],
            0,
            '{"outcome":"checks_passed"}',
            '[{"bucket":"pass","name":"build","link":""}]',
            0,
            "pr-wait",
        ),
        (
            ["pr", "checks", "7", "--watch"],
            3,
            '{"outcome":"queued"}',
            '[{"bucket":"pending","name":"build","link":""}]',
            93,
            "pr-wait",
        ),
        (["pr", "checks", "7", "--watch"], 4, '{"outcome":"timeout"}', "[]", 8, "pr-wait"),
        (
            ["pr", "checks", "7", "--watch"],
            10,
            '{"outcome":"check_failed"}',
            '[{"bucket":"fail","name":"build","link":""}]',
            1,
            "pr-wait",
        ),
        (["pr", "checks", "7", "--watch", "--required"], 0, "{}", "[]", 94, None),
        (
            ["run", "watch", "7", "--exit-status"],
            10,
            '{"state":"completed","conclusion":"failure"}',
            "[]",
            1,
            "wait",
        ),
        (
            ["run", "watch", "7", "--exit-status"],
            0,
            '{"state":"completed","conclusion":"skipped"}',
            "[]",
            1,
            "wait",
        ),
        (
            ["run", "watch", "7"],
            10,
            '{"state":"completed","conclusion":"failure"}',
            "[]",
            0,
            "wait",
        ),
        (["run", "watch", "7"], 0, '{"state":"completed","conclusion":"success"}', "[]", 0, "wait"),
    ],
)
def test_ghd_watch_delegation(
    tmp_path: Path,
    args: list[str],
    code: int,
    body: str,
    checks: str,
    expected: int,
    delegated: str | None,
) -> None:
    alias = _alias(tmp_path)
    real_gh = tmp_path / "real-gh"
    real_gh.write_text(
        f"""#!/bin/sh
case "$*" in
    *--watch*) exit 93 ;;
    *'--json bucket,name,link'*) printf '%s\\n' '{checks}'; exit 0 ;;
esac
exit 93
""",
        encoding="utf-8",
    )
    fake_clud = tmp_path / "fake-clud"
    fake_clud.write_text(
        '#!/bin/sh\n[ "$CLUD_PR_MERGE_WATCH_LEGACY" = 1 ] || exit 95\nexit 94\n',
        encoding="utf-8",
    )
    ghd = tmp_path / "ghd"
    ghd.write_text(
        f"""#!/bin/sh
case "$1" in
    --version) echo 'ghd 0.3.0 (linux)'; exit 0 ;;
    gh) shift; exec "$GHD_REAL_GH" "$@" ;;
esac
printf '%s\\n' "$@" > "$WATCH_LOG"
printf '%s\\n' '{body}'
exit {code}
""",
        encoding="utf-8",
    )
    for binary in (real_gh, fake_clud, ghd):
        binary.chmod(0o755)
    log = tmp_path / "wait-args"
    env = (
        os.environ.copy()
        | _session(alias)
        | {
            "CLUD_GH_BACKEND": "ghd",
            "CLUD_GH_SHIM_TARGET": str(real_gh),
            "CLUD_EXE": str(fake_clud),
            "PATH": f"{tmp_path}{os.pathsep}{os.environ['PATH']}",
            "WATCH_LOG": str(log),
        }
    )
    result = process.run(
        [str(alias), *args, "-R", "o/r"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == expected, result
    if delegated == "pr-wait":
        assert log.read_text().splitlines() == ["pr-wait", "o/r#7", "--timeout", "1800"]
    elif delegated == "wait":
        assert log.read_text().splitlines() == [
            "wait",
            "run",
            "o/r#7",
            "--until",
            "completed",
            "--timeout",
            "1800",
        ]
    else:
        assert not log.exists()


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording fixtures")
def test_pr_checks_watch_routes_to_bundled_watcher_and_preserves_exit(tmp_path: Path) -> None:
    shim_dir = tmp_path / "shim"
    shim_dir.mkdir()
    shim = shim_dir / "gh"
    shutil.copy2(_binary("clud-shim"), shim)

    real_gh_log = tmp_path / "real-gh-args"
    real_gh = tmp_path / "real-gh"
    real_gh.write_text(
        '#!/bin/sh\nprintf "%s\\n" "$@" > "$REAL_GH_LOG"\nexit 93\n',
        encoding="utf-8",
    )
    real_gh.chmod(0o755)
    clud_log = tmp_path / "clud-args"
    fake_clud = tmp_path / "fake-clud"
    fake_clud.write_text(
        '#!/bin/sh\nprintf "%s\\n" "$@" > "$CLUD_LOG"\nexit 4\n',
        encoding="utf-8",
    )
    fake_clud.chmod(0o755)
    env = os.environ.copy()
    env.update(_session(shim))
    env.update(
        CLUD_GH_SHIM_TARGET=str(real_gh),
        CLUD_EXE=str(fake_clud),
        REAL_GH_LOG=str(real_gh_log),
        CLUD_LOG=str(clud_log),
        PATH=f"{shim_dir}{os.pathsep}{env['PATH']}",
    )

    result = process.run(
        [
            str(shim),
            "--repo",
            "zackees/clud",
            "pr",
            "checks",
            "123",
            "--watch",
            "--fail-fast",
            "--required",
            "-i",
            "7",
        ],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )

    assert result.returncode == 4, result
    assert not real_gh_log.exists()
    assert clud_log.read_text(encoding="utf-8").splitlines() == [
        "tool",
        "run",
        "github/pr_merge_watch.py",
        "123",
        "--repo",
        "zackees/clud",
        "--interval",
        "7",
    ]


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording fixtures")
def test_non_watch_gh_relays_arguments_and_exit(tmp_path: Path) -> None:
    alias = _alias(tmp_path)
    real_gh = tmp_path / "real-gh"
    real_gh.write_text('#!/bin/sh\nprintf "%s\\n" "$@"\nexit 37\n', encoding="utf-8")
    real_gh.chmod(0o755)
    env = os.environ.copy() | _session(alias)
    env["CLUD_GH_SHIM_TARGET"] = str(real_gh)
    result = process.run(
        [str(alias), "api", "repos/zackees/clud", "--method", "GET"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 37
    assert result.stdout.splitlines() == ["api", "repos/zackees/clud", "--method", "GET"]


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording fixtures")
@pytest.mark.parametrize(
    "selector",
    ["", "my-branch", "pr", "checks", "https://github.com/zackees/clud/pull/9"],
)
@pytest.mark.parametrize("repo", [["-R", "zackees/clud"], []], ids=["repo", "no-repo"])
def test_watch_hands_a_non_numeric_selector_to_the_watcher(
    tmp_path: Path, selector: str, repo: list[str]
) -> None:
    """Refs #1741: the shim does not look the PR up with a bare `gh pr view`,
    which in a fork resolves to the parent repository. The watcher resolves
    the selector against origin, with the one origin helper it already uses."""
    alias = _alias(tmp_path)
    lookup_log = tmp_path / "lookup-args"
    real_gh = tmp_path / "real-gh"
    real_gh.write_text(
        '#!/bin/sh\nprintf "%s\\n" "$@" > "$LOOKUP_LOG"\nprintf "42\\n"\n',
        encoding="utf-8",
    )
    real_gh.chmod(0o755)
    watcher_log = tmp_path / "watcher-args"
    fake_clud = tmp_path / "fake-clud"
    fake_clud.write_text(
        '#!/bin/sh\nprintf "%s\\n" "$@" > "$WATCHER_LOG"\nexit 5\n',
        encoding="utf-8",
    )
    fake_clud.chmod(0o755)
    env = os.environ.copy() | _session(alias)
    env.update(
        CLUD_GH_SHIM_TARGET=str(real_gh),
        CLUD_EXE=str(fake_clud),
        LOOKUP_LOG=str(lookup_log),
        WATCHER_LOG=str(watcher_log),
    )
    args = [str(alias), "pr", "checks"]
    if selector:
        args.append(selector)
    args.extend(["--watch", *repo])
    result = process.run(
        args,
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 5, result
    assert not lookup_log.exists(), "the shim ran its own repo-less PR lookup"
    expected = ["tool", "run", "github/pr_merge_watch.py"]
    if selector:
        expected.append(selector)
    if repo:
        expected += ["--repo", "zackees/clud"]
    assert watcher_log.read_text(encoding="utf-8").splitlines() == expected


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording fixtures")
@pytest.mark.parametrize("flag", ["--json", "--jq", "--template", "--web"])
def test_incompatible_watch_flags_fail_closed(tmp_path: Path, flag: str) -> None:
    alias = _alias(tmp_path)
    real_gh = tmp_path / "real-gh"
    real_gh.write_text("#!/bin/sh\nexit 93\n", encoding="utf-8")
    real_gh.chmod(0o755)
    env = os.environ.copy() | _session(alias)
    env.update(CLUD_GH_SHIM_TARGET=str(real_gh), CLUD_EXE=str(real_gh))
    result = process.run(
        [str(alias), "pr", "checks", "123", "--watch", flag],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 2, result
    assert "unsupported or ambiguous" in result.stderr


def _recording_gh(directory: Path) -> Path:
    directory.mkdir(exist_ok=True)
    real = directory / "gh"
    real.write_text('#!/bin/sh\nprintf "real %s\\n" "$*"\nexit 41\n', encoding="utf-8")
    real.chmod(0o755)
    return real


def _no_session(env: dict[str, str]) -> EnvDict:
    names = session_key_names(_binary("clud-shim"))
    return EnvDict({key: value for key, value in env.items() if key not in names})


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording fixtures")
def test_missing_target_passes_through_to_the_next_real_gh(tmp_path: Path) -> None:
    """#1546: the alias outside a session is the real gh, never exit 127."""
    alias = _alias(tmp_path)
    real = _recording_gh(tmp_path / "real")
    env = _no_session(os.environ.copy())
    env["PATH"] = os.pathsep.join((str(alias.parent), str(real.parent)))
    result = process.run(
        [str(alias), "pr", "checks", "123", "--watch"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 41, result
    assert result.stdout.strip() == "real pr checks 123 --watch"
    assert result.stderr == ""


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording fixtures")
def test_missing_target_without_a_real_gh_is_command_not_found(tmp_path: Path) -> None:
    alias = _alias(tmp_path)
    env = _no_session(os.environ.copy())
    env["PATH"] = str(alias.parent)
    result = process.run(
        [str(alias), "auth", "git-credential", "get"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 127, result
    assert result.stderr.strip() == "gh: command not found"


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX executable modes")
def test_unexecutable_target_is_stale_and_passes_through(tmp_path: Path) -> None:
    alias = _alias(tmp_path)
    stale = tmp_path / "stale-gh"
    stale.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    stale.chmod(0o644)
    real = _recording_gh(tmp_path / "real")
    env = os.environ.copy() | _session(alias)
    env.update(
        CLUD_GH_SHIM_TARGET=str(stale),
        PATH=os.pathsep.join((str(alias.parent), str(real.parent))),
    )
    result = process.run(
        [str(alias), "pr", "view", "123"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 41, result
    assert result.stdout.strip() == "real pr view 123"


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX shebang semantics")
def test_valid_target_that_cannot_exec_reports_exec_failure(tmp_path: Path) -> None:
    alias = _alias(tmp_path)
    broken = tmp_path / "broken-gh"
    broken.write_text("#!/nonexistent/interpreter\n", encoding="utf-8")
    broken.chmod(0o755)
    env = os.environ.copy() | _session(alias)
    env["CLUD_GH_SHIM_TARGET"] = str(broken)
    result = process.run(
        [str(alias), "pr", "view", "123"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 126, result
    assert "failed to exec" in result.stderr


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX shell fixture")
def test_shim_reaches_real_bundled_watcher(tmp_path: Path) -> None:
    alias = _alias(tmp_path)
    real_gh = tmp_path / "real-gh"
    real_gh.write_text("#!/bin/sh\nexit 93\n", encoding="utf-8")
    real_gh.chmod(0o755)
    watcher = (
        Path(__file__).resolve().parents[1]
        / "crates/clud-bin/assets/tools/github/pr_merge_watch.py"
    )
    fake_clud = tmp_path / "fake-clud"
    fake_clud.write_text(
        '#!/bin/sh\n[ "$1" = tool ] && [ "$2" = run ] || exit 98\n'
        f'shift 3\nexec "{sys.executable}" "{watcher}" "$@"\n',
        encoding="utf-8",
    )
    fake_clud.chmod(0o755)
    env = os.environ.copy() | _session(alias)
    env.update(
        CLUD_GH_SHIM_TARGET=str(real_gh),
        CLUD_EXE=str(fake_clud),
        CLUD_PR_MERGE_WATCH_DRY_RUN="1",
    )
    result = process.run(
        [str(alias), "pr", "checks", "123", "--watch", "--repo", "zackees/clud"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result
    assert "DRY-RUN pr=123 repo=zackees/clud" in result.stdout
    assert "cancel_on=[]" in result.stdout


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX shell fixture")
@pytest.mark.parametrize(
    ("scenario", "exit_code", "should_cancel"),
    # #3008: plain `gh pr checks --watch` only watches and never cancels runs,
    # even on failure (cancellation is opt-in on `pr_merge_watch.py`).
    [("fail", 1, False), ("review", 2, False), ("no_checks", 8, False)],
)
def test_shim_preserves_real_watcher_outcomes(
    tmp_path: Path, scenario: str, exit_code: int, should_cancel: bool
) -> None:
    alias = _alias(tmp_path)
    real_gh = tmp_path / "real-gh"
    real_gh.write_text("#!/bin/sh\nexit 93\n", encoding="utf-8")
    real_gh.chmod(0o755)
    harness = Path(__file__).resolve().parent / "fixtures/gh_watch_harness.py"
    fake_clud = tmp_path / "fake-clud"
    fake_clud.write_text(
        '#!/bin/sh\n[ "$1" = tool ] && [ "$2" = run ] || exit 98\n'
        f'shift 3\nexec "{sys.executable}" "{harness}" "$@"\n',
        encoding="utf-8",
    )
    fake_clud.chmod(0o755)
    cancel_log = tmp_path / "cancel.txt"
    env = os.environ.copy() | _session(alias)
    env.update(
        CLUD_GH_SHIM_TARGET=str(real_gh),
        CLUD_EXE=str(fake_clud),
        GH_WATCH_SCENARIO=scenario,
        GH_WATCH_CANCEL_LOG=str(cancel_log),
    )
    result = process.run(
        [str(alias), "pr", "checks", "123", "--watch", "--repo", "zackees/clud"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == exit_code, result
    assert cancel_log.exists() is should_cancel
    if should_cancel:
        assert cancel_log.read_text(encoding="utf-8") == "123 abc123\n"


@pytest.mark.skipif(not IS_WINDOWS, reason="Windows-native alias dispatch")
def test_windows_gh_alias_dispatches_watch_and_relay(tmp_path: Path) -> None:
    shim = _alias(tmp_path, "gh.exe")
    recorder = tmp_path / "real-gh.exe"
    shutil.copy2(Path(os.environ["CLUD_TEST_MOCK_AGENT_BINARY"]), recorder)
    recorded = tmp_path / "argv.json"
    env = os.environ.copy() | _session(shim)
    env.update(CLUD_GH_SHIM_TARGET=str(recorder), MOCK_RM_STUB_LOG=str(recorded))
    plain = process.run(
        [str(shim), "pr", "view", "123"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert plain.returncode == 0, plain
    assert json.loads(recorded.read_text(encoding="utf-8")) == ["pr", "view", "123"]
    env["CLUD_EXE"] = str(recorder)
    watched = process.run(
        [str(shim), "pr", "checks", "123", "--watch"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert watched.returncode == 0, watched
    assert json.loads(recorded.read_text(encoding="utf-8")) == [
        "tool",
        "run",
        "github/pr_merge_watch.py",
        "123",
    ]


@dataclass(frozen=True)
class _RunWatchWorld:
    alias: Path
    env: EnvDict
    real_gh_log: Path
    clud_log: Path


def _run_watch_world(tmp_path: Path) -> _RunWatchWorld:
    alias = _alias(tmp_path)
    real_gh_log = tmp_path / "real-gh-args"
    real_gh = tmp_path / "real-gh"
    real_gh.write_text(
        '#!/bin/sh\nprintf "%s\\n" "$@" > "$REAL_GH_LOG"\nexit 93\n', encoding="utf-8"
    )
    real_gh.chmod(0o755)
    clud_log = tmp_path / "clud-args"
    fake_clud = tmp_path / "fake-clud"
    fake_clud.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$CLUD_LOG"\nexit 6\n', encoding="utf-8")
    fake_clud.chmod(0o755)
    env = EnvDict(os.environ.copy() | _session(alias))
    env.update(
        CLUD_GH_SHIM_TARGET=str(real_gh),
        CLUD_EXE=str(fake_clud),
        REAL_GH_LOG=str(real_gh_log),
        CLUD_LOG=str(clud_log),
    )
    return _RunWatchWorld(alias=alias, env=env, real_gh_log=real_gh_log, clud_log=clud_log)


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording fixtures")
@pytest.mark.parametrize("fail_fast", ["1", "0"])
def test_run_watch_routes_to_the_bundled_run_watcher(tmp_path: Path, fail_fast: str) -> None:
    """`gh run watch` re-polls REST every 3 s for the whole run; the alias
    hands it to `github/run_watch.py` (30 s floor, ETag revalidation)
    whatever the PR fail-fast setting says, and keeps the watcher's exit."""
    world = _run_watch_world(tmp_path)
    alias, env, real_gh_log, clud_log = world.alias, world.env, world.real_gh_log, world.clud_log
    env["CLUD_GH_SHIM_FAIL_FAST"] = fail_fast
    result = process.run(
        [str(alias), "run", "watch", "4242", "--exit-status", "-R", "o/r", "-i", "5"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 6, result
    assert not real_gh_log.exists()
    assert clud_log.read_text(encoding="utf-8").splitlines() == [
        "tool",
        "run",
        "github/run_watch.py",
        "4242",
        "--repo",
        "o/r",
        "--interval",
        "5",
    ]


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording fixtures")
@pytest.mark.parametrize(
    "argv", [["run", "watch"], ["run", "watch", "4242", "--bogus"]], ids=["no-id", "unknown-flag"]
)
def test_run_watch_that_cannot_be_upgraded_is_refused(tmp_path: Path, argv: list[str]) -> None:
    world = _run_watch_world(tmp_path)
    alias, env, real_gh_log, clud_log = world.alias, world.env, world.real_gh_log, world.clud_log
    result = process.run(
        [str(alias), *argv], env=env, cwd=tmp_path, capture_output=True, text=True, timeout=15
    )
    assert result.returncode == 2, result
    assert "github/run_watch.py" in result.stderr
    assert "github/pr_merge_watch.py" in result.stderr
    assert not real_gh_log.exists()
    assert not clud_log.exists()


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording fixtures")
def test_run_watch_without_clud_exe_is_refused_not_relayed(tmp_path: Path) -> None:
    world = _run_watch_world(tmp_path)
    alias, env, real_gh_log = world.alias, world.env, world.real_gh_log
    del env["CLUD_EXE"]
    result = process.run(
        [str(alias), "run", "watch", "4242"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 2, result
    assert "github/run_watch.py" in result.stderr
    assert not real_gh_log.exists()


class _FakeBroker:
    """A daemon listener that answers `/gh/ping` and serves one canned read."""

    def __init__(self) -> None:
        import base64
        import http.server
        import threading

        reply = json.dumps(
            {
                "status": 200,
                "headers": [["Content-Type", "application/json"]],
                "body_b64": base64.b64encode(b'{"login":"fake"}').decode(),
                "outcome": "hit",
            }
        ).encode()

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                self.send_response(200)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"{}")

            def do_POST(self) -> None:
                self.rfile.read(int(self.headers.get("Content-Length", "0")))
                self.send_response(200)
                self.send_header("Content-Length", str(len(reply)))
                self.end_headers()
                self.wfile.write(reply)

            def log_message(self, *_args: object) -> None:
                return

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        threading.Thread(
            target=self.server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True
        ).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX stdin semantics")
@pytest.mark.parametrize("backend", ["gh", "ghd"])
@pytest.mark.parametrize("broker", ["up", "down"])
@pytest.mark.parametrize("stdin", ["dev-null", "closed"])
def test_gh_api_finishes_fast_with_stdin_closed(
    tmp_path: Path, backend: str, broker: str, stdin: str
) -> None:
    """#3248: the shim never blocks on a stdin it does not need."""
    import time

    alias = _alias(tmp_path)
    real_gh = tmp_path / "real-gh"
    real_gh.write_text('#!/bin/sh\necho "real-gh $*"\n', encoding="utf-8")
    real_gh.chmod(0o755)
    # `ghd gh ARGS` relays to the real gh named by CLUD_GHD_REAL_GH.
    ghd = tmp_path / "bin" / "ghd"
    ghd.parent.mkdir()
    ghd.write_text('#!/bin/sh\nshift\nexec "$CLUD_GHD_REAL_GH" "$@"\n', encoding="utf-8")
    ghd.chmod(0o755)
    home = tmp_path / "home"
    state = home / ".clud" / "state"
    state.mkdir(parents=True)
    fake = _FakeBroker() if broker == "up" else None
    if fake is not None:
        (state / "daemon.json").write_text(
            json.dumps({"dashboard_port": fake.port, "dashboard_token": "t"}), encoding="utf-8"
        )
    env = os.environ.copy()
    env.update(_session(alias))
    env.update(
        HOME=str(home),
        CLUD_GH_READ_BROKER="1",
        CLUD_GH_BACKEND=backend,
        CLUD_GH_SHIM_TARGET=str(real_gh),
        CLUD_GHD_REAL_GH=str(real_gh),
        PATH=os.pathsep.join([str(alias.parent), str(ghd.parent), env["PATH"]]),
    )
    argv = [str(alias), "api", "user"]
    stdin_mode = process.DEVNULL if stdin == "dev-null" else None
    if stdin != "dev-null":
        # fd 0 itself is closed, not merely empty.
        argv = ["/bin/sh", "-c", 'exec "$@" <&-', "sh", *argv]
    started = time.monotonic()
    try:
        result = process.run(
            argv,
            env=env,
            cwd=tmp_path,
            capture_output=True,
            text=True,
            timeout=20,
            **({"stdin": stdin_mode} if stdin_mode is not None else {}),
        )
    finally:
        if fake is not None:
            fake.close()
    assert result.returncode == 0, result
    # A shim blocked on stdin would hang until the 20 s run timeout; this
    # bound catches that with margin. 2 s flaked on loaded runners while the
    # call itself succeeded (merge-group run 50183794856).
    assert time.monotonic() - started < 10.0, result


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX stdin semantics")
def test_a_broker_that_holds_a_read_forever_costs_one_bounded_wait(tmp_path: Path) -> None:
    """#3248: a daemon that answers its ping but never a read must not stall
    every `gh api` for the full read timeout; the first call falls back and
    the broker is skipped afterwards."""
    import http.server
    import threading
    import time

    release = threading.Event()

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            self.send_response(200)
            self.send_header("Content-Length", "2")
            self.end_headers()
            self.wfile.write(b"{}")

        def do_POST(self) -> None:
            release.wait(60)

        def log_message(self, *_args: object) -> None:
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    threading.Thread(
        target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True
    ).start()
    alias = _alias(tmp_path)
    real_gh = tmp_path / "real-gh"
    real_gh.write_text('#!/bin/sh\necho "real-gh $*"\n', encoding="utf-8")
    real_gh.chmod(0o755)
    home = tmp_path / "home"
    state = home / ".clud" / "state"
    state.mkdir(parents=True)
    (state / "daemon.json").write_text(
        json.dumps({"dashboard_port": server.server_address[1], "dashboard_token": "t"}),
        encoding="utf-8",
    )
    env = os.environ.copy()
    env.update(_session(alias))
    env.update(HOME=str(home), CLUD_GH_READ_BROKER="1", CLUD_GH_SHIM_TARGET=str(real_gh))
    env["PATH"] = f"{alias.parent}{os.pathsep}{env['PATH']}"
    try:
        timings = []
        for _ in range(2):
            started = time.monotonic()
            result = process.run(
                [str(alias), "api", "user"],
                env=env,
                cwd=tmp_path,
                stdin=process.DEVNULL,
                capture_output=True,
                text=True,
                timeout=40,
            )
            timings.append(time.monotonic() - started)
            assert result.returncode == 0, result
    finally:
        release.set()
        server.shutdown()
        server.server_close()
    assert timings[0] < 20, timings
    assert timings[1] < 2, timings
