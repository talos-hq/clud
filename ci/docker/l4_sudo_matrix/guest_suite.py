#!/usr/bin/env python
"""In-container L4 real-sudo / sudo-rs matrix runner (#3307).

Runs as root inside a throwaway distro container to configure sudoers/PAM
policies per scenario, then executes `/usr/local/bin/clud sudo` as the
unprivileged user `alice` with a scripted lokr `--session` wire driver.
Uses POSIX `os.fork`/`os.execve` so it needs only stdlib Python inside minimal
distro images.
"""

from __future__ import annotations

import argparse
import json
import os
import pwd
import shutil
import signal
import stat
import sys
import tempfile
import time
from dataclasses import dataclass
from enum import Enum
from pathlib import Path


class AccountKind(Enum):
    ALICE = "alice"
    ROOT = "root"
    OTHER = "other"


class LokrReplyKind(Enum):
    ACCEPTED = "accepted"
    REJECTED = "rejected"
    DOWNGRADED = "downgraded"
    OTHER = "other"


class SudoGrantStatus(Enum):
    ACTIVE = "active"
    INACTIVE = "inactive"


@dataclass(frozen=True)
class LokrRecord:
    submits: int
    open_account: AccountKind
    reply_kinds: tuple[LokrReplyKind, ...]


def parse_account_kind(raw: object) -> AccountKind:
    if raw == "alice":
        return AccountKind.ALICE
    if raw == "root":
        return AccountKind.ROOT
    return AccountKind.OTHER


def parse_lokr_reply_kind(raw: object) -> LokrReplyKind:
    if raw == "accepted":
        return LokrReplyKind.ACCEPTED
    if raw == "rejected":
        return LokrReplyKind.REJECTED
    if raw == "downgraded":
        return LokrReplyKind.DOWNGRADED
    return LokrReplyKind.OTHER


def parse_uid(stdout: str) -> int | None:
    text = stdout.strip()
    return int(text) if text.isdigit() else None


def parse_sudo_grant_status(stdout: str) -> SudoGrantStatus:
    return SudoGrantStatus.ACTIVE if "active" in stdout.lower() else SudoGrantStatus.INACTIVE


def parse_forgot_confirmed(stdout: str) -> bool:
    return "forgot" in stdout.lower()


def parse_is_sudo_rs(text: str) -> bool:
    return "sudo-rs" in text.lower()


def parse_has_targetpw(line: str) -> bool:
    return "targetpw" in line


# pyrighter: edge
def parse_lokr_record(raw: object) -> LokrRecord:
    if not isinstance(raw, dict):
        return LokrRecord(submits=0, open_account=AccountKind.OTHER, reply_kinds=())
    submits_raw = raw.get("submits", 0)
    submits = submits_raw if isinstance(submits_raw, int) else 0
    open_msg = raw.get("open")
    account = (
        parse_account_kind(open_msg.get("account"))
        if isinstance(open_msg, dict)
        else AccountKind.OTHER
    )
    replies = raw.get("replies")
    reply_kinds = (
        tuple(parse_lokr_reply_kind(r.get("type")) for r in replies if isinstance(r, dict))
        if isinstance(replies, list)
        else ()
    )
    return LokrRecord(submits=submits, open_account=account, reply_kinds=reply_kinds)


@dataclass(frozen=True)
class CmdResult:
    returncode: int
    stdout: str
    stderr: str


@dataclass(frozen=True)
class SudoVersion:
    version_line: str
    is_sudo_rs: bool


class GuestEnv(dict[str, str]):
    """Mutable environment dict for guest container commands."""


ALICE_PASS = "l4-test-pass-4711"
ROOT_PASS = "l4-root-pass-9999"
SUDOERS_DROPIN = Path("/etc/sudoers.d/99-clud-l4-scenario")
CLUD_BIN = Path("/usr/local/bin/clud")

