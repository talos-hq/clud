"""Shared helpers for the daemon-mode integration test modules.

These were factored out of `test_daemon_centralized.py` when that file was
split into per-test-class modules to keep individual files under the 1k-LOC
threshold (after which the AI gets stuck reading a single source file).
The leading underscore in the filename keeps pytest from collecting it as
a test module.
"""

from __future__ import annotations

import contextlib
import json
import os
import re
import shutil
import signal
import tempfile
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol

import psutil

from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from tests import process
from tests._timeouts import scale, scaled, scaled_float


def copy_launcher(src: Path, dest: Path, *, attempts: int = 12, delay: float = 0.25) -> Path:
    """Copy a clud/mock binary to ``dest``, retrying a transient Windows
    Access-denied.

    Issue #594: on the Windows lanes, ``shutil.copy2`` of a freshly-written
    ``.exe`` intermittently fails with ``PermissionError: [WinError 5]`` when
    Defender (or the search indexer) opens the just-created file for scanning
    and briefly holds an exclusive handle. The lock clears within a fraction of
    a second, so a short bounded retry turns the rotating single-victim copy
    failure into a non-event. On POSIX the first copy succeeds, so this is a
    no-op there.
    """
    last_err: OSError | None = None
    for _ in range(attempts):
        try:
            shutil.copy2(src, dest)
            return dest
        except PermissionError as err:  # WinError 5 on Windows
            last_err = err
            time.sleep(delay)
    assert last_err is not None
    raise last_err


def run_clud(
    argv: list[str],
    *,
    timeout: float,
    **kwargs,
) -> process.CompletedProcess[str]:
    """`process.run` that reports what the process managed to do before it
    timed out.

    Issue #594: the Windows x86 lane fails ~every run with a rotating single
    victim, most of them a `clud.exe` launch exceeding its budget. A bare
    `TimeoutExpired` names only the command and the number of seconds, so
    every occurrence looks identical and none says *where* the launch stalled
    — which is precisely that issue's open question ("genuinely slow under
    load, or intermittently blocking?").

    Re-raising with that output, plus the measured elapsed time, turns each
    occurrence into evidence: startup chatter that stops mid-daemon-bringup
    reads very differently from a child that produced nothing at all.

    Note the deliberate avoidance of `process.run(..., timeout=)`. On
    Windows — the only platform where #594 fires — CPython raises
    `TimeoutExpired` from the reader-thread path *without* attaching the
    partial buffers, so `expired.stdout` is empty there while being populated
    on POSIX. Reading them requires killing the child and draining the pipes
    ourselves, which is what this does. Verified rather than assumed: the
    first version of this helper used `process.run` and reported nothing at
    all on Windows.

    Budgets stretch only by CLUD_TEST_TIMEOUT_SCALE (tests/_timeouts.py), which
    CI sets for loaded runners (#3247: a Windows --pty launch took 57.9 s
    against a 30 s budget before any launch-stage record).
    """
    started = time.monotonic()
    # Exit-stage attribution, via a file rather than stderr.
    #
    # The partial-stderr capture below proved the payload completes and the
    # process then fails to *exit* in budget, which moved #594's open question
    # to "what holds it open after the work is done". clud's own exit-timing
    # summary cannot answer that: it prints after the last stage, so a process
    # we kill mid-teardown emits nothing. The per-stage breadcrumbs go to this
    # file as they happen, so a `begin` with no matching `done` names the
    # culprit even though the process never finished.
    #
    # A file, not `CLUD_EXIT_TIMING=1`, because that variable routes to stderr
    # and would break every test that asserts on clean stderr.
    env = dict(kwargs.pop("env", None) or os.environ)
    trace_fd, trace_path = tempfile.mkstemp(prefix="clud-exit-stage-", suffix=".log")
    os.close(trace_fd)
    env["CLUD_EXIT_TIMING_FILE"] = trace_path

    proc = process.Popen(
        argv,
        stdout=process.PIPE,
        stderr=process.PIPE,
        stdin=process.PIPE if kwargs.get("input") is not None else None,
        text=True,
        env=env,
        **{k: v for k, v in kwargs.items() if k != "input"},
    )
    try:
        stdout, stderr = proc.communicate(input=kwargs.get("input"), timeout=timeout)
    except process.TimeoutExpired as expired:
        elapsed = time.monotonic() - started
        proc.kill()
        # Second communicate() drains what the reader threads already buffered.
        try:
            stdout, stderr = proc.communicate(timeout=5)
        except process.TimeoutExpired:
            stdout, stderr = "<pipes unreadable after kill>", ""
        raise AssertionError(
            f"timed out after {timeout}s (waited {elapsed:.1f}s): {argv}\n"
            f"--- partial stdout ---\n{stdout}\n"
            f"--- partial stderr ---\n{stderr}\n"
            f"--- exit stages ---\n{_read_exit_stages(trace_path)}"
        ) from expired
    finally:
        with contextlib.suppress(OSError):
            os.unlink(trace_path)
    assert proc.returncode is not None
    assert isinstance(stdout, str)
    assert isinstance(stderr, str)
    return process.CompletedProcess(argv, proc.returncode, stdout, stderr)


