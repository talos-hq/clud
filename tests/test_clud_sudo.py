"""`clud sudo`: the masked prompt is the only route from the user to sudo.

A fake sudo models the behaviour measured on classic sudo 1.9 and sudo-rs 0.2
with no controlling terminal: a ticket is keyed on the parent process, `-n`
never prompts, and `-S` reads one password line from stdin. A fake lokr
answers prompts from a queue, so no dialog ever opens.
"""

import json
import os
import shutil
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

import pytest

from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from tests._timeouts import scaled
from tests.json_types import JsonValue
from tests.test_hello import _run

PASSWORD = "pw-SENTINEL-4711"

pytestmark = pytest.mark.skipif(IS_WINDOWS, reason="sudo is a Unix tool")

FAKE_SUDO = r"""
import json, os, sys
state = os.environ["FAKE_SUDO_STATE"]
mode = open(os.path.join(state, "mode")).read().strip()
expected = open(os.path.join(state, "expected")).read()
args = sys.argv[1:]
with open(os.path.join(state, "calls.jsonl"), "a") as log:
    log.write(json.dumps({"argv": args, "password_in_env": any(
        expected in value for value in os.environ.values())}) + "\n")
flags, index, prompt = set(), 0, "Password: "
while index < len(args) and args[index].startswith("-"):
    flag = args[index]
    index += 1
    if flag == "--":
        break
    if flag == "-p":
        prompt = args[index]
        index += 1
        continue
    flags.update(flag[1:])
command = args[index:]
ticket = os.path.join(state, "ticket")
if "k" in flags:
    if os.path.exists(ticket):
        os.remove(ticket)
    if not command:
        sys.exit(0)
if mode == "denied":
    print("Sorry, user alice may not run sudo on host.", file=sys.stderr)
    sys.exit(1)


def read_line():
    line = b""
    while not line.endswith(b"\n"):
        byte = os.read(0, 1)
        if not byte:
            return None
        line += byte
    return line.decode().rstrip("\n")


# timestamp_type=global: the ticket is the user's, whoever the parent is.
fresh = os.path.exists(ticket) and (mode == "global" or open(ticket).read() == str(os.getppid()))
if mode != "nopasswd" and not fresh:
    if "n" in flags:
        print("sudo: a password is required", file=sys.stderr)
        sys.exit(1)
    if "S" not in flags:
        print("sudo: a terminal is required to read the password", file=sys.stderr)
        sys.exit(1)
    for attempt in range(3):
        sys.stderr.write(prompt)
        sys.stderr.flush()
        line = read_line()
        with open(os.path.join(state, "reads.jsonl"), "a") as log:
            log.write(json.dumps(line is not None) + "\n")
        if line == expected:
            break
        if line is None:
            print("sudo: no password was provided", file=sys.stderr)
            sys.exit(1)
        print("Sorry, try again.", file=sys.stderr)
    else:
        print("sudo: 3 incorrect password attempts", file=sys.stderr)
        sys.exit(1)
    if mode != "no-ticket":
        open(ticket, "w").write(str(os.getppid()))
if "v" in flags or not command:
    sys.exit(0)
os.execvp(command[0], command)
"""

