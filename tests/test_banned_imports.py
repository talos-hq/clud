"""Tests for the narrow running-process command-builder exception."""

from pathlib import Path

import pytest

from ci.banned_imports import (
    COMMAND_BUILDER_MARKER,
    EXCLUDED_PYTHON_PARTS,
    is_allowed,
    is_excluded_python_path,
    scan_file,
    scan_python_file,
)


def test_marked_command_builder_is_allowed() -> None:
    marker = f"// {COMMAND_BUILDER_MARKER}"
    assert is_allowed("use std::process::Command;", marker)
    assert is_allowed("let mut command = Command::new(program);", marker)


def test_command_builder_exception_does_not_allow_raw_spawn() -> None:
    marker = f"// {COMMAND_BUILDER_MARKER}"
    assert not is_allowed(
        'let child = Command::new(program).spawn().expect("spawn");',
        marker,
    )


def test_unmarked_std_command_remains_banned() -> None:
    assert not is_allowed("use std::process::Command;")
    assert not is_allowed("let mut command = Command::new(program);")


def test_files_without_command_builders_skip_expensive_rust_token_scan(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import ci.banned_imports as lint_module

    source = tmp_path / "ordinary.rs"
    source.write_text("fn ordinary() {}\n", encoding="utf-8")

    def unexpected_scan(_content: str) -> str:
        raise AssertionError("token scan is unnecessary without a command builder")

    monkeypatch.setattr(lint_module, "_rust_code_only", unexpected_scan)
    assert scan_file(source) == []


@pytest.mark.parametrize("method", ["spawn", "status", "output"])
def test_scan_rejects_multiline_raw_execution(tmp_path: Path, method: str) -> None:
    source = tmp_path / "raw.rs"
    source.write_text(
        f"""// {COMMAND_BUILDER_MARKER}
let mut command = Command::new(program);
command
    .{method}()
    .expect("raw execution");
""",
        encoding="utf-8",
    )
    violations = scan_file(source)
    assert any("hand std::process::Command" in reason for _, _, reason in violations)


def test_marker_does_not_hide_another_banned_construct(tmp_path: Path) -> None:
    source = tmp_path / "mixed.rs"
    source.write_text(
        (
            "let mut command = Command::new(program); "
            f"let _ = std::process::Stdio::null(); // {COMMAND_BUILDER_MARKER}\n"
        ),
        encoding="utf-8",
    )
    violations = scan_file(source)
    assert violations


@pytest.mark.parametrize(
    "mention",
    [
        "// Never call command.spawn() directly",
        'let warning = "command.status() is forbidden";',
        'let warning = r#"command.output() is forbidden"#;',
        "/* Never call command.spawn() directly */",
    ],
)
def test_execution_mentions_in_comments_and_strings_are_ignored(
    tmp_path: Path, mention: str
) -> None:
    source = tmp_path / "mention.rs"
    source.write_text(
        f"""// {COMMAND_BUILDER_MARKER}
let mut command = Command::new(program);
{mention}
running_process::spawn(&mut command, stdio)?;
""",
        encoding="utf-8",
    )
    assert scan_file(source) == []


def test_char_literal_cannot_hide_later_raw_execution(tmp_path: Path) -> None:
    source = tmp_path / "char_then_spawn.rs"
    source.write_text(
        f"""// {COMMAND_BUILDER_MARKER}
let mut command = Command::new(program);
let quote = '\"';
command.spawn()?;
""",
        encoding="utf-8",
    )
    violations = scan_file(source)
    assert any("hand std::process::Command" in reason for _, _, reason in violations)


@pytest.mark.parametrize(
    "source",
    [
        "import subprocess\n",
        "from subprocess import run\n",
        "subprocess.run(['tool'])\n",
        "subprocess.Popen(['tool'])\n",
    ],
)
def test_python_subprocess_is_banned_in_product_tools(tmp_path: Path, source: str) -> None:
    path = tmp_path / "tool.py"
    path.write_text(source, encoding="utf-8")
    violations = scan_python_file(path)
    assert violations


def test_every_exclusion_actually_excludes_something() -> None:
    """A misspelled entry is an exclusion that silently does nothing.

    `.extern-repos` was listed as `extern-repos` for its whole life, so the
    membership test never matched and every lint run walked into checkouts of
    other people's repositories. Nothing failed -- it was just slow and noisy.
    This asserts each entry matches a path built from that very entry, which a
    typo cannot survive.
    """
    for part in EXCLUDED_PYTHON_PARTS:
        assert is_excluded_python_path(Path(part) / "inner" / "mod.py"), part


def test_third_party_checkouts_are_not_this_repos_business() -> None:
    assert is_excluded_python_path(Path(".extern-repos/dep/setup.py"))
    assert is_excluded_python_path(Path("crates/x/.venv/lib/mod.py"))
    assert is_excluded_python_path(Path(".claude/worktrees/wt/tool.py"))


def test_the_repos_own_python_is_still_scanned() -> None:
    for path in ["tests/test_hello.py", "ci/lint.py", "src/clud/__init__.py"]:
        assert not is_excluded_python_path(Path(path)), path