def _read_exit_stages(path: str) -> str:
    """Render the exit-stage trace, calling out an unterminated stage.

    An unmatched `begin` is the whole point of the file: it is the stage the
    process was still inside when the harness killed it.
    """
    try:
        with open(path, encoding="utf-8", errors="replace") as handle:
            lines = [line.rstrip("\n") for line in handle if line.strip()]
    except OSError as err:
        return f"<unreadable: {err}>"
    if not lines:
        return "<none recorded — never reached the launch path>"
    # `launch-stage` (spawn/wait/teardown, #1168) and `exit-stage` (#594)
    # share the file; a begin pairs with the done carrying the same name.
    started = [ln.split()[-1] for ln in lines if "-stage begin " in ln]
    finished = [ln.split()[-1].split("=")[0] for ln in lines if "-stage done " in ln]
    rendered = "\n".join(lines)
    stuck = [name for name in started if name not in finished]
    if stuck:
        rendered += f"\n>>> STALLED IN: {', '.join(stuck)} (entered, never completed)"
    return rendered


_ANSI_RE = re.compile(
    # CSI: \x1b[ + params + final letter
    r"\x1b(?:\[[^a-zA-Z]*[a-zA-Z]"
    # OSC: \x1b] + string + BEL or ST (\x1b\\)
    r"|\][^\x07]*(?:\x07|\x1b\\)"
    # Bare ESC + single printable byte. Covers RIS (\x1bc), keypad
    # normal/application (\x1b=, \x1b>), save/restore cursor (\x1b7, \x1b8),
    # index / reverse index / next line (\x1bD, \x1bM, \x1bE), etc.
    # Issue #34: attach-replay snapshot emits these so the client's terminal
    # restores full state; the test must strip them before parsing JSON.
    r"|[\x30-\x7e])"
)
DETACH_EXIT_TIMEOUT = 10.0


def daemon_env(mock_env: dict[str, str], state_dir: Path) -> EnvDict:
    env = managed_env(mock_env, state_dir)
    env["CLUD_EXPERIMENTAL_DAEMON"] = "1"
    return env


def managed_env(mock_env: dict[str, str], state_dir: Path) -> EnvDict:
    env = EnvDict(mock_env)
    for name in (
        "CLUD_DAEMON_TEST_MAX_LIFETIME_SECS",
        "CLUD_DAEMON_TEST_IDLE_TIMEOUT_SECS",
        "CLUD_DAEMON_TEST_HOST_SCANS",
    ):
        env.pop(name, None)
    env["CLUD_DAEMON_STATE_DIR"] = str(state_dir)
    env["CLUD_DAEMON_TEST_MODE"] = "1"
    return env


def extract_session_id(line: str) -> str | None:
    """Extract session id from various stderr formats."""
    # "[clud] daemon session sess-XXX"
    if "daemon session" in line:
        return line.strip().rsplit(" ", 1)[-1]
    # "[clud] session sess-XXX running in background"
    if "session" in line and "running in background" in line:
        return line.strip().split("session ", 1)[-1].split(" running")[0]
    # "[clud] repeat job sess-XXX running in background"
    if "repeat job" in line and "running in background" in line:
        return line.strip().split("repeat job ", 1)[-1].split(" running")[0]
    return None


# The daemon is allowed longer to produce a session than this used to wait for
# one.
#
# `daemon_create_session` budgets each worker-startup phase separately --
# snapshot written, then TCP port accepting -- at `CLUD_DAEMON_WORKER_SPAWN_
# BUDGET_SECS`, default 15s each (#305). So a spawn taking 12s is well inside
# what production permits, and the old 10s here failed it anyway: the test was
# stricter than the thing it was observing, which makes a healthy slow start
# indistinguishable from a hang.
#
# That is the shape of the Windows integration lane's rotating failures --
# `timed out waiting for daemon session id` landing on
# `test_daemon_persistence` one run and `test_daemon_cleanup` the next, at
# roughly half of `main`'s runs.
#
# 45 covers both phases plus margin and stays well under pytest-timeout's
# per-test ceiling of 90 (`pyproject.toml`), so a genuine hang is still
# reported rather than waiting forever. It does not cover every bounded step
# before the announcement: daemon auto-start may take up to 20s on its own,
# and the launcher's `Create` deadline (`create_session_budget`, 40s) adds the
# login-env refresh. So a timeout here is not proof of a hang; #2000 made it
# report the launch stages and the daemon's admission events, which say
# which step the time went to.
_SESSION_ID_TIMEOUT = 45.0