FAKE_LOKR = r"""
import json, os, pathlib, socket, struct, sys, time
state = pathlib.Path(os.environ["FAKE_SUDO_STATE"])
record = {"argv": sys.argv[1:], "open": None, "replies": [], "submits": 0}


def save():
    with open(state / "lokr.jsonl", "a") as log:
        log.write(json.dumps(record) + "\n")


def pop():
    answers = (state / "answers").read_text().splitlines()
    if not answers:
        return None
    (state / "answers").write_text("".join(line + "\n" for line in answers[1:]))
    return answers[0]


if "--session" not in sys.argv:
    save()
    sys.exit(2)
channel = socket.socket(fileno=3)


def send(kind, payload):
    channel.sendall(kind + struct.pack(">I", len(payload)) + payload)


def send_json(message):
    send(b"J", json.dumps(message).encode())


def receive():
    header = b""
    while len(header) < 5:
        chunk = channel.recv(5 - len(header))
        if not chunk:
            return None
        header += chunk
    size = struct.unpack(">I", header[1:])[0]
    payload = b""
    while len(payload) < size:
        payload += channel.recv(size - len(payload))
    assert header[:1] == b"J", "clud never sends a secret frame"
    return json.loads(payload)


send_json({"type": "hello", "protocol": 1, "version": "0.1.3"})
record["open"] = receive()
send_json({"type": "status", "event": "mapped"})
deadline = time.monotonic() + record["open"].get("deadline_secs", 300)
code = 1
while True:
    answer = pop()
    # Record before the final frame: clud may stop lokr as soon as it reads it.
    if answer is None or answer == "CANCEL":
        save()
        send_json({"type": "cancelled"})
        code = 3
        break
    if answer == "HANG":
        time.sleep(max(0, deadline - time.monotonic()))
        save()
        send_json({"type": "timeout"})
        code = 4
        break
    record["submits"] += 1
    send_json({"type": "submit", "duration_id": os.environ.get("FAKE_LOKR_DURATION") or None})
    send(b"S", answer.encode())
    reply = receive()
    while reply is not None and reply["type"] == "verifying":
        reply = receive()
    if reply is None:
        save()
        break
    record["replies"].append(reply)
    if reply["type"] == "rejected" and reply["attempts_left"] > 0:
        continue
    save()
    send_json({"type": "closed"})
    code = 0 if reply["type"] in ("accepted", "downgraded") else 1
    break
sys.exit(code)
"""

COMMAND = ["--", "sh", "-c", "echo RAN-AS-ROOT; cat; echo STDIN-DONE"]


def _script(path: Path, body: str) -> Path:
    path.write_text(f"#!{sys.executable}\n{body}")
    path.chmod(0o700)
    return path


def _sudo(tmp_path: Path, mode: str, answers: list[str], *args: str, extra_env=None):
    state = tmp_path / "state"
    state.mkdir(exist_ok=True)
    (state / "mode").write_text(mode)
    (state / "expected").write_text(PASSWORD)
    (state / "answers").write_text("".join(answer + "\n" for answer in answers))
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir(exist_ok=True)
    _script(bin_dir / "sudo", FAKE_SUDO)
    lokr = _script(tmp_path / "lokr", FAKE_LOKR)
    result = _run(
        "sudo",
        *(args or COMMAND),
        input_data="AGENT-STDIN\n",
        env_overrides={
            "PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
            "FAKE_SUDO_STATE": str(state),
            "CLUD_INTEGRATION_TESTS": "1",
            "CLUD_TEST_LOKR_BINARY": str(lokr),
            "LOKR_TEST_MODE": "1",
            # Never fall back to the developer's own askpass dialog.
            "SUDO_ASKPASS": "",
            # The session cache has its own tests below; keep these in-process.
            "CLUD_SUDO_REMEMBER_SECS": "0",
            **(extra_env or {}),
        },
    )
    calls = []
    if (state / "calls.jsonl").exists():
        calls = [json.loads(line) for line in (state / "calls.jsonl").read_text().splitlines()]
    prompts = []
    if (state / "lokr.jsonl").exists():
        prompts = [json.loads(line) for line in (state / "lokr.jsonl").read_text().splitlines()]
    return result, calls, prompts


def _assert_secret_never_leaked(result, calls, prompts) -> None:
    assert PASSWORD not in result.stdout + result.stderr
    for call in calls:
        assert PASSWORD not in " ".join(call["argv"]), call
        assert not call["password_in_env"], call
    for prompt in prompts:
        assert PASSWORD not in json.dumps(prompt), prompt