SESSION_LOKR_SCRIPT = r"""#!/usr/bin/env python
import json, os, pathlib, socket, struct, sys

state = pathlib.Path(os.environ["L4_LOKR_STATE"])
record = {"argv": sys.argv[1:], "open": None, "replies": [], "submits": 0}


def save():
    with open(state / "lokr.jsonl", "a", encoding="utf-8") as fh:
        fh.write(json.dumps(record) + "\n")


def pop_answer():
    path = state / "answers"
    lines = path.read_text(encoding="utf-8").splitlines() if path.exists() else []
    if not lines:
        return None
    path.write_text("".join(line + "\n" for line in lines[1:]), encoding="utf-8")
    return lines[0]


if "--session" not in sys.argv:
    save()
    sys.exit(2)

channel = socket.socket(fileno=3)


def send_frame(kind, payload):
    channel.sendall(kind + struct.pack(">I", len(payload)) + payload)


def send_json(msg):
    send_frame(b"J", json.dumps(msg).encode("utf-8"))


def recv():
    header = b""
    while len(header) < 5:
        chunk = channel.recv(5 - len(header))
        if not chunk:
            return None
        header += chunk
    size = struct.unpack(">I", header[1:])[0]
    body = b""
    while len(body) < size:
        chunk = channel.recv(size - len(body))
        if not chunk:
            return None
        body += chunk
    assert header[:1] == b"J", "clud never sends a secret frame"
    return json.loads(body)


def submit_next():
    item = pop_answer()
    if item is None:
        save()
        send_json({"type": "cancelled"})
        return False
    secret, _, duration = item.partition("|")
    record["submits"] += 1
    send_json({"type": "submit", "duration_id": duration or None})
    send_frame(b"S", secret.encode("utf-8"))
    return True


send_json({"type": "hello", "protocol": 1, "version": "0.1.5"})
record["open"] = recv()
send_json({"type": "status", "event": "mapped"})
send_json({"type": "status", "event": "focused", "focused": True})

if submit_next():
    while True:
        reply = recv()
        if reply is None:
            break
        record["replies"].append(reply)
        kind = reply.get("type")
        if kind == "verifying":
            continue
        if kind == "rejected" and reply.get("attempts_left", 0) > 0:
            if not submit_next():
                break
            continue
        save()
        send_json({"type": "closed"})
        break
else:
    channel.close()
    sys.exit(3)

channel.close()
"""


def _read_fd_all(fd: int) -> bytes:
    chunks: list[bytes] = []
    while True:
        chunk = os.read(fd, 8192)
        if not chunk:
            break
        chunks.append(chunk)
    os.close(fd)
    return b"".join(chunks)


