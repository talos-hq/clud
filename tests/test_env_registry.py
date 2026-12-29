"""Tests for the GEN-035/ENV-002 typed env registry and canonical env_flag_boundary (#3552)."""

from __future__ import annotations

import importlib.util
import json
import shutil
import sys
from pathlib import Path

import pytest
from running_process import RunningProcess

from ci import env_access_ratchet, env_flag_boundary, gen_env_keys_py, xbuild
from src.clud import _env as clud_env
from src.clud._env_keys import EnvKey

REPO_ROOT = Path(__file__).resolve().parents[1]


def test_env_keys_py_matches_docs_env_json() -> None:
    """`src/clud/_env_keys.py` must stay byte-identical to `docs/env.json`."""
    assert gen_env_keys_py.main(["--check"]) == 0
    registry = json.loads((REPO_ROOT / "docs" / "env.json").read_text(encoding="utf-8"))
    json_names = {entry["name"] for entry in registry["keys"]}
    py_names = {member.value for member in EnvKey}
    assert py_names == json_names


def test_canonical_boolean_spelling_matrix_matches_rust_env_flag() -> None:
    """`clud._env` must match `crates/clud-bin/src/env_flag.rs` byte-for-byte."""
    for value in ("1", "true", "TRUE", "Yes", "on", " 1 ", "ON", "\tTrue\n"):
        assert clud_env.flag_value(value), f"owned on: {value!r}"
        assert clud_env.foreign_flag_value(value), f"foreign on: {value!r}"
        assert not clud_env.is_off_value(value), f"not off: {value!r}"

    for value in ("0", "false", "FALSE", "no", "NO", "off", "OFF", " off "):
        assert not clud_env.flag_value(value), f"owned off: {value!r}"
        assert not clud_env.foreign_flag_value(value), f"foreign off: {value!r}"
        assert clud_env.is_off_value(value), f"explicit off: {value!r}"

    for value in ("", "   ", "\t"):
        assert not clud_env.flag_value(value), f"empty owned: {value!r}"
        assert not clud_env.foreign_flag_value(value), f"empty foreign: {value!r}"
        assert not clud_env.is_off_value(value), f"empty is absent, not off: {value!r}"

    for value in ("maybe", "enabled", "serde", "2"):
        assert not clud_env.flag_value(value), f"owned unknown defaults off: {value!r}"
        assert not clud_env.is_off_value(value), f"unknown is not explicit off: {value!r}"
        assert clud_env.foreign_flag_value(value), f"foreign unknown defaults on: {value!r}"


def test_flag_and_is_disabled_mapping_helpers() -> None:
    mapping = {
        EnvKey.CLUD_NO_SOUL.value: "on",
        EnvKey.CLUD_PERSISTED_READ_GUARD.value: "false",
        EnvKey.CLUD_XBUILD_SKIP_PREPARE.value: "0",
        EnvKey.GITHUB_ACTIONS.value: "custom-ci",
    }
    assert clud_env.flag(EnvKey.CLUD_NO_SOUL, mapping) is True
    assert clud_env.is_disabled(EnvKey.CLUD_PERSISTED_READ_GUARD, mapping) is True
    assert clud_env.flag(EnvKey.CLUD_XBUILD_SKIP_PREPARE, mapping) is False
    assert clud_env.foreign_flag(EnvKey.GITHUB_ACTIONS, mapping) is True
    assert clud_env.flag(EnvKey.CLUD_NO_UNLOCK, mapping) is False
    assert clud_env.is_disabled(EnvKey.CLUD_REREAD_GUARD, mapping) is False


def test_xbuild_skip_prepare_zero_or_false_does_not_skip(monkeypatch: pytest.MonkeyPatch) -> None:
    """Regression (#3552): `CLUD_XBUILD_SKIP_PREPARE=0` or `false` must not skip prepare."""
    seen: list[str] = []

    def fake_soldr_path(_env: dict[str, str] | None = None) -> str | None:
        seen.append("probed")
        return None

    from ci import env as ci_env

    monkeypatch.setattr(ci_env, "soldr_path", fake_soldr_path)

    for off_value in ("0", "false", "no", "off"):
        seen.clear()
        xbuild.prepare_toolchain_locally(
            "x86_64-unknown-linux-gnu",
            env=clud_env.child_env(
                {},
                values={EnvKey.CLUD_XBUILD_SKIP_PREPARE: off_value, EnvKey.PATH: ""},
            ),
        )
        assert seen == ["probed"], f"CLUD_XBUILD_SKIP_PREPARE={off_value!r} skipped prepare"

    for on_value in ("1", "true", "yes", "on"):
        seen.clear()
        res = xbuild.prepare_toolchain_locally(
            "x86_64-unknown-linux-gnu",
            env=clud_env.child_env(
                {},
                values={EnvKey.CLUD_XBUILD_SKIP_PREPARE: on_value, EnvKey.PATH: ""},
            ),
        )
        assert res is None
        assert seen == [], f"CLUD_XBUILD_SKIP_PREPARE={on_value!r} failed to skip prepare"