def test_password_from_masked_prompt_runs_the_command_once(tmp_path: Path) -> None:
    result, calls, prompts = _sudo(tmp_path, "password", [PASSWORD])
    assert result.returncode == 0, result.stderr
    assert "RAN-AS-ROOT" in result.stdout
    # The command keeps the caller's stdin; the password never reaches it.
    assert "AGENT-STDIN" in result.stdout
    assert calls[0]["argv"] == ["-n", "-v"]
    assert calls[1]["argv"] == ["-S", "-p", "clud-sudo-password-request:%p\n", "-v"]
    assert calls[-2]["argv"][:2] == ["-n", "sh"]
    assert calls[-1]["argv"] == ["-k"]
    assert len(prompts) == 1
    # One lokr session over fd 3; nothing of the request is in argv (#3121).
    assert prompts[0]["argv"] == ["request", "--session"]
    opened = prompts[0]["open"]
    assert opened["type"] == "open"
    assert opened["kind"] == "elevation"
    assert opened["command"].startswith("sh -c")
    assert opened["max_attempts"] == 3
    assert 0 < opened["deadline_secs"] <= 285
    assert prompts[0]["replies"] == [{"type": "accepted"}]
    _assert_secret_never_leaked(result, calls, prompts)


def test_wrong_passwords_reprompt_then_succeed(tmp_path: Path) -> None:
    result, calls, prompts = _sudo(tmp_path, "password", ["wrong-1", "wrong-2", PASSWORD])
    assert result.returncode == 0, result.stderr
    assert "RAN-AS-ROOT" in result.stdout
    # Every retry happens in the same window (F7).
    assert len(prompts) == 1
    assert prompts[0]["submits"] == 3
    assert prompts[0]["replies"] == [
        {"type": "rejected", "attempt": 2, "attempts_left": 2},
        {"type": "rejected", "attempt": 3, "attempts_left": 1},
        {"type": "accepted"},
    ]
    _assert_secret_never_leaked(result, calls, prompts)


def test_three_wrong_passwords_run_nothing(tmp_path: Path) -> None:
    result, calls, prompts = _sudo(tmp_path, "password", ["wrong-1", "wrong-2", "wrong-3"])
    assert result.returncode == 1
    assert "RAN-AS-ROOT" not in result.stdout
    assert "rejected the password 3 times" in result.stderr
    assert len(prompts) == 1
    assert prompts[0]["submits"] == 3
    assert prompts[0]["replies"][-1] == {"type": "rejected", "attempt": 3, "attempts_left": 0}
    assert not any(call["argv"][:2] == ["-n", "sh"] for call in calls)
    # One sudo session read exactly one line per prompt: no extra empty-password
    # attempt for pam_faillock to count.
    reads = (tmp_path / "state" / "reads.jsonl").read_text().split()
    assert reads == ["true", "true", "true"]
    assert sum(call["argv"][:1] == ["-S"] for call in calls) == 1


def test_cancel_runs_nothing(tmp_path: Path) -> None:
    result, calls, prompts = _sudo(tmp_path, "password", ["CANCEL"])
    assert result.returncode == 3
    assert "cancelled; nothing was run" in result.stderr
    assert "RAN-AS-ROOT" not in result.stdout
    assert [call["argv"][:2] for call in calls] == [["-n", "-v"], ["-S", "-p"]]
    assert len(prompts) == 1


def test_unanswered_prompt_times_out_and_runs_nothing(tmp_path: Path) -> None:
    result, calls, prompts = _sudo(
        tmp_path,
        "password",
        ["HANG"],
        extra_env={"CLUD_SECRET_PROMPT_TIMEOUT_SECS": "2"},
    )
    assert result.returncode == 4, result.stderr
    assert "nobody answered the sudo prompt" in result.stderr
    assert "RAN-AS-ROOT" not in result.stdout
    assert len(prompts) == 1
    assert not any(call["argv"][:2] == ["-n", "sh"] for call in calls)


def test_passwordless_sudo_never_prompts(tmp_path: Path) -> None:
    result, calls, prompts = _sudo(tmp_path, "nopasswd", [])
    assert result.returncode == 0, result.stderr
    assert "RAN-AS-ROOT" in result.stdout
    assert prompts == []
    assert all("-S" not in call["argv"] for call in calls)


def test_refused_account_is_reported_without_a_prompt(tmp_path: Path) -> None:
    result, _calls, prompts = _sudo(tmp_path, "denied", [PASSWORD])
    assert result.returncode == 1
    assert "may not run sudo" in result.stderr
    assert "no prompt was opened" in result.stderr
    assert prompts == []