class _ReadablePipe(Protocol):
    def readline(self) -> str | bytes: ...


class _SessionLauncher(Protocol):
    @property
    def stderr(self) -> _ReadablePipe | None: ...
    @property
    def returncode(self) -> int | None: ...
    def poll(self) -> int | None: ...
    def next_stdout(self, timeout: float) -> object: ...
    def next_stderr(self, timeout: float) -> object: ...


class _WaitableProcess(Protocol):
    def wait(self, *, timeout: float) -> object: ...


def _scaled_timeout(seconds: float) -> float:
    value = scaled(seconds)
    assert value is not None
    return value


def read_session_id(
    proc: _SessionLauncher,
    timeout: float = _SESSION_ID_TIMEOUT,
    *,
    describe: Callable[[], str] | None = None,
) -> str:
    """Wait for the launcher's session announcement.

    On a timeout (#2000) the error carries every line the launcher printed,
    whether it was still running, a bounded drain of both pipes, and
    `describe()` (the launch's stage trace and daemon state), so one failure
    names the stage that stalled. Nothing here waits for pipe EOF: a daemon
    may hold the write ends after the launcher is gone.
    """
    assert proc.stderr is not None
    budget = _scaled_timeout(timeout)
    deadline = time.time() + budget
    seen: list[str] = []
    while time.time() < deadline:
        line = proc.stderr.readline()
        if line:
            line_text = line if isinstance(line, str) else line.decode("utf-8", "replace")
            seen.append(line_text.rstrip("\n"))
            session_id = extract_session_id(line_text)
            if session_id is not None:
                return session_id
            # Drain any already-buffered stderr lines before checking exit,
            # so a fast launcher that printed a preface + session id and
            # exited does not trigger a false early-exit failure.
            continue
        if proc.poll() is not None:
            raise AssertionError(
                "clud exited early while waiting for session id: "
                f"exit={proc.returncode}, last_line={line!r}, "
                f"next_stdout={_pending(proc, 'stdout')}, "
                f"next_stderr={_pending(proc, 'stderr')}\n"
                f"--- stderr lines seen ---\n"
                + ("\n".join(seen) or "<none>")
                + "\n"
                + (describe() if describe is not None else "")
            )
    running = proc.poll() is None
    raise AssertionError(
        f"timed out waiting for daemon session id after {budget:g}s "
        f"(base={timeout:g}s, scale={scale():g}, "
        f"launcher {'still running' if running else f'exited {proc.returncode}'})\n"
        f"--- stderr lines seen ---\n" + ("\n".join(seen) or "<none>") + "\n"
        f"next_stdout={_pending(proc, 'stdout')}, next_stderr={_pending(proc, 'stderr')}\n"
        + (describe() if describe is not None else "")
    )


def _pending(proc: _SessionLauncher, stream: str) -> str:
    """The next line on `stream` within 0.2s, never an unbounded read."""
    try:
        next_line = (
            proc.next_stdout(timeout=0.2) if stream == "stdout" else proc.next_stderr(timeout=0.2)
        )
    except TimeoutError:
        return "<no line within 0.2s>"
    return repr(next_line)


def _describe_launch(trace_path: str, env: dict[str, str]) -> str:
    """The launch's stage trace and the daemon state behind it (#2000)."""
    parts = [f"--- launch stages ---\n{_read_exit_stages(trace_path)}"]
    state = env.get("CLUD_DAEMON_STATE_DIR")
    if state:
        root = Path(state)
        events = root / "daemon-events.jsonl"
        try:
            tail = events.read_text(encoding="utf-8", errors="replace").splitlines()[-40:]
            parts.append("--- daemon-events.jsonl (tail) ---\n" + "\n".join(tail))
        except OSError as err:
            parts.append(f"--- daemon-events.jsonl ---\n<{err}>")
        try:
            listing = sorted(str(p.relative_to(root)) for p in root.rglob("*"))
            parts.append("--- state dir ---\n" + ("\n".join(listing[:200]) or "<empty>"))
        except OSError as err:
            parts.append(f"--- state dir ---\n<{err}>")
    return "\n".join(parts)


def read_session_id_from_text(stderr: str) -> str:
    for line in stderr.splitlines():
        session_id = extract_session_id(line)
        if session_id is not None:
            return session_id
    raise AssertionError(f"daemon session id not found in stderr: {stderr!r}")


def wait_for_file(path: Path, timeout: float = 10.0) -> None:
    deadline = time.time() + _scaled_timeout(timeout)
    while time.time() < deadline:
        if path.is_file():
            return
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {path}")


def strip_ansi(text: str) -> str:
    return _ANSI_RE.sub("", text)


