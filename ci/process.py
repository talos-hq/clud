"""Process helpers for CI scripts, backed exclusively by running-process."""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal, TypedDict, overload

from running_process import PIPE, CompletedProcess, RunningProcess

if TYPE_CHECKING:
    from running_process import CpuPriority, ProcessInfo
    from typing_extensions import Unpack


class RunOptions(TypedDict, total=False):
    """`RunningProcess.run` keywords beyond the command, `text` and `timeout`."""

    bufsize: int
    executable: str | None
    input: str | bytes | None
    stdin: int | None
    stdout: int | None
    stderr: int | None
    capture_output: bool
    shell: bool
    cwd: str | Path | None
    check: bool
    encoding: str | None
    errors: str | None
    env: dict[str, str] | None
    universal_newlines: bool
    on_timeout: Callable[[ProcessInfo], None] | None
    raise_on_abnormal_exit: bool
    nice: int | CpuPriority | None
    creationflags: int


@overload
def run(
    *args: Any,
    text: Literal[True],
    timeout: int | float | None = None,
    **kwargs: Unpack[RunOptions],
) -> CompletedProcess[str]: ...


@overload
def run(
    *args: Any,
    text: bool | None = None,
    timeout: int | float | None = None,
    **kwargs: Unpack[RunOptions],
) -> CompletedProcess[Any]: ...


def run(
    *args: Any,
    text: bool | None = None,
    timeout: int | float | None = None,
    **kwargs: Unpack[RunOptions],
) -> CompletedProcess[Any]:
    """Run a command while preserving `subprocess.run` capture semantics."""
    if text is None:
        text = (
            kwargs.get("encoding") is not None
            or kwargs.get("errors") is not None
            or bool(kwargs.get("universal_newlines", False))
        )
    if kwargs.get("capture_output"):
        # `running-process` merges stderr into stdout unless this is explicit;
        # Python's `subprocess.run(capture_output=True)` captures both streams.
        kwargs.setdefault("stderr", PIPE)
    return RunningProcess.run(*args, timeout=timeout, text=text, **kwargs)


def check_output(
    args: str | list[str],
    *,
    cwd: Path | str | None = None,
    text: bool = True,
    timeout: int | float | None = None,
    **kwargs: Any,
) -> str | bytes:
    return RunningProcess.run(
        args,
        cwd=cwd,
        capture_output=True,
        text=text,
        check=True,
        timeout=timeout,
        **kwargs,
    ).stdout