def test_no_ticket_policy_pipes_the_password_to_the_command_sudo(tmp_path: Path) -> None:
    result, calls, prompts = _sudo(tmp_path, "no-ticket", [PASSWORD])
    assert result.returncode == 0, result.stderr
    assert "RAN-AS-ROOT" in result.stdout
    # sudo consumed the only stdin line; the command reads end of input.
    assert "STDIN-DONE" in result.stdout
    assert "AGENT-STDIN" not in result.stdout
    assert calls[-2]["argv"][:4] == ["-S", "-p", "", "sh"]
    _assert_secret_never_leaked(result, calls, prompts)


def test_clud_owned_sudo_options_are_refused(tmp_path: Path) -> None:
    for argv in (["--", "-A", "id"], ["--", "-S", "id"], ["--", "-v"], ["--", "-u", "root"]):
        result, calls, prompts = _sudo(tmp_path, "password", [PASSWORD], *argv)
        assert result.returncode == 2, (argv, result.stderr)
        assert calls == [], argv
        assert prompts == []


def test_dry_run_shows_the_plan_without_prompting(tmp_path: Path) -> None:
    result, calls, prompts = _sudo(
        tmp_path,
        "password",
        [PASSWORD],
        "--dry-run",
        "--reason",
        "Install foo",
        "--",
        "apt-get",
        "install",
        "-y",
        "foo",
    )
    assert result.returncode == 0, result.stderr
    assert "Administrator (sudo) password for " in result.stdout
    assert "Run as root: apt-get install -y foo" in result.stdout
    assert "Reason: Install foo" in result.stdout
    assert "sudo -n apt-get install -y foo" in result.stdout
    assert calls == []
    assert prompts == []


def _hook(tmp_path: Path, command: str):
    import shutil

    from tests import process

    name = "clud-cmd-scan.exe" if IS_WINDOWS else "clud-cmd-scan"
    binary = None
    if os.environ.get("CLUD_TEST_BINARY"):
        sibling = Path(os.environ["CLUD_TEST_BINARY"]).with_name(name)
        binary = sibling if sibling.is_file() else None
    which = shutil.which(name)
    binary = binary or (Path(which) if which else None)
    assert binary is not None, "clud-cmd-scan test binary not found"
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    env = {key: value for key, value in os.environ.items() if key != "CLUD_BAD_CMD_OVERRIDE"}
    env.update(
        HOME=str(home),
        USERPROFILE=str(home),
        CLUD_DAEMON_STATE_DIR=str(tmp_path / "hook-state"),
        CLUD_SKIP_RM_IDENTITY="1",
    )
    payload = json.dumps(
        {
            "session_id": "sudo-agent",
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": str(tmp_path),
            "tool_input": {"command": command},
        }
    )
    return process.run(
        [str(binary)],
        input=payload,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )


def test_agent_hook_refuses_raw_sudo_with_the_blessed_recipe(tmp_path: Path) -> None:
    result = _hook(tmp_path, "sudo apt-get install -y foo")
    assert result.returncode == 2, result.stdout + result.stderr
    decision = json.loads(result.stdout.strip().splitlines()[-1])
    reason = decision["hookSpecificOutput"]["permissionDecisionReason"]
    assert decision["hookSpecificOutput"]["permissionDecision"] == "deny"
    assert "`clud sudo -- apt-get install -y foo`" in reason
    assert "masked password prompt" in reason
    allowed = _hook(tmp_path, "clud sudo -- apt-get install -y foo")
    assert allowed.returncode == 0, allowed.stdout + allowed.stderr


@dataclass(frozen=True)
class _SessionEnv:
    env: EnvDict
    runtime: Path


def _session_env(tmp_path: Path, **extra: str) -> _SessionEnv:
    # Unix socket paths are capped near 108 bytes and pytest's tmp_path is
    # already longer, so the runtime dir lives directly under /tmp.
    runtime = Path(tempfile.mkdtemp(prefix="cs", dir="/tmp"))
    home = tmp_path / "persistent-home"
    home.mkdir(exist_ok=True)
    env = EnvDict(
        {
            "CLUD_SUDO_REMEMBER_SECS": "60",
            "CLUD_SESSION_ID": f"pytest-{os.getpid()}-{tmp_path.name}",
            "XDG_RUNTIME_DIR": str(runtime),
            # What clud learns about sudo must survive between calls.
            "HOME": str(home),
            # The leader watches this process as "the clud session".
            "RUNNING_PROCESS_ORIGINATOR": f"CLUD:{os.getpid()}",
            **extra,
        }
    )
    return _SessionEnv(env=env, runtime=runtime)