def wait_for_tree_pids(path: Path, minimum: int, timeout: float = 10.0) -> list[int]:
    deadline = time.time() + _scaled_timeout(timeout)
    while time.time() < deadline:
        if path.is_file():
            pids = []
            for line in path.read_text(encoding="utf-8").splitlines():
                if not line.strip():
                    continue
                try:
                    pids.append(json.loads(line)["pid"])
                except json.JSONDecodeError:
                    continue
            if len(pids) >= minimum:
                return pids
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {minimum} tree pids in {path}")


def session_metadata(state_dir: Path, session_id: str, timeout: float = 5.0) -> dict:
    path = state_dir / "sessions" / f"{session_id}.json"
    wait_for_file(path)
    deadline = time.time() + _scaled_timeout(timeout)
    while True:
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except (FileNotFoundError, PermissionError, json.JSONDecodeError):
            if time.time() >= deadline:
                raise
            time.sleep(0.05)


def attach_for_report(
    clud_binary: Path,
    env: dict[str, str],
    state_dir: Path,
    session_id: str,
    expect: str,
    timeout: float = 30.0,
    attach_args: list[str] | None = None,
) -> dict:
    """Return the mock agent's JSON report for `session_id`.

    `attach_args` overrides what is passed to `clud attach` (default
    `[session_id]`) so callers that exercise a *selector* — by name, by id
    prefix, `--last`, or no argument at all — get the same race handling
    without giving up the thing they are testing. `session_id` is still
    required, because the `clud logs` fallback below needs the exact session
    even when the attach under test addressed it indirectly.

    Issue #595, second attempt. The mock agent writes its report at the *end*
    of its run, so an attach landing before then connects fine, exits 0, and
    replays an empty backlog.

    The first fix retried the attach. That is not enough, and was observed
    failing as `clud attach exited 1 on attempt 2`: retrying only helps while
    the session is still attachable, and the very thing being waited for --
    the agent finishing -- is what makes it *un*-attachable. The race has no
    winning attach schedule, because a fast agent finishes before the first
    attempt and a slow one after the last.

    So attach is the fast path and `clud logs` is the fallback. The session log
    is written to disk and outlives the session, which makes it the only source
    that answers the question in both orderings.

    Failure still separates the cases that mean different things: a report
    found nowhere is reported with the session's recorded `exit_code`, which
    distinguishes "the agent is still running" from "it exited having produced
    nothing".
    """
    deadline = time.time() + _scaled_timeout(timeout)
    last_stdout = ""
    last_stderr = ""
    attempts = 0
    while time.time() < deadline:
        attempts += 1
        attached = process.run(
            # `is None`, not `or`: an empty list is a meaningful selector --
            # bare `clud attach` with no argument -- and `or` would silently
            # substitute the session id, testing the opposite of the intent.
            [
                str(clud_binary),
                "attach",
                *([session_id] if attach_args is None else attach_args),
            ],
            capture_output=True,
            text=True,
            timeout=15,
            env=env,
        )
        last_stdout, last_stderr = attached.stdout, attached.stderr
        if attached.returncode != 0:
            # Almost always "the session already ended", which is a legitimate
            # ordering rather than an error -- the report is on disk. Only if
            # the log has nothing either is this a real failure.
            report = _report_from_session_log(clud_binary, env, session_id, expect)
            if report is not None:
                return report
            raise AssertionError(
                f"clud attach exited {attached.returncode} on attempt {attempts} "
                f"and the session log holds no report containing {expect!r}\n"
                f"stdout: {attached.stdout!r}\nstderr: {attached.stderr!r}"
            )
        try:
            report = json.loads(attached.stdout)
        except json.JSONDecodeError:
            time.sleep(0.2)
            continue
        if expect in report.get("args", []):
            return report
        time.sleep(0.2)

    # Deadline reached without attach producing it — try the log once more, in
    # case the agent finished during the final sleep.
    report = _report_from_session_log(clud_binary, env, session_id, expect)
    if report is not None:
        return report

    try:
        exit_code = session_metadata(state_dir, session_id).get("exit_code")
    except Exception as err:  # diagnostics only — never mask the real failure
        exit_code = f"<unreadable: {err}>"
    raise AssertionError(
        f"no report containing {expect!r} after {attempts} attach attempt(s) "
        f"in {timeout}s, and none in the session log "
        f"(session exit_code={exit_code})\n"
        f"last stdout: {last_stdout!r}\nlast stderr: {last_stderr!r}"
    )


