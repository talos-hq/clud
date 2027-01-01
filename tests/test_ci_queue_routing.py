"""Coverage selection for the GitHub merge queue."""

from __future__ import annotations

import json
from collections.abc import Callable
from pathlib import Path

import pytest

from ci.ci_types import JsonObject, parse_object
from clud import _env


@pytest.fixture
def queue_env(monkeypatch: pytest.MonkeyPatch) -> None:
    base = "a" * 40
    monkeypatch.setenv("MERGE_REF", f"refs/heads/gh-readonly-queue/main/pr-123-{base}")
    monkeypatch.setenv("MERGE_BASE", base)
    monkeypatch.setenv("MERGE_PARENTS", base)
    monkeypatch.setenv("MERGE_PR_HEAD", "b" * 40)
    monkeypatch.setenv("GITHUB_REPOSITORY", "example/repo")
    monkeypatch.setenv("GITHUB_RUN_ID", "12")
    monkeypatch.setenv("GITHUB_RUN_ATTEMPT", "1")
    monkeypatch.setenv("GH_TOKEN", "test-token")
    monkeypatch.setattr("ci.ci_ok_attempt.urlopen", lambda *_a, **_kw: pytest.fail("live API"))


@pytest.mark.usefixtures("queue_env")
@pytest.mark.parametrize(
    ("labels", "windows", "macos", "extended"),
    [
        ([], False, False, False),
        (["ci-windows"], True, False, False),
        (["ci-macos"], False, True, False),
        (["ci-test"], True, False, True),
        (["ci-test", "ci-macos"], True, True, True),
    ],
)
def test_merge_group_restores_queue_labels(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    labels: list[str],
    windows: bool,
    macos: bool,
    extended: bool,
) -> None:
    from ci import ci_matrix
    from ci.ci_ok_attempt import AttemptConfig

    def pull(
        config: AttemptConfig,
        path: str,
        parse: Callable[[JsonObject], ci_matrix.QueuePull],
    ) -> ci_matrix.QueuePull:
        assert config.repo == "example/repo"
        assert config.token == "test-token"
        assert path == "pulls/123"
        return parse(
            parse_object(
                {
                    "number": 123,
                    "head": {"sha": "b" * 40},
                    "base": {"ref": "main", "sha": "a" * 40},
                    "labels": [{"name": label} for label in labels],
                }
            )
        )

    monkeypatch.setattr(ci_matrix, "fetch_repo_json", pull)
    paths = tmp_path / "paths"
    paths.write_text("docs/README.md\n", encoding="utf-8")
    output = tmp_path / "output"
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    assert ci_matrix.main(["--event-name", "merge_group", "--changed-files", str(paths)]) == 0
    rows = dict(line.split("=", 1) for line in output.read_text(encoding="utf-8").splitlines())
    routing = json.loads(rows["routing"])
    assert routing["run_windows_x64"] is windows
    assert routing["run_macos_arm_build"] is macos
    assert routing["run_macos_x64"] is macos
    assert routing["run_hosted_macos_arm"] is macos
    assert routing["run_linux_integration"] is extended
    assert routing["run_linux_harness"] is extended


@pytest.mark.usefixtures("queue_env")
def test_merge_group_refuses_incomplete_metadata(monkeypatch: pytest.MonkeyPatch) -> None:
    from ci import ci_matrix

    monkeypatch.setattr(
        ci_matrix,
        "fetch_repo_json",
        lambda _config, _path, parse: parse(parse_object({"number": 123})),
    )
    with pytest.raises(ValueError, match="queue PR identity mismatch"):
        ci_matrix.queue_labels(_env.snapshot())
    monkeypatch.setattr(
        ci_matrix,
        "fetch_repo_json",
        lambda _config, _path, parse: parse(parse_object({"number": 123, "base": {"ref": "main"}})),
    )
    with pytest.raises(ValueError, match="missing queue PR labels"):
        ci_matrix.queue_labels(_env.snapshot())
    monkeypatch.setenv("MERGE_REF", "refs/heads/untrusted/pr-123-" + "a" * 40)
    with pytest.raises(ValueError, match="invalid queue ref"):
        ci_matrix.queue_labels(_env.snapshot())


@pytest.mark.usefixtures("queue_env")
def test_stacked_group_conservatively_selects_all_pr_suites(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from ci import ci_matrix

    monkeypatch.setenv("MERGE_PARENTS", "b" * 40)
    assert set(ci_matrix.queue_labels(_env.snapshot()).split(",")) == {
        "ci-macos",
        "ci-test",
        "ci-windows",
    }


@pytest.mark.usefixtures("queue_env")
@pytest.mark.parametrize(
    ("fetched", "live"),
    [
        ("b" * 40, "c" * 40),
        ("b" * 40, None),
        (None, "b" * 40),
        ("invalid", "invalid"),
        ("b" * 39, "b" * 39),
    ],
)
def test_unbound_queue_labels_cannot_reduce_coverage(
    monkeypatch: pytest.MonkeyPatch, fetched: str | None, live: str | None
) -> None:
    from ci import ci_matrix

    if fetched is None:
        monkeypatch.delenv("MERGE_PR_HEAD")
    else:
        monkeypatch.setenv("MERGE_PR_HEAD", fetched)
    response = ci_matrix.parse_queue_pull(
        parse_object(
            {
                "number": 123,
                "head": {"sha": live} if live is not None else {},
                "base": {"ref": "main", "sha": "a" * 40},
                "labels": [],
            }
        )
    )
    monkeypatch.setattr(ci_matrix, "fetch_repo_json", lambda *_: response)
    assert set(ci_matrix.queue_labels(_env.snapshot()).split(",")) == {
        "ci-macos",
        "ci-test",
        "ci-windows",
    }
