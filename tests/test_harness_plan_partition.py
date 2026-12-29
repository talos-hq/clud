"""Unit tests for `ci/harness_plan.py` POSIX concurrent/serial partitioning (#3567, #3635)."""

from __future__ import annotations

from ci import harness_plan as plan


def test_partition_runs_isolates_reaper_and_schedules_largest_non_terminal_first() -> None:
    names = [
        "api::a",
        "cli::one",
        "cli::two",
        "cli::three",
        "pty::first",
        "pty::second",
        "reaper::sweep",
        "signals::ctrlc",
    ]
    runs = plan.split_runs(names)
    partitioned = plan.partition_runs(runs)
    concurrent, serial = partitioned.concurrent, partitioned.serial
    assert [r.category for r in serial] == ["reaper"]
    assert all(r.category != "reaper" for r in concurrent)
    # Non-terminal batches (largest first: cli with 3 tests) precede per-test PTY runs.
    assert concurrent[0].category == "cli"
    assert not concurrent[0].terminal
    first_pty = next(i for i, r in enumerate(concurrent) if r.terminal)
    assert all(not r.terminal for r in concurrent[:first_pty])
    assert all(r.terminal for r in concurrent[first_pty:])
    # Every test is preserved without loss or duplication.
    all_tests = [t for r in (*concurrent, *serial) for t in r.tests]
    assert sorted(all_tests) == sorted(names)


def test_run_split_harness_partitions_concurrent_then_serial_on_posix(
    monkeypatch, tmp_path
) -> None:
    """#3567/#3635: `run_split_harness` executes concurrent runs buffered, then serial reaper."""
    from dataclasses import dataclass
    from pathlib import Path

    from ci import platforms, run_bundle

    @dataclass(frozen=True)
    class _DispatchEvent:
        category: str
        buffered: bool

    monkeypatch.setattr(platforms, "is_windows", lambda: False)
    monkeypatch.setattr(
        run_bundle,
        "list_tests",
        lambda _harness, _env: ["cli::one", "pty::first", "reaper::sweep"],
    )
    events: list[_DispatchEvent] = []

    def fake_entry(
        _argv: list[str],
        _harness_name: str,
        run: plan.HarnessRun,
        _log_name: str | None,
        _env: dict[str, str],
        *,
        buffered: bool,
    ) -> str | None:
        events.append(_DispatchEvent(category=run.category, buffered=buffered))
        return None

    monkeypatch.setattr(run_bundle, "_run_split_entry", fake_entry)
    rc = run_bundle.run_split_harness(
        [str(Path(tmp_path) / "integration")], {"CLUD_SPLIT_HARNESS_WORKERS": "2"}
    )
    assert rc == 0
    assert events[-1] == _DispatchEvent(category="reaper", buffered=False)
    assert sorted(events[:-1], key=lambda item: item.category) == [
        _DispatchEvent(category="cli", buffered=True),
        _DispatchEvent(category="pty", buffered=True),
    ]