def _report_from_session_log(
    clud_binary: Path,
    env: dict[str, str],
    session_id: str,
    expect: str,
) -> dict | None:
    """Recover the agent's JSON report from the persistent session log.

    `clud logs` reads the on-disk log, so unlike attach it still works after
    the session has ended — exactly the ordering attach cannot cover.

    Scans line by line for the first JSON object carrying `expect`, rather than
    parsing the whole output: the log also holds ordinary agent chatter, and a
    PTY session's output can be wrapped in ANSI escapes.
    """
    logs = process.run(
        [str(clud_binary), "logs", session_id],
        capture_output=True,
        text=True,
        timeout=15,
        env=env,
    )
    if logs.returncode != 0:
        return None
    for line in strip_ansi(logs.stdout).splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            candidate = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(candidate, dict) and expect in candidate.get("args", []):
            return candidate
    return None


def wait_for_session_exit(state_dir: Path, session_id: str, timeout: float = 15.0) -> dict:
    deadline = time.time() + _scaled_timeout(timeout)
    while time.time() < deadline:
        metadata = session_metadata(state_dir, session_id)
        if metadata["exit_code"] is not None:
            return metadata
        root_pid = metadata.get("root_pid")
        if root_pid is not None and not pid_is_alive(root_pid):
            return metadata
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for session {session_id} to exit")


def run_until(
    argv: list[str],
    env: dict[str, str],
    ready: Callable[[process.CompletedProcess[str]], bool],
    *,
    what: str,
    deadline_secs: float = 20.0,
    interval: float = 0.1,
    timeout: float = 10.0,
) -> process.CompletedProcess[str]:
    """Re-run `argv` until `ready` accepts its result, then return that result.

    Issue #718. A daemon-facing read (`clud logs --last`, `clud logs`,
    `clud logs <id>`) can race the daemon's own persistence of a session that
    has only just exited: the command answers honestly that it sees nothing, a
    moment before the write lands. Tests used to bridge that with a fixed
    `time.sleep(0.6)`, which is a guess at the window — and on a loaded macOS
    runner the guess loses, surfacing as `[clud] no sessions found`.

    Polling the real condition removes the guess without slowing the passing
    case: the common path succeeds on the first attempt and never sleeps.

    `ready` takes the whole `CompletedProcess` rather than just the exit code
    because the interesting precondition often is not the exit code. `clud
    logs <id>` exits 0 as soon as the session record exists, which can be
    before the worker has finished appending the log body the caller wants to
    assert on — so that site asks for the content, not the status.

    On timeout the last observed stdout/stderr is included: a bare "timed out"
    from a flaky-test fix would be strictly worse than the sleep it replaced.
    """
    deadline = time.time() + _scaled_timeout(deadline_secs)
    attempts = 0
    result: process.CompletedProcess[str] | None = None
    while True:
        result = process.run(
            argv,
            capture_output=True,
            text=True,
            timeout=timeout,
            env=env,
        )
        attempts += 1
        if ready(result):
            return result
        if time.time() >= deadline:
            break
        time.sleep(interval)
    last_rc = result.returncode if result else None
    last_stdout = result.stdout if result else ""
    last_stderr = result.stderr if result else ""
    raise AssertionError(
        f"timed out after {deadline_secs}s ({attempts} attempts) waiting for {what}\n"
        f"  argv={argv!r}\n"
        f"  last returncode={last_rc}\n"
        f"  last stdout={last_stdout!r}\n"
        f"  last stderr={last_stderr!r}"
    )


def kill_process(pid: int) -> None:
    if IS_WINDOWS:
        process.terminate_process_tree(pid)
    else:
        os.kill(pid, signal.SIGKILL)


def kill_process_only(pid: int) -> None:
    try:
        psutil.Process(pid).kill()
    except psutil.NoSuchProcess:
        pass


def pid_is_alive(pid: int) -> bool:
    if IS_WINDOWS:
        result = process.run(
            ["tasklist", "/FI", f"PID eq {pid}", "/FO", "CSV", "/NH"],
            capture_output=True,
            text=True,
            check=False,
        )
        return f'"{pid}"' in result.stdout or f",{pid}," in result.stdout
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    return True


def process_identity_is_alive(pid: int, start_time: int) -> bool:
    """Return whether the exact recorded process identity is still alive.

    DaemonInfo.pid_start uses sysinfo's seconds-since-epoch start time.  Pairing
    it with the PID prevents a recycled PID from making teardown target an
    unrelated process.
    """
    try:
        process = psutil.Process(pid)
        # psutil's is_running() is true for a zombie, which has exited and only
        # awaits reaping. clud treats that as dead (#1981), and so must teardown.
        if not process.is_running() or process.status() == psutil.STATUS_ZOMBIE:
            return False
        if start_time <= 0:
            raise ValueError("process identity requires a positive start time")
        # is_running() also returns True for unreaped Unix zombies (#1993).
        # Their PID/start time survive after the listener and process are gone.
        if process.status() in {psutil.STATUS_ZOMBIE, psutil.STATUS_DEAD}:
            return False
        return int(process.create_time()) == start_time
    except (psutil.NoSuchProcess, psutil.ZombieProcess):
        return False
    except psutil.AccessDenied:
        # Be conservative: if the OS will not let us verify the recorded
        # identity, teardown must report a failure instead of guessing.
        return True