def run_cmd(
    argv: list[str],
    *,
    env: dict[str, str] | None = None,
    as_user: str | None = None,
    timeout_s: float = 30.0,
) -> CmdResult:
    """Run `argv` without a controlling tty, optionally dropping to `as_user`."""
    out_r, out_w = os.pipe()
    err_r, err_w = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.setsid()
        os.dup2(out_w, 1)
        os.dup2(err_w, 2)
        devnull = os.open("/dev/null", os.O_RDONLY)
        os.dup2(devnull, 0)
        for fd in (out_r, out_w, err_r, err_w, devnull):
            os.close(fd)
        if as_user is not None:
            pw = pwd.getpwnam(as_user)
            os.initgroups(as_user, pw.pw_gid)
            os.setgid(pw.pw_gid)
            os.setuid(pw.pw_uid)
        final_env = dict(os.environ if env is None else env)
        try:
            os.execvpe(argv[0], argv, final_env)
        except OSError as exc:
            os.write(2, f"exec failed: {exc}\n".encode())
            os._exit(127)
    os.close(out_w)
    os.close(err_w)
    deadline = time.monotonic() + timeout_s
    exit_code: int | None = None
    while time.monotonic() < deadline:
        waited, status = os.waitpid(pid, os.WNOHANG)
        if waited == pid:
            exit_code = os.waitstatus_to_exitcode(status)
            break
        time.sleep(0.05)
    if exit_code is None:
        os.killpg(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        exit_code = 124
    stdout = _read_fd_all(out_r).decode("utf-8", errors="replace")
    stderr = _read_fd_all(err_r).decode("utf-8", errors="replace")
    return CmdResult(returncode=exit_code, stdout=stdout, stderr=stderr)


def set_sudoers(lines: list[str], *, allow_targetpw: bool = False) -> None:
    effective = list(lines)
    if not allow_targetpw and not any(parse_has_targetpw(line) for line in effective):
        # openSUSE Tumbleweed ships `Defaults targetpw` in /usr/etc/sudoers.
        # Disable it for user-password scenarios; targetpw has its own test.
        if Path("/usr/etc/sudoers").is_file():
            effective.insert(0, "Defaults !targetpw")
    if not effective:
        SUDOERS_DROPIN.unlink(missing_ok=True)
        return
    SUDOERS_DROPIN.write_text("\n".join(effective) + "\n", encoding="utf-8")
    os.chmod(SUDOERS_DROPIN, 0o440)


def sudo_version_info() -> SudoVersion:
    res = run_cmd(["sudo", "--version"])
    text = (res.stdout + "\n" + res.stderr).strip()
    return SudoVersion(
        version_line=text.splitlines()[0] if text else f"exit={res.returncode}",
        is_sudo_rs=parse_is_sudo_rs(text),
    )


def reset_faillock() -> None:
    if shutil.which("faillock"):
        run_cmd(["faillock", "--user", "alice", "--reset"])


def make_env(
    state_dir: Path,
    lokr_path: Path,
    extra: dict[str, str] | None = None,
) -> GuestEnv:
    pw = pwd.getpwnam("alice")
    env = GuestEnv(
        {
            "HOME": pw.pw_dir,
            "USER": "alice",
            "LOGNAME": "alice",
            "PATH": "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            "CLUD_INTEGRATION_TESTS": "1",
            "CLUD_TEST_LOKR_BINARY": str(lokr_path),
            "LOKR_TEST_MODE": "1",
            "SUDO_ASKPASS": "",
            "CLUD_SUDO_REMEMBER_SECS": "0",
            "L4_LOKR_STATE": str(state_dir),
        }
    )
    if extra:
        env.update(extra)
    return env


def clear_state(state_dir: Path, answers: list[str]) -> None:
    (state_dir / "lokr.jsonl").unlink(missing_ok=True)
    (state_dir / "answers").write_text("".join(item + "\n" for item in answers), encoding="utf-8")
    os.chmod(state_dir / "answers", 0o666)
    caps = Path(pwd.getpwnam("alice").pw_dir) / ".clud" / "state" / "sudo-capabilities.json"
    caps.unlink(missing_ok=True)
    run_cmd(["sudo", "-k"], as_user="alice")


# pyrighter: edge
def load_lokr_records(state_dir: Path) -> list[LokrRecord]:
    path = state_dir / "lokr.jsonl"
    if not path.exists():
        return []
    return [
        parse_lokr_record(json.loads(line))
        for line in path.read_text(encoding="utf-8").splitlines()
        if line
    ]


def check_correct_and_prompt_parse(state_dir: Path, lokr_path: Path) -> None:
    set_sudoers([])
    clear_state(state_dir, [f"{ALICE_PASS}|once"])
    res = run_cmd(
        [str(CLUD_BIN), "sudo", "--", "id", "-u"],
        env=make_env(state_dir, lokr_path),
        as_user="alice",
    )
    assert res.returncode == 0, (
        f"correct password failed: code={res.returncode} out={res.stdout!r} err={res.stderr!r}"
    )
    assert parse_uid(res.stdout) == 0, res.stdout
    records = load_lokr_records(state_dir)
    assert len(records) == 1, records
    assert records[0].submits == 1
    assert records[0].open_account is AccountKind.ALICE, records[0]
    assert LokrReplyKind.ACCEPTED in records[0].reply_kinds, records


def check_wrong_then_right_and_three_wrong(state_dir: Path, lokr_path: Path) -> None:
    set_sudoers([])
    reset_faillock()
    clear_state(state_dir, ["wrong-1|once", f"{ALICE_PASS}|once"])
    res = run_cmd(
        [str(CLUD_BIN), "sudo", "--", "id", "-u"],
        env=make_env(state_dir, lokr_path),
        as_user="alice",
    )
    assert res.returncode == 0, (
        f"wrong-then-right failed: {res.returncode} {res.stdout!r} {res.stderr!r}"
    )
    assert parse_uid(res.stdout) == 0, f"wrong-then-right out: {res.stdout!r}"
    records = load_lokr_records(state_dir)
    assert len(records) == 1, records
    assert records[0].submits == 2, records
    types = records[0].reply_kinds
    assert LokrReplyKind.REJECTED in types, types
    assert LokrReplyKind.ACCEPTED in types, types

    reset_faillock()
    clear_state(state_dir, ["bad-1|once", "bad-2|once", "bad-3|once"])
    res = run_cmd(
        [str(CLUD_BIN), "sudo", "--", "id", "-u"],
        env=make_env(state_dir, lokr_path),
        as_user="alice",
    )
    assert res.returncode != 0, f"3 wrong unexpectedly succeeded: {res.returncode} {res.stdout!r}"
    assert parse_uid(res.stdout) != 0, f"3 wrong unexpectedly ran as root: {res.stdout!r}"
    records = load_lokr_records(state_dir)
    assert len(records) == 1, records
    assert records[0].submits == 3, records
    reset_faillock()


def check_timestamp_timeout_zero(state_dir: Path, lokr_path: Path) -> None:
    set_sudoers(["Defaults timestamp_timeout=0"])
    holder = _spawn_holder()
    try:
        clear_state(state_dir, [f"{ALICE_PASS}|session"])
        env = make_env(
            state_dir,
            lokr_path,
            {
                "CLUD_SESSION_ID": "l4-no-ticket",
                "RUNNING_PROCESS_ORIGINATOR": f"CLUD:{holder}",
                "CLUD_SUDO_REMEMBER_SECS": "300",
            },
        )
        res = run_cmd([str(CLUD_BIN), "sudo", "--", "id", "-u"], env=env, as_user="alice")
        assert res.returncode == 0, (
            f"timeout=0 failed: {res.returncode} {res.stdout!r} {res.stderr!r}"
        )
        assert parse_uid(res.stdout) == 0, f"timeout=0 out: {res.stdout!r}"
        records = load_lokr_records(state_dir)
        assert len(records) == 1
        assert LokrReplyKind.DOWNGRADED in records[0].reply_kinds, records
    finally:
        _stop_holder(holder)
        set_sudoers([])


def check_targetpw_and_requiretty(state_dir: Path, lokr_path: Path, is_sudo_rs: bool) -> None:
    set_sudoers(["Defaults targetpw"], allow_targetpw=True)
    clear_state(state_dir, [f"{ROOT_PASS}|once"])
    res = run_cmd(
        [str(CLUD_BIN), "sudo", "--", "id", "-u"],
        env=make_env(state_dir, lokr_path),
        as_user="alice",
    )
    if not is_sudo_rs:
        assert res.returncode == 0, (
            f"targetpw failed: {res.returncode} {res.stdout!r} {res.stderr!r}"
        )
        assert parse_uid(res.stdout) == 0, f"targetpw out: {res.stdout!r}"
        records = load_lokr_records(state_dir)
        assert records, records
        assert records[0].open_account is AccountKind.ROOT, records

    set_sudoers(["Defaults requiretty"])
    clear_state(state_dir, [f"{ALICE_PASS}|once"])
    res = run_cmd(
        [str(CLUD_BIN), "sudo", "--", "id", "-u"],
        env=make_env(state_dir, lokr_path),
        as_user="alice",
        timeout_s=15.0,
    )
    if not is_sudo_rs:
        assert res.returncode != 0, f"requiretty should refuse without tty: {res.returncode}"
        assert parse_uid(res.stdout) != 0, f"requiretty ran as root: {res.stdout!r}"
    set_sudoers([])


def check_faillock_two_wrong_one_right(state_dir: Path, lokr_path: Path) -> None:
    set_sudoers([])
    reset_faillock()
    clear_state(state_dir, ["bad-a|once", "bad-b|once", f"{ALICE_PASS}|once"])
    res = run_cmd(
        [str(CLUD_BIN), "sudo", "--", "id", "-u"],
        env=make_env(state_dir, lokr_path),
        as_user="alice",
    )
    assert res.returncode == 0, (
        f"2-wrong-1-right failed: {res.returncode} {res.stdout!r} {res.stderr!r}"
    )
    assert parse_uid(res.stdout) == 0, f"2-wrong-1-right out: {res.stdout!r}"
    records = load_lokr_records(state_dir)
    assert len(records) == 1, records
    assert records[0].submits == 3, records
    reset_faillock()


def _spawn_holder() -> int:
    pid = os.fork()
    if pid == 0:
        pw = pwd.getpwnam("alice")
        os.setgid(pw.pw_gid)
        os.setuid(pw.pw_uid)
        os.execv("/bin/sleep", ["sleep", "120"])
    return pid


def _stop_holder(pid: int) -> None:
    try:
        os.kill(pid, signal.SIGTERM)
        os.waitpid(pid, 0)
    except OSError:
        pass


def check_session_grant_forget_expiry_and_exit(
    state_dir: Path, lokr_path: Path, is_sudo_rs: bool
) -> None:
    set_sudoers(["Defaults timestamp_type=global"] if not is_sudo_rs else [])
    holder = _spawn_holder()
    try:
        env = make_env(
            state_dir,
            lokr_path,
            {
                "CLUD_SESSION_ID": "l4-grant-main",
                "RUNNING_PROCESS_ORIGINATOR": f"CLUD:{holder}",
                "CLUD_SUDO_REMEMBER_SECS": "300",
            },
        )
        clear_state(state_dir, [f"{ALICE_PASS}|session"])
        r1 = run_cmd([str(CLUD_BIN), "sudo", "--", "id", "-u"], env=env, as_user="alice")
        assert r1.returncode == 0, f"grant 1 failed: {r1.returncode} {r1.stdout!r} {r1.stderr!r}"
        assert parse_uid(r1.stdout) == 0, r1.stdout

        # Second command reuses leader grant with ZERO prompts.
        r2 = run_cmd([str(CLUD_BIN), "sudo", "--", "id", "-u"], env=env, as_user="alice")
        assert r2.returncode == 0, f"grant 2 failed: {r2.returncode} {r2.stdout!r} {r2.stderr!r}"
        assert parse_uid(r2.stdout) == 0, r2.stdout
        assert len(load_lokr_records(state_dir)) == 1

        # --status reports active grant (and global scope on classic sudo).
        rs = run_cmd([str(CLUD_BIN), "sudo", "--status"], env=env, as_user="alice")
        assert rs.returncode == 0, rs.stdout
        assert parse_sudo_grant_status(rs.stdout) is SudoGrantStatus.ACTIVE, rs.stdout
        if not is_sudo_rs:
            assert "all of your processes" in rs.stdout, rs.stdout

        # --forget revokes immediately.
        rf = run_cmd([str(CLUD_BIN), "sudo", "--forget"], env=env, as_user="alice")
        assert rf.returncode == 0, rf.stdout
        assert parse_forgot_confirmed(rf.stdout), rf.stdout
    finally:
        _stop_holder(holder)
        set_sudoers([])

    # Deadline expiry check (3s cap).
    holder2 = _spawn_holder()
    try:
        env2 = make_env(
            state_dir,
            lokr_path,
            {
                "CLUD_SESSION_ID": "l4-grant-expiry",
                "RUNNING_PROCESS_ORIGINATOR": f"CLUD:{holder2}",
                "CLUD_SUDO_REMEMBER_SECS": "3",
            },
        )
        clear_state(state_dir, [f"{ALICE_PASS}|session", f"{ALICE_PASS}|once"])
        r1 = run_cmd([str(CLUD_BIN), "sudo", "--", "id", "-u"], env=env2, as_user="alice")
        assert r1.returncode == 0, (
            f"expiry setup failed: {r1.returncode} {r1.stdout!r} {r1.stderr!r}"
        )
        assert parse_uid(r1.stdout) == 0, r1.stdout
        time.sleep(4.0)
        r2 = run_cmd([str(CLUD_BIN), "sudo", "--", "id", "-u"], env=env2, as_user="alice")
        assert r2.returncode == 0, (
            f"post-expiry failed: {r2.returncode} {r2.stdout!r} {r2.stderr!r}"
        )
        assert parse_uid(r2.stdout) == 0, r2.stdout
        assert len(load_lokr_records(state_dir)) == 2
    finally:
        _stop_holder(holder2)

    # Session-exit teardown check.
    holder3 = _spawn_holder()
    env3 = make_env(
        state_dir,
        lokr_path,
        {
            "CLUD_SESSION_ID": "l4-grant-exit",
            "RUNNING_PROCESS_ORIGINATOR": f"CLUD:{holder3}",
            "CLUD_SUDO_REMEMBER_SECS": "300",
        },
    )
    clear_state(state_dir, [f"{ALICE_PASS}|session", f"{ALICE_PASS}|once"])
    r1 = run_cmd([str(CLUD_BIN), "sudo", "--", "id", "-u"], env=env3, as_user="alice")
    assert r1.returncode == 0, f"exit setup failed: {r1.returncode} {r1.stdout!r} {r1.stderr!r}"
    assert parse_uid(r1.stdout) == 0, r1.stdout
    _stop_holder(holder3)
    # Leader checks CLUD_SESSION_PID every SESSION_POLL (5s); wait up to 8s.
    poll_deadline = time.monotonic() + 8.0
    while time.monotonic() < poll_deadline:
        st_out = run_cmd([str(CLUD_BIN), "sudo", "--status"], env=env3, as_user="alice").stdout
        if parse_sudo_grant_status(st_out) is not SudoGrantStatus.ACTIVE:
            break
        time.sleep(0.5)
    r2 = run_cmd([str(CLUD_BIN), "sudo", "--", "id", "-u"], env=env3, as_user="alice")
    assert r2.returncode == 0, f"post-exit failed: {r2.returncode} {r2.stdout!r} {r2.stderr!r}"
    assert parse_uid(r2.stdout) == 0, r2.stdout
    assert len(load_lokr_records(state_dir)) == 2, load_lokr_records(state_dir)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--distro", required=True)
    args = parser.parse_args()
    assert CLUD_BIN.is_file(), f"missing mounted clud binary at {CLUD_BIN}"
    sudo_ver = sudo_version_info()
    version_line, is_sudo_rs = sudo_ver.version_line, sudo_ver.is_sudo_rs
    print(f"[L4:{args.distro}] sudo={version_line} sudo_rs={is_sudo_rs}", flush=True)

    state_dir = Path(tempfile.mkdtemp(prefix="clud-l4-"))
    os.chmod(state_dir, 0o777)
    lokr_path = state_dir / "fake-lokr"
    lokr_path.write_text(SESSION_LOKR_SCRIPT, encoding="utf-8")
    os.chmod(lokr_path, stat.S_IRWXU | stat.S_IRGRP | stat.S_IXGRP | stat.S_IROTH | stat.S_IXOTH)

    scenarios = [
        (
            "correct_password_and_prompt_parse",
            lambda: check_correct_and_prompt_parse(state_dir, lokr_path),
        ),
        (
            "wrong_then_right_and_3_wrong",
            lambda: check_wrong_then_right_and_three_wrong(state_dir, lokr_path),
        ),
        (
            "timestamp_timeout_0",
            lambda: check_timestamp_timeout_zero(state_dir, lokr_path),
        ),
        (
            "targetpw_and_requiretty",
            lambda: check_targetpw_and_requiretty(state_dir, lokr_path, is_sudo_rs),
        ),
        (
            "faillock_2_wrong_1_right",
            lambda: check_faillock_two_wrong_one_right(state_dir, lokr_path),
        ),
        (
            "grant_reuse_status_forget_expiry_exit",
            lambda: check_session_grant_forget_expiry_and_exit(state_dir, lokr_path, is_sudo_rs),
        ),
    ]
    for name, fn in scenarios:
        fn()
        print(f"[L4:{args.distro}] PASS {name}", flush=True)
    print(f"[L4:{args.distro}] ALL {len(scenarios)} SCENARIOS PASSED", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
