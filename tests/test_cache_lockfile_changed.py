"""Pre-pruning must cover the complete incoming main push."""

from __future__ import annotations

import json
from types import SimpleNamespace

import pytest

from ci import cache_lockfile_changed


def test_lockfile_change_earlier_in_a_multi_commit_push_is_detected(monkeypatch, tmp_path):
    before = "1" * 40
    event = tmp_path / "event.json"
    event.write_text(json.dumps({"before": before}), encoding="utf-8")
    output = tmp_path / "output"
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(event))
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))

    def compare(argv, **_kwargs):
        changed = "Cargo.lock\n" if before in argv else ""
        return SimpleNamespace(returncode=0, stdout=changed, stderr="")

    monkeypatch.setattr(cache_lockfile_changed, "run", compare)
    assert cache_lockfile_changed.main([]) == 0
    assert output.read_text(encoding="utf-8") == "changed=true\n"


def test_unknown_push_base_conservatively_requires_pruning(monkeypatch, tmp_path):
    monkeypatch.delenv("GITHUB_EVENT_PATH", raising=False)
    output = tmp_path / "output"
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    monkeypatch.setattr(
        cache_lockfile_changed,
        "run",
        lambda *_args, **_kwargs: SimpleNamespace(returncode=0, stdout="", stderr=""),
    )
    assert cache_lockfile_changed.main([]) == 0
    assert output.read_text(encoding="utf-8") == "changed=true\n"


def test_git_diff_failure_fails_closed_to_changed_true(monkeypatch, tmp_path):
    before = "2" * 40
    event = tmp_path / "event.json"
    event.write_text(json.dumps({"before": before}), encoding="utf-8")
    output = tmp_path / "output"
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(event))
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    monkeypatch.setattr(
        cache_lockfile_changed,
        "run",
        lambda *_args, **_kwargs: SimpleNamespace(returncode=128, stdout="", stderr="bad object"),
    )
    assert cache_lockfile_changed.main([]) == 0
    assert output.read_text(encoding="utf-8") == "changed=true\n"


def test_missing_running_process_helper_fails_closed(monkeypatch, tmp_path):
    before = "3" * 40
    event = tmp_path / "event.json"
    event.write_text(json.dumps({"before": before}), encoding="utf-8")
    output = tmp_path / "output"
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(event))
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    monkeypatch.setattr(cache_lockfile_changed, "run", None)
    assert cache_lockfile_changed.main([]) == 0
    assert output.read_text(encoding="utf-8") == "changed=true\n"


@pytest.mark.parametrize(
    ("payload", "expected"),
    [
        ({"before": "a" * 40}, "a" * 40 + "\n"),
        ({"before": "0" * 40}, ""),
        ({"before": "not-a-sha"}, ""),
        ({}, ""),
    ],
)
def test_print_base_emits_only_valid_nonzero_push_sha(
    monkeypatch, tmp_path, capsys, payload, expected
):
    event = tmp_path / "event.json"
    event.write_text(json.dumps(payload), encoding="utf-8")
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(event))
    assert cache_lockfile_changed.main(["--print-base"]) == 0
    assert capsys.readouterr().out == expected


@pytest.mark.parametrize("watched", cache_lockfile_changed.WATCHED)
def test_changed_files_flag_detects_each_watched_file(monkeypatch, tmp_path, watched):
    listing = tmp_path / "changed.txt"
    listing.write_text(f"README.md\n{watched}\ncrates/clud-bin/src/main.rs\n", encoding="utf-8")
    output = tmp_path / "output"
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    assert cache_lockfile_changed.main(["--changed-files", str(listing)]) == 0
    assert output.read_text(encoding="utf-8") == "changed=true\n"


def test_changed_files_flag_returns_false_for_non_lockfile_push(monkeypatch, tmp_path):
    listing = tmp_path / "changed.txt"
    listing.write_text("README.md\ncrates/clud-bin/src/args.rs\n", encoding="utf-8")
    output = tmp_path / "output"
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    assert cache_lockfile_changed.main(["--changed-files", str(listing)]) == 0
    assert output.read_text(encoding="utf-8") == "changed=false\n"


def test_changed_files_flag_fails_closed_when_file_missing(monkeypatch, tmp_path):
    output = tmp_path / "output"
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    assert cache_lockfile_changed.main(["--changed-files", str(tmp_path / "missing.txt")]) == 0
    assert output.read_text(encoding="utf-8") == "changed=true\n"


def test_force_changed_flag_emits_true(monkeypatch, tmp_path):
    output = tmp_path / "output"
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    assert cache_lockfile_changed.main(["--force-changed"]) == 0
    assert output.read_text(encoding="utf-8") == "changed=true\n"