def _recorded_process(pid: int | None, start_time: int | None) -> psutil.Process | None:
    """Retain a verified identity before shutdown makes OS inspection unreliable."""
    if pid is None or start_time is None:
        return None
    try:
        recorded = psutil.Process(pid)
        return recorded if int(recorded.create_time()) == start_time else None
    except psutil.Error:
        return None


def _wait_for_recorded_process_exit(recorded: _WaitableProcess | None) -> str:
    """Wait for the retained process; return how the wait ended."""
    if recorded is None:
        return "no verified handle retained before stop"
    try:
        recorded.wait(timeout=scaled_float(5))
    except psutil.TimeoutExpired:
        return f"TimeoutExpired after {scaled_float(5):g}s"
    except psutil.Error as error:
        # The final identity check remains authoritative, including access denial.
        return f"raised {error!r}"
    return "returned"


def identity_snapshot(pid: int, start_time: int) -> str:
    """Every psutil/OS reading of `pid` at one moment, each field separately.

    #1995: the old diagnostics collapsed every inspection failure into
    `<unavailable>`, so a macOS run could not say whether `status()`,
    `create_time()` or `cmdline()` was the call that was denied.
    """
    fields: list[str] = []

    def read(name: str, probe: Callable[[], object]) -> None:
        try:
            fields.append(f"{name}={probe()!r}")
        except Exception as error:  # every failure is a reading
            fields.append(f"{name}=<{type(error).__name__}: {error}>")

    def kill_zero() -> str:
        try:
            os.kill(pid, 0)
        except OSError as error:
            return f"errno {error.errno}"
        return "ok"

    read("pid_exists", lambda: psutil.pid_exists(pid))
    read("kill0", kill_zero)
    try:
        handle = psutil.Process(pid)
    except psutil.Error as error:
        fields.append(f"process=<{type(error).__name__}: {error}>")
        return f"pid={pid} recorded_start={start_time} " + " ".join(fields)
    read("is_running", handle.is_running)
    read("status", handle.status)
    read("create_time", handle.create_time)
    read("create_time_int_matches", lambda: int(handle.create_time()) == start_time)
    read("ppid", handle.ppid)
    read("cmdline", handle.cmdline)
    return f"pid={pid} recorded_start={start_time} " + " ".join(fields)


def _daemon_info_state(info_path: Path) -> str:
    try:
        stat = info_path.stat()
    except FileNotFoundError:
        return "daemon.json: removed"
    except OSError as error:
        return f"daemon.json: <{error!r}>"
    try:
        body = info_path.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        body = f"<{error!r}>"
    return f"daemon.json: present, mtime={stat.st_mtime:.3f}, contents={body!r}"


def _daemon_cleanup_diagnostics(
    state_dir: Path,
    *,
    pid: int | None,
    start_time: int | None,
    result: process.CompletedProcess[str] | None = None,
    error: BaseException | None = None,
) -> str:
    details = [f"state_dir: {state_dir}"]
    if pid is not None:
        details.append(f"recorded identity: pid={pid}, start_time={start_time}")
        if start_time is not None and start_time > 0 and process_identity_is_alive(pid, start_time):
            try:
                command_line = " ".join(psutil.Process(pid).cmdline())
            except (psutil.Error, OSError) as inspection_error:
                command_line = f"<unavailable: {inspection_error!r}>"
            details.append(f"live command line: {command_line}")
    if result is not None:
        details.extend(
            [
                f"stop return code: {result.returncode}",
                f"stop stdout: {result.stdout!r}",
                f"stop stderr: {result.stderr!r}",
            ]
        )
    if error is not None:
        details.append(f"stop error: {error!r}")

    events_path = state_dir / "daemon-events.jsonl"
    if events_path.is_file():
        try:
            events = events_path.read_text(encoding="utf-8").splitlines()[-20:]
            details.append("daemon event tail:\n" + "\n".join(events))
        except (OSError, UnicodeError) as event_error:
            details.append(f"daemon event tail unreadable: {event_error!r}")
    else:
        details.append("daemon event tail: <missing>")
    return "\n".join(details)