def _opened_durations(prompt) -> dict[str, JsonValue]:
    return {option["id"]: option for option in prompt["open"].get("durations") or []}


def test_session_grant_reuses_one_prompt_until_forgotten(tmp_path: Path) -> None:
    """#3108, #3121 6.1: a chosen duration keeps the leader's ticket, so the
    next `clud sudo` in the session runs without a prompt until --forget."""
    session = _session_env(tmp_path, FAKE_LOKR_DURATION="session")
    cache_env, runtime = session.env, session.runtime
    try:
        first, _calls, prompts = _sudo(tmp_path, "password", [PASSWORD], extra_env=cache_env)
        assert first.returncode == 0, first.stderr
        assert "RAN-AS-ROOT" in first.stdout
        # The leader ran the command with the caller's stdin.
        assert "AGENT-STDIN" in first.stdout
        assert len(prompts) == 1
        durations = _opened_durations(prompts[0])
        assert list(durations) == ["once", "session", "8h", "24h"]
        assert all(isinstance(option, dict) and option["enabled"] for option in durations.values())
        session_opt = durations["session"]
        assert isinstance(session_opt, dict)
        assert isinstance(session_opt["detail"], str)
        assert "this clud session" in session_opt["detail"]
        assert prompts[0]["replies"][-1] == {"type": "accepted"}
        second, _calls, prompts = _sudo(tmp_path, "password", [], extra_env=cache_env)
        assert second.returncode == 0, second.stderr
        assert "RAN-AS-ROOT" in second.stdout
        assert len(prompts) == 1, "the follow-up command must not prompt again"
        status, _calls, _prompts = _sudo(tmp_path, "password", [], "--status", extra_env=cache_env)
        assert status.returncode == 0, status.stderr
        assert (
            "administrator access is active for this clud session (This session)" in status.stdout
        )
        assert "left" in status.stdout
    finally:
        forgot, _calls, _prompts = _sudo(tmp_path, "password", [], "--forget", extra_env=cache_env)
    assert forgot.returncode == 0, forgot.stderr
    assert "forgot" in forgot.stdout
    # The ticket is gone with the leader: the next command prompts again.
    third, _calls, prompts = _sudo(tmp_path, "password", ["CANCEL"], extra_env=cache_env)
    assert third.returncode == 3, third.stderr
    assert len(prompts) == 2
    status, _calls, _prompts = _sudo(tmp_path, "password", [], "--status", extra_env=cache_env)
    assert "no administrator access is active" in status.stdout
    _sudo(tmp_path, "password", [], "--forget", "--all", extra_env=cache_env)
    shutil.rmtree(runtime, ignore_errors=True)


def test_just_this_once_leaves_no_ticket_in_a_session(tmp_path: Path) -> None:
    """#3121 8.3 item 7: "Just this once" is one-shot even inside a session."""
    session = _session_env(tmp_path)
    cache_env, runtime = session.env, session.runtime
    try:
        first, calls, prompts = _sudo(tmp_path, "password", [PASSWORD], extra_env=cache_env)
        assert first.returncode == 0, first.stderr
        assert len(prompts) == 1
        assert calls[-1]["argv"] == ["-k"]
        second, _calls, prompts = _sudo(tmp_path, "password", ["CANCEL"], extra_env=cache_env)
        assert second.returncode == 3, second.stderr
        assert len(prompts) == 2, "once must not be remembered"
    finally:
        _sudo(tmp_path, "password", [], "--forget", extra_env=cache_env)
        shutil.rmtree(runtime, ignore_errors=True)