def test_forge_artifact_transfer_oidc_recognizes_on() -> None:
    """Regression (#3552): `FORGE_ARTIFACT_USE_OIDC=on` must enable OIDC."""
    script = REPO_ROOT / ".github" / "scripts" / "forge_artifact_transfer.py"
    spec = importlib.util.spec_from_file_location("forge_artifact_transfer_3552", script)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    try:
        spec.loader.exec_module(module)
        with clud_env.patch({EnvKey.FORGE_ARTIFACT_USE_OIDC: "on"}):
            assert module._default_use_oidc() is True
        with clud_env.patch({EnvKey.FORGE_ARTIFACT_USE_OIDC: "0"}):
            assert module._default_use_oidc() is False
        with clud_env.patch({EnvKey.FORGE_ARTIFACT_USE_OIDC: "false"}):
            assert module._default_use_oidc() is False
    finally:
        sys.modules.pop(spec.name, None)


def test_env_flag_boundary_passes_with_zero_violations() -> None:
    assert env_flag_boundary.main([]) == 0


def test_env_access_ratchet_reports_no_growth() -> None:
    assert env_access_ratchet.main([]) == 0


def test_ci_ok_attempt_runs_standalone_in_sparse_checkout(tmp_path: Path) -> None:
    """Regression (#3552): `CI OK` checks out only `ci/` with no `src/clud/`."""
    sparse_ci = tmp_path / "ci"
    sparse_ci.mkdir()
    for name in ("ci_ok_attempt.py", "ci_types.py"):
        shutil.copy2(REPO_ROOT / "ci" / name, sparse_ci / name)

    probe = (
        "from ci.ci_ok_attempt import config_from_env; "
        "base = {'GITHUB_REPOSITORY': 'o/r', 'GITHUB_RUN_ID': '1', 'GITHUB_RUN_ATTEMPT': '1'}; "
        "assert config_from_env(base).allow_superseded is True; "
        "assert config_from_env({**base, 'ALLOW_SUPERSEDED': 'false'}).allow_superseded is False; "
        "assert config_from_env({**base, 'ALLOW_SUPERSEDED': '0'}).allow_superseded is False; "
        "assert config_from_env({**base, 'ALLOW_SUPERSEDED': 'off'}).allow_superseded is False; "
        "assert config_from_env({**base, 'ALLOW_SUPERSEDED': 'no'}).allow_superseded is False; "
        "assert config_from_env({**base, 'ALLOW_SUPERSEDED': 'true'}).allow_superseded is True"
    )
    proc = RunningProcess.run(
        [sys.executable, "-I", "-c", f"import sys; sys.path.insert(0, {str(tmp_path)!r}); {probe}"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    assert proc.returncode == 0, f"stderr: {proc.stderr}\nstdout: {proc.stdout}"


def test_ensure_clean_tmpdir_guards_against_git_polluted_tempdir(tmp_path: Path) -> None:
    """Regression (#3638): `suite_env()` must redirect away from a `.git`-polluted TMPDIR."""
    import tempfile

    from ci import env as ci_env

    cleanup_root: Path | None = None
    if ci_env._has_git_ancestor(tmp_path):
        clean_base = next(
            (
                candidate
                for candidate in (Path("/var/tmp"), Path("/dev/shm"))
                if candidate.is_dir() and not ci_env._has_git_ancestor(candidate)
            ),
            None,
        )
        if clean_base is None:
            pytest.skip("no .git-free directory available on host")
        base = Path(tempfile.mkdtemp(prefix="clud-tmpdir-guard-", dir=str(clean_base)))
        cleanup_root = base
    else:
        base = tmp_path

    try:
        polluted_dir = base / "polluted-dir"
        (polluted_dir / ".git").mkdir(parents=True)
        nested = polluted_dir / "nested" / "work"
        nested.mkdir(parents=True)

        polluted_file = base / "polluted-file"
        polluted_file.mkdir()
        (polluted_file / ".git").write_text("gitdir: /nowhere\n", encoding="utf-8")

        clean = base / "clean-root"
        clean.mkdir()

        assert ci_env._has_git_ancestor(nested)
        assert ci_env._has_git_ancestor(polluted_file)
        assert not ci_env._has_git_ancestor(clean)

        # Polluted TMPDIR falls back past polluted candidate to the clean candidate.
        env = {"TMPDIR": str(nested), "TEMP": str(nested), "TMP": str(nested)}
        chosen = ci_env.ensure_clean_tmpdir(env, candidates=(polluted_file, clean))
        expected = clean / ci_env._clean_tmpdir_name()
        assert chosen == expected
        assert expected.is_dir()
        assert not expected.is_symlink()
        assert env == {"TMPDIR": str(expected), "TEMP": str(expected), "TMP": str(expected)}

        # Pre-existing symlink target inside a candidate root is rejected.
        symlink_root = base / "symlink-root"
        symlink_root.mkdir()
        try:
            (symlink_root / ci_env._clean_tmpdir_name()).symlink_to(polluted_dir)
        except OSError:
            pass
        else:
            sym_env = {"TMPDIR": str(nested), "TEMP": str(nested), "TMP": str(nested)}
            chosen_sym = ci_env.ensure_clean_tmpdir(sym_env, candidates=(symlink_root, clean))
            assert chosen_sym == expected

        # Already-clean TMPDIR is left untouched.
        clean_env = {"TMPDIR": str(clean), "TEMP": str(clean), "TMP": str(clean)}
        assert ci_env.ensure_clean_tmpdir(clean_env, candidates=(polluted_dir,)) is None
        assert clean_env["TMPDIR"] == str(clean)
    finally:
        if cleanup_root is not None:
            shutil.rmtree(cleanup_root, ignore_errors=True)