def stop_daemon(
    clud_binary: Path,
    state_dir: Path,
    base_env: dict[str, str] | None = None,
) -> None:
    """Stop and verify the daemon recorded in ``state_dir``.

    The public command owns shutdown identity validation.  This helper only
    snapshots the identity first so teardown can prove that exact process is
    gone, without a PID-only kill fallback.
    """
    info_path = state_dir / "daemon.json"
    pid: int | None = None
    start_time: int | None = None
    if info_path.is_file():
        try:
            info = json.loads(info_path.read_text(encoding="utf-8"))
            pid = int(info["pid"])
            start_time = int(info["pid_start"])
            if start_time <= 0:
                raise ValueError("pid_start must be positive")
        except (OSError, KeyError, TypeError, ValueError, json.JSONDecodeError) as error:
            raise AssertionError(
                "cannot read daemon identity before cleanup\n"
                + _daemon_cleanup_diagnostics(
                    state_dir,
                    pid=pid,
                    start_time=start_time,
                    error=error,
                )
            ) from error

    recorded = _recorded_process(pid, start_time)
    env = dict(base_env or os.environ)
    env["CLUD_DAEMON_STATE_DIR"] = str(state_dir)
    try:
        result = process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
    except (OSError, process.TimeoutExpired) as error:
        raise AssertionError(
            "daemon cleanup command failed\n"
            + _daemon_cleanup_diagnostics(
                state_dir,
                pid=pid,
                start_time=start_time,
                error=error,
            )
        ) from error

    wait_outcome = (
        _wait_for_recorded_process_exit(recorded) if result.returncode == 0 else "not waited"
    )
    identity_alive = (
        pid is not None and start_time is not None and process_identity_is_alive(pid, start_time)
    )
    # #1995: capture the state at the gate itself, before anything else runs.
    gate_snapshot = (
        identity_snapshot(pid, start_time) if pid is not None and start_time is not None else ""
    )
    info_remains = info_path.exists()
    if result.returncode != 0 or identity_alive or info_remains:
        failed = [
            term
            for term, bad in (
                ("returncode", result.returncode != 0),
                ("identity_alive", identity_alive),
                ("daemon.json remains", info_remains),
            )
            if bad
        ]
        reprobes = []
        if pid is not None and start_time is not None:
            # Reported only: shows whether the state was transient or stuck.
            for attempt in range(5):
                time.sleep(0.1)
                reprobes.append(
                    f"  +{(attempt + 1) * 100}ms alive={process_identity_is_alive(pid, start_time)}"
                )
        raise AssertionError(
            "daemon cleanup did not complete safely\n"
            f"failed gate terms: {', '.join(failed)}\n"
            f"recorded-handle wait: {wait_outcome}\n"
            f"identity at the gate: {gate_snapshot or '<no recorded identity>'}\n"
            f"{_daemon_info_state(info_path)}\n"
            + ("re-probes:\n" + "\n".join(reprobes) + "\n" if reprobes else "")
            + _daemon_cleanup_diagnostics(
                state_dir,
                pid=pid,
                start_time=start_time,
                result=result,
            )
        )


def stop_daemons_below(root: Path, clud_binary: Path) -> list[Path]:
    """Stop every daemon whose state file exists strictly below ``root``."""
    state_dirs = sorted(
        {info_path.parent for info_path in root.rglob("daemon.json")},
        key=lambda path: str(path),
    )
    failures = []
    for state_dir in state_dirs:
        try:
            stop_daemon(clud_binary, state_dir)
        except AssertionError as error:
            failures.append(f"{state_dir}:\n{error}")
    if failures:
        raise AssertionError("one or more daemon cleanups failed:\n\n" + "\n\n".join(failures))
    return state_dirs


def describe_process_tree(root_pid: int, watched: list[int], limit: int = 40) -> str:
    """Bounded snapshot of `root_pid`'s tree plus which `watched` pids are alive.

    Built for timeout diagnostics (#2272): a client that fails to exit after
    Ctrl-Break otherwise leaves nothing but a TimeoutExpired to read.
    """
    rows = []
    for proc in psutil.process_iter(["pid", "ppid", "name", "create_time"]):
        info = proc.info
        rows.append((info["pid"], info["ppid"], info["create_time"]))
    children = process.index_children(rows)
    names = {}
    for proc in psutil.process_iter(["pid", "name"]):
        names[proc.info["pid"]] = proc.info["name"]
    lines = []
    if root_pid not in names:
        lines.append(f"client pid {root_pid}: not running")
    else:
        lines.append(f"client pid {root_pid} ({names[root_pid]}): running")
    for pid in process.descendants(children, root_pid)[:limit]:
        lines.append(f"  descendant pid {pid} ({names.get(pid)})")
    alive = [f"{pid} ({names[pid]})" for pid in watched if pid in names]
    lines.append(f"watched pids still alive: {alive or 'none'}")
    return "\n".join(lines)


def tail_text(value: object, limit: int = 2000) -> str:
    text = value.decode("utf-8", "replace") if isinstance(value, bytes) else str(value or "")
    return text[-limit:]


def tail_file(path: Path, limit: int = 2000) -> str:
    try:
        return tail_text(path.read_text(encoding="utf-8", errors="replace"), limit)
    except OSError as exc:
        return f"<unreadable: {exc}>"