def test_a_policy_without_tickets_downgrades_then_disables_durations(tmp_path: Path) -> None:
    """#3121 6.4 / 8.3 item 9: timestamp_timeout=0 ends in Downgraded, and the
    next prompt shows every duration disabled with its reason."""
    session = _session_env(tmp_path, FAKE_LOKR_DURATION="8h")
    cache_env, runtime = session.env, session.runtime
    try:
        first, _calls, prompts = _sudo(tmp_path, "no-ticket", [PASSWORD], extra_env=cache_env)
        assert first.returncode == 0, first.stderr
        assert "RAN-AS-ROOT" in first.stdout
        reply = prompts[0]["replies"][-1]
        assert reply["type"] == "downgraded"
        assert "does not keep authorization" in reply["reason"]
        second, _calls, prompts = _sudo(tmp_path, "no-ticket", [PASSWORD], extra_env=cache_env)
        assert second.returncode == 0, second.stderr
        assert len(prompts) == 2, "nothing could be remembered"
        durations = _opened_durations(prompts[1])
        once_opt = durations["once"]
        assert isinstance(once_opt, dict)
        assert once_opt["enabled"]
        for key in ("session", "8h", "24h"):
            opt = durations[key]
            assert isinstance(opt, dict)
            assert not opt["enabled"]
            why = opt["why_disabled"]
            assert isinstance(why, str)
            assert "asks for the password every time" in why
    finally:
        _sudo(tmp_path, "password", [], "--forget", extra_env=cache_env)
        shutil.rmtree(runtime, ignore_errors=True)


def test_a_global_ticket_is_described_as_user_wide(tmp_path: Path) -> None:
    """#3121 8.3 item 10: with timestamp_type=global the helper line says the
    grant covers all of the user's processes."""
    session = _session_env(tmp_path, FAKE_LOKR_DURATION="session")
    cache_env, runtime = session.env, session.runtime
    try:
        first, _calls, _prompts = _sudo(tmp_path, "global", [PASSWORD], extra_env=cache_env)
        assert first.returncode == 0, first.stderr
        _sudo(tmp_path, "global", [], "--forget", extra_env=cache_env)
        second, _calls, prompts = _sudo(tmp_path, "global", ["CANCEL"], extra_env=cache_env)
        assert second.returncode == 3, second.stderr
        session_opt = _opened_durations(prompts[-1])["session"]
        assert isinstance(session_opt, dict)
        assert isinstance(session_opt["detail"], str)
        assert "all of your processes on this computer" in session_opt["detail"]
    finally:
        _sudo(tmp_path, "password", [], "--forget", extra_env=cache_env)
        shutil.rmtree(runtime, ignore_errors=True)


def test_a_grant_ends_when_its_clud_session_exits(tmp_path: Path) -> None:
    """#3121 6.3: the leader watches the session that asked and revokes the
    grant when it exits."""
    import time

    from tests import process

    session = process.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
    session_env = _session_env(
        tmp_path, FAKE_LOKR_DURATION="session", RUNNING_PROCESS_ORIGINATOR=f"CLUD:{session.pid}"
    )
    cache_env, runtime = session_env.env, session_env.runtime
    try:
        first, _calls, _prompts = _sudo(tmp_path, "password", [PASSWORD], extra_env=cache_env)
        assert first.returncode == 0, first.stderr
        session.kill()
        session.wait()
        budget = scaled(15)
        assert budget is not None
        deadline = time.monotonic() + budget
        while time.monotonic() < deadline:
            status, _calls, _prompts = _sudo(
                tmp_path, "password", [], "--status", extra_env=cache_env
            )
            if "no administrator access is active" in status.stdout:
                break
            time.sleep(1)
        assert "no administrator access is active" in status.stdout, status.stdout
        # The leader ran sudo -k on its way out.
        assert not (tmp_path / "state" / "ticket").exists()
    finally:
        _sudo(tmp_path, "password", [], "--forget", extra_env=cache_env)
        shutil.rmtree(runtime, ignore_errors=True)


def test_session_cache_is_off_without_a_clud_session(tmp_path: Path) -> None:
    env = {"CLUD_SUDO_REMEMBER_SECS": "60", "CLUD_SESSION_ID": ""}
    result, calls, prompts = _sudo(tmp_path, "password", [PASSWORD], extra_env=env)
    assert result.returncode == 0, result.stderr
    assert len(prompts) == 1
    # In-process path: clud itself drops the ticket at the end.
    assert calls[-1]["argv"] == ["-k"]
