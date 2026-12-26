"""Subprocess tests for repo instruction-doc truncation guard (#3521).

Exercises `clud doctor` (human output and `--json` `repo_doc_warnings`)
against synthetic repos covering oversized docs, symlink deduplication,
divergent non-pointer `AGENTS.md` + `CLAUDE.md` pairs, and the
`repo_docs.warn_bytes = 0` opt-out, while verifying doctor's exit code stays
untouched by advisory doc warnings.
"""

from __future__ import annotations

import json
import os
from pathlib import Path

from test_hello import CLUD, copied_clud_env

from tests import process


def _isolated_env(tmp_path: Path) -> dict[str, str]:
    home = tmp_path / "home"
    state = tmp_path / "state"
    home.mkdir(exist_ok=True)
    state.mkdir(exist_ok=True)
    env = copied_clud_env(Path(CLUD))
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    env["CLUD_DAEMON_STATE_DIR"] = str(state)
    env["CLUD_SESSION_DB"] = str(state / "foreground.redb")
    env["CLUD_SESSION_LOCK"] = str(state / "foreground.lock")
    env["PATH"] = str(Path(CLUD).parent)
    for key in ("CLUD_RM_SHIM_DIR",):
        env.pop(key, None)
    return env


def _run_doctor(cwd: Path, env: dict[str, str], *extra: str) -> process.CompletedProcess[str]:
    return process.run(
        [CLUD, "doctor", *extra],
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )


def test_doctor_reports_oversized_claude_md_without_failing_exit_code(tmp_path: Path) -> None:
    clean_repo = tmp_path / "clean_repo"
    (clean_repo / ".git").mkdir(parents=True)
    repo = tmp_path / "repo"
    (repo / ".git").mkdir(parents=True)
    content = ("x" * 63 + "\n") * 400  # 25_600 bytes (25.0 KiB), 400 lines
    (repo / "CLAUDE.md").write_bytes(content.encode("utf-8"))

    env = _isolated_env(tmp_path)

    clean_res = _run_doctor(clean_repo, env, "--json")
    clean_payload = json.loads(clean_res.stdout)
    assert clean_payload["repo_doc_warnings"] == []

    json_res = _run_doctor(repo, env, "--json")
    # Advisory repo_doc_warnings must never alter doctor's alias/daemon health exit code.
    assert json_res.returncode == clean_res.returncode, (
        f"exit code changed from {clean_res.returncode} to {json_res.returncode}\n"
        f"stderr:\n{json_res.stderr}\nstdout:\n{json_res.stdout}"
    )
    payload = json.loads(json_res.stdout)
    assert payload["findings"] == clean_payload["findings"]
    warnings = payload["repo_doc_warnings"]
    assert len(warnings) == 1, warnings
    entry = warnings[0]
    assert entry["kind"] == "oversized"
    assert entry["severity"] == "critical"
    assert entry["file"] == "CLAUDE.md"
    assert entry["bytes"] == 25_600
    assert entry["lines"] == 400
    assert "GEN-044" in entry["fix_prompt"]
    assert "\n" not in entry["fix_prompt"]

    human_res = _run_doctor(repo, env)
    assert human_res.returncode == clean_res.returncode, (
        f"stderr:\n{human_res.stderr}\nstdout:\n{human_res.stdout}"
    )
    assert "repo doc warning: CLAUDE.md is 25.0 KiB (25600 bytes, 400 lines)" in human_res.stdout
    assert "Fix prompt:" in human_res.stdout
    assert "GEN-044" in human_res.stdout


def test_doctor_respects_repo_docs_warn_bytes_zero_opt_out(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    (repo / ".git").mkdir(parents=True)
    (repo / "AGENTS.md").write_text("x" * 30_000, encoding="utf-8")

    env = _isolated_env(tmp_path)
    clud_dir = Path(env["HOME"]) / ".clud"
    clud_dir.mkdir(parents=True, exist_ok=True)
    (clud_dir / "settings.json").write_text(
        json.dumps({"repo_docs": {"warn_bytes": 0}}),
        encoding="utf-8",
    )

    res = _run_doctor(repo, env, "--json")
    payload = json.loads(res.stdout)
    assert payload["repo_doc_warnings"] == []


def test_doctor_deduplicates_symlink_and_flags_divergent_pair(tmp_path: Path) -> None:
    env = _isolated_env(tmp_path)

    # Divergent non-pointer AGENTS.md + CLAUDE.md pair.
    div_repo = tmp_path / "divergent"
    (div_repo / ".git").mkdir(parents=True)
    (div_repo / "AGENTS.md").write_bytes(("# Agents\n" + ("rule\n" * 50)).encode("utf-8"))
    (div_repo / "CLAUDE.md").write_bytes(("# Claude\n" + ("other\n" * 60)).encode("utf-8"))

    div_res = _run_doctor(div_repo, env, "--json")
    div_payload = json.loads(div_res.stdout)
    div_warnings = div_payload["repo_doc_warnings"]
    assert any(w["kind"] == "divergent_pair" for w in div_warnings), div_warnings

    # Symlinked pair AGENTS.md -> CLAUDE.md reports once with no drift warning.
    sym_repo = tmp_path / "symlinked"
    (sym_repo / ".git").mkdir(parents=True)
    target = sym_repo / "CLAUDE.md"
    target.write_bytes((("y" * 63 + "\n") * 350).encode("utf-8"))
    link = sym_repo / "AGENTS.md"
    try:
        os.symlink(target, link)
    except OSError:
        return

    sym_res = _run_doctor(sym_repo, env, "--json")
    sym_payload = json.loads(sym_res.stdout)
    sym_warnings = sym_payload["repo_doc_warnings"]
    assert len(sym_warnings) == 1, sym_warnings
    assert sym_warnings[0]["kind"] == "oversized"
    assert sym_warnings[0]["file"] == "CLAUDE.md"
    assert sym_warnings[0]["symlinked_from"] == ["AGENTS.md"]