def wait_for_pids_to_exit(pids: list[int], timeout: float = 15.0) -> None:
    deadline = time.time() + _scaled_timeout(timeout)
    while time.time() < deadline:
        if not any(pid_is_alive(pid) for pid in pids):
            return
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for pids to exit: {pids}")


@dataclass(frozen=True)
class LaunchedSession:
    proc: process.Popen
    session_id: str


@dataclass(frozen=True)
class _TracedEnv:
    env: EnvDict
    trace_path: str


def launch_daemonized(
    clud_binary: Path,
    env: dict[str, str],
    *args: str,
) -> LaunchedSession:
    proc = process.Popen(
        [str(clud_binary), *args],
        stdout=process.PIPE,
        stderr=process.PIPE,
        text=True,
        env=env,
    )
    session_id = read_session_id(proc)
    return LaunchedSession(proc=proc, session_id=session_id)


def launch_detached(
    clud_binary: Path,
    env: dict[str, str],
    *args: str,
    cwd: Path | None = None,
) -> LaunchedSession:
    traced = _with_exit_trace(env)
    proc = process.Popen(
        [str(clud_binary), "--detach", *args],
        stdout=process.PIPE,
        stderr=process.PIPE,
        text=True,
        env=traced.env,
        cwd=cwd,
    )
    _EXIT_TRACES[id(proc)] = traced.trace_path
    session_id = read_session_id(
        proc, describe=lambda: _describe_launch(traced.trace_path, traced.env)
    )
    return LaunchedSession(proc=proc, session_id=session_id)


# `wait_for_exit` budgets start *after* `read_session_id` saw the id, i.e.
# after the launcher already printed its detach hint and returned from the
# daemon round trip. A timeout there is therefore a teardown stall (#594),
# and without the stage trace it names nothing. Keyed by `id(proc)` because
# the Windows conftest wraps `Popen` in a subclass we should not decorate.
_EXIT_TRACES: dict[int, str] = {}


def _with_exit_trace(env: dict[str, str]) -> _TracedEnv:
    out = EnvDict(env)
    trace_fd, trace_path = tempfile.mkstemp(prefix="clud-exit-stage-", suffix=".log")
    os.close(trace_fd)
    out["CLUD_EXIT_TIMING_FILE"] = trace_path
    return _TracedEnv(env=out, trace_path=trace_path)


def _discard_exit_trace(proc: process.Popen) -> None:
    trace_path = _EXIT_TRACES.pop(id(proc), None)
    if trace_path:
        with contextlib.suppress(OSError):
            os.unlink(trace_path)


def wait_for_exit(proc: process.Popen, timeout: float = 10.0) -> int:
    """Wait for `proc`, reporting what it had emitted if it overruns.

    Issue #594: `Popen.wait` captures nothing, so the two integration victims
    that time out here (`TimeoutExpired([...clud.exe, --detach, ...], 5)` and
    the 30 s concurrent-launch one) said only that a launch was too slow —
    never how far it got. Drain the pipes on overrun instead.

    The process is killed first so `communicate` cannot block behind a child
    that is still running; a second short timeout guards even that, since a
    wedged process is one of the outcomes being investigated.
    """
    started = time.monotonic()
    try:
        code = proc.wait(timeout=timeout)
        _discard_exit_trace(proc)
        return code
    except process.TimeoutExpired as expired:
        elapsed = time.monotonic() - started
        proc.kill()
        try:
            stdout, stderr = proc.communicate(timeout=5)
        except process.TimeoutExpired:
            stdout, stderr = "<pipes unreadable after kill>", ""
        trace_path = _EXIT_TRACES.get(id(proc))
        stages = _read_exit_stages(trace_path) if trace_path else "<not traced>"
        raise AssertionError(
            f"process did not exit within {timeout}s (waited {elapsed:.1f}s)\n"
            f"--- partial stdout ---\n{stdout}\n"
            f"--- partial stderr ---\n{stderr}\n"
            f"--- exit stages ---\n{stages}"
        ) from expired


def kill_daemon_for_session(state_dir: Path, session_id: str) -> None:
    path = state_dir / "sessions" / f"{session_id}.json"
    if not path.is_file():
        return
    try:
        metadata = session_metadata(state_dir, session_id)
    except FileNotFoundError:
        return
    pid = metadata["daemon_pid"]
    start_time = metadata.get("daemon_pid_start") or 0
    # A daemon that already exited may have had its PID recycled; a tree kill
    # rooted there would take an unrelated process and its children (#1738).
    if start_time > 0 and not process_identity_is_alive(pid, start_time):
        return
    # Sessions can share one daemon. A preceding cleanup may already have
    # stopped it, so ESRCH is successful idempotent cleanup rather than a
    # test failure.
    try:
        kill_process(pid)
    except ProcessLookupError:
        pass
