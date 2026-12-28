"""Tests for Python packaging metadata needed by local builds."""

from __future__ import annotations

import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, cast

import pytest
import tomllib

ROOT = Path(__file__).resolve().parent.parent


def _pyproject() -> dict:
    with (ROOT / "pyproject.toml").open("rb") as handle:
        return tomllib.load(handle)


def test_declared_versions_move_in_lockstep() -> None:
    """`pyproject.toml`, the Cargo workspace, and `clud.__version__` agree.

    This exists because they did not. `src/clud/__init__.py` sat at 2.2.0
    while the other two were at 2.4.1 — five releases of drift — so
    `import clud; clud.__version__` reported a version that had not shipped in
    months. Nothing caught it, because nothing compared them.

    The Python shim is the easy one to forget: neither maturin nor cargo ever
    reads it, so a stale value breaks no build and produces no error anywhere.
    Only a human importing the package sees the wrong number.
    """
    pyproject_version = _pyproject()["project"]["version"]

    cargo_match = re.search(
        r'^version = "([^"]+)"', (ROOT / "Cargo.toml").read_text(encoding="utf-8"), re.M
    )
    assert cargo_match, "no version in Cargo.toml"

    shim_match = re.search(
        r'^__version__ = "([^"]+)"',
        (ROOT / "src" / "clud" / "__init__.py").read_text(encoding="utf-8"),
        re.M,
    )
    assert shim_match, "no __version__ in src/clud/__init__.py"

    assert pyproject_version == cargo_match.group(1) == shim_match.group(1), (
        "version drift: "
        f"pyproject.toml={pyproject_version}, "
        f"Cargo.toml={cargo_match.group(1)}, "
        f"clud.__version__={shim_match.group(1)}"
    )


def _backend_soldr_policy() -> str:
    """The rolling soldr policy used by the PEP 517 backend."""
    build_system = _pyproject()["build-system"]
    requirements = [
        requirement.lower().replace(" ", "") for requirement in build_system["requires"]
    ]

    assert len(requirements) == 1, f"expected exactly one build requirement, got {requirements}"
    assert requirements == ["soldr"], (
        f"build-system.requires must use the rolling soldr release policy, got {requirements!r}"
    )
    return "latest"


def _setup_soldr_sources() -> list[Path]:
    """Every workflow or composite action that can contain setup-soldr."""
    workflows = ROOT / ".github" / "workflows"
    actions = ROOT / ".github" / "actions"
    paths = [
        *workflows.glob("*.yml"),
        *workflows.glob("*.yaml"),
        *actions.glob("*/action.yml"),
        *actions.glob("*/action.yaml"),
    ]
    return sorted(
        path for path in set(paths) if "forge-ci/setup-soldr" in path.read_text(encoding="utf-8")
    )


def _action_input_default(source_name: str, text: str, input_name: str) -> str:
    """Resolve a composite action's literal top-level input default."""
    lines = text.splitlines()
    input_header = f"  {input_name}:"
    input_index = next(
        (index for index, line in enumerate(lines) if line == input_header),
        None,
    )
    assert input_index is not None, (
        f"{source_name}: setup-soldr version uses inputs.{input_name}, "
        "but that input is not declared"
    )

    for candidate in lines[input_index + 1 :]:
        if candidate and not candidate.startswith(" "):
            break
        if candidate.startswith("  ") and not candidate.startswith("    "):
            break
        match = re.fullmatch(
            r"""    default:\s*(?P<quote>["']?)(?P<version>latest|[\d.]+)(?P=quote)\s*""",
            candidate,
        )
        if match is not None:
            return match.group("version")

    raise AssertionError(
        f"{source_name}: inputs.{input_name} needs a literal version default "
        "so it can be checked against the build-backend pin"
    )


@dataclass(frozen=True)
class _SetupSoldrStep:
    source_name: str
    ref: str
    version: str


def _setup_soldr_steps_in_text(  # noqa: C901
    source_name: str, text: str
) -> list[_SetupSoldrStep]:
    """Parse setup-soldr steps and resolve a composite input's default."""
    steps: list[_SetupSoldrStep] = []
    lines = text.splitlines()
    uses_pattern = re.compile(
        r"^(?P<indent> *)(?P<dash>-\s+)?uses:\s*"
        r"forge-ci/setup-soldr@(?P<ref>\S+)(?:\s+#.*)?\s*$"
    )

    for index, line in enumerate(lines):
        uses = uses_pattern.fullmatch(line)
        if uses is None:
            continue

        content_indent = len(uses.group("indent")) + len(uses.group("dash") or "")
        step_indent = content_indent - 2
        assert step_indent >= 0, f"{source_name}: malformed setup-soldr step indentation"

        step_end = len(lines)
        for candidate_index in range(index + 1, len(lines)):
            candidate = lines[candidate_index]
            stripped = candidate.lstrip()
            if not stripped or stripped.startswith("#"):
                continue
            indent = len(candidate) - len(stripped)
            if indent <= step_indent:
                step_end = candidate_index
                break

        with_index = next(
            (
                candidate_index
                for candidate_index in range(index + 1, step_end)
                if lines[candidate_index].strip() == "with:"
                and len(lines[candidate_index]) - len(lines[candidate_index].lstrip())
                == content_indent
            ),
            None,
        )

        version: str | None = None
        if with_index is not None:
            for candidate in lines[with_index + 1 : step_end]:
                stripped = candidate.lstrip()
                if not stripped or stripped.startswith("#"):
                    continue
                indent = len(candidate) - len(stripped)
                if indent <= content_indent:
                    break
                if indent != content_indent + 2:
                    continue
                literal = re.fullmatch(
                    r"""version:\s*(?P<quote>["']?)(?P<version>latest|[\d.]+)(?P=quote)\s*""",
                    stripped,
                )
                if literal is not None:
                    version = literal.group("version")
                    break
                forwarded = re.fullmatch(
                    r"version:\s*\$\{\{\s*inputs\.(?P<input>[\w-]+)\s*\}\}\s*",
                    stripped,
                )
                if forwarded is not None:
                    version = _action_input_default(source_name, text, forwarded.group("input"))
                    break

        version = version or "action default"
        steps.append(_SetupSoldrStep(source_name, uses.group("ref"), version))
    return steps


def _setup_soldr_steps() -> list[_SetupSoldrStep]:
    """Every `forge-ci/setup-soldr` step with its workflow name, action ref, and version.

    Parsed without a YAML dependency, but indentation still matters. A version
    must either be literal or forwarded from a composite-action input with a
    literal default. An unrelated ``env.version`` must not satisfy the guard.
    """
    steps: list[_SetupSoldrStep] = []
    for path in _setup_soldr_sources():
        text = path.read_text(encoding="utf-8")
        source_name = path.relative_to(ROOT).as_posix()
        steps.extend(_setup_soldr_steps_in_text(source_name, text))
    return steps


def test_setup_soldr_parser_rejects_version_outside_with() -> None:
    workflow = """
jobs:
  test:
    steps:
      - uses: forge-ci/setup-soldr@v0.9.66
        env:
          version: 0.8.28
        with:
          cache: true
"""
    assert _setup_soldr_steps_in_text("bad.yml", workflow) == [
        _SetupSoldrStep("bad.yml", "v0.9.66", "action default")
    ]


def test_pip_build_uses_soldr_pep517_backend() -> None:
    build_system = _pyproject()["build-system"]

    assert build_system["build-backend"] == "soldr"
    assert "backend-path" not in build_system
    # The backend follows the same rolling release policy as setup-soldr.
    assert _backend_soldr_policy() == "latest"


def _install_script_soldr() -> str:
    """The soldr version `./install` puts on a developer's PATH by default."""
    text = (ROOT / "install").read_text(encoding="utf-8")
    match = re.search(r'^VERSION="\$\{SOLDR_VERSION:-(latest|[\d.]+)\}"', text, re.M)
    assert match, 'install: no rolling `VERSION="${SOLDR_VERSION:-latest}"` default found'
    return match.group(1)


def test_soldr_release_policy_moves_in_lockstep() -> None:
    """The build-backend pin, every CI toolchain pin, and `./install` agree.

    Under RUST-013, `setup-soldr` omits the literal `version:` input so it
    follows the pinned `setup-soldr` release without a stale version override,
    while the PEP 517 backend and `./install` stay rolling (`latest`).
    """
    steps = _setup_soldr_steps()
    assert steps, "no forge-ci/setup-soldr steps found in .github"
    assert [step.source_name for step in steps] == [".github/actions/setup-build/action.yml"]

    expected = _backend_soldr_policy()
    drift = [(step.source_name, step.version) for step in steps if step.version != "action default"]
    installed = _install_script_soldr()
    if installed != expected:
        drift.append(("install", installed))

    assert not drift, (
        "soldr release-policy drift: expected setup-soldr to omit literal `version:` "
        f"(action default) and pyproject/install to use {expected}, but "
        + ", ".join(f"{name} uses {version}" for name, version in drift)
    )

    # The setup-soldr *action* ref (major tag v0 or a 40-char commit SHA) is
    # decoupled from the soldr *tool* version, which is what the lockstep above
    # enforces. All call sites must still agree on one ref.
    action_pins = {step.ref for step in steps}
    assert len(action_pins) == 1, f"setup-soldr action refs disagree: {sorted(action_pins)}"
    pin = next(iter(action_pins))
    assert pin == "v0" or re.fullmatch(r"[0-9a-f]{40}", pin), (
        f"setup-soldr action ref must be 'v0' or a 40-char SHA, got {pin!r}"
    )


def test_install_script_uses_wheel_with_legacy_fallback() -> None:
    """`./install` must handle the asset format the pinned release ships.

    soldr 0.8.x stopped publishing `.tar.gz`/`.zip` and ships `.tar.zst`,
    which needs a `zstd` binary the script cannot assume (git-bash on Windows
    has GNU tar but no zstd, so even `tar --zstd` fails with "Cannot exec").
    The script therefore prefers the release's wheel — a plain zip carrying
    the same binary — and keeps the legacy archive only as a fallback for
    0.7.x, which published no wheels.

    Without this, the lockstep test above is satisfiable by a script that
    404s on every download.
    """
    text = (ROOT / "install").read_text(encoding="utf-8")

    assert 'wheel_asset="soldr-${VERSION}-py3-none-${wheel_tag}.whl"' in text, (
        "install must resolve the wheel asset; the .tar.zst archives soldr "
        "0.8.x publishes cannot be extracted without a zstd binary"
    )
    assert "legacy_asset=" in text, "install must keep the 0.7.x archive fallback"
    assert 'if [[ "$VERSION" == 0.7.* ]]; then' in text, (
        "only soldr 0.7.x should use the legacy archive path"
    )
    assert '"$target_dir/python.exe" -c' in text
    assert '"$target_dir/python" -c' in text
    assert "command -v python3" in text  # asserts the installer's fallback; python-name-lint: allow


def test_ci_setup_soldr_cooks_only_with_the_build_target() -> None:
    """The dependency cook runs inside the setup-soldr step, before
    `Prepare cross toolchain` exports the blessed toolchain env. That is only
    correct because `soldr cook --target X` applies the same blessed prep as
    `soldr build --target X` (zackees/soldr#3858, soldr 0.9.39): a cook
    without `--target` is a host cook whose units the build rebuilds, which is
    why clud ran with `prebuild-deps: none` until #2049. So the build lane
    cooks, and only ever with its own target and the build's profile; every
    other setup-soldr consumer stays off.
    """
    build_setup = ROOT / ".github" / "actions" / "setup-build" / "action.yml"
    text = build_setup.read_text(encoding="utf-8")
    assert "prebuild-deps: ${{ inputs.cook == 'true' && 'soldr-cook' || 'none' }}" in text
    # Forge-ci first: compile lanes and self-hosted Dell runs cook; a hosted
    # call that does not compile skips the ~1 GB cook restore (#2071).
    from ci.build_target_plan import (
        BuildProfile,
        BuildStrategy,
        BuildTargetPlanInput,
        compute_build_target_plan,
    )

    reusable = (ROOT / ".github" / "workflows" / "_build-target.yml").read_text(encoding="utf-8")
    assert "cook: ${{ fromJSON(steps.plan.outputs.plan).setup_cook }}" in reusable

    def _plan(*, compile_bins: bool, runner_labels: str, runner_env: str) -> bool:
        return compute_build_target_plan(
            BuildTargetPlanInput(
                target="x86_64-unknown-linux-gnu",
                strategy=BuildStrategy.SOLDR,
                profile=BuildProfile.DEV,
                compile_bins=compile_bins,
                bundle=True,
                publish_bundle=True,
                run_unit_tests=False,
                wheel_artifact="",
                standalone_artifact="",
                candidate_artifact="",
                include_sdist=False,
                sign_windows=False,
                runner_labels=runner_labels,
                save_cache="auto",
                workflow_ref="talos-hq/clud/.github/workflows/ci.yml@refs/heads/main",
                repository="talos-hq/clud",
                ref="refs/heads/main",
                event_name="push",
                runner_os="Linux",
                runner_env=runner_env,
            )
        ).setup_cook

    assert _plan(compile_bins=True, runner_labels="", runner_env="github-hosted")
    assert _plan(compile_bins=False, runner_labels='["self-hosted"]', runner_env="self-hosted")
    assert not _plan(compile_bins=False, runner_labels="", runner_env="github-hosted")
    assert (
        "prebuild-deps-flags: --target ${{ inputs.target }} --workspace"
        "${{ inputs.profile == 'release' && ' --release' || '' }}"
        "${{ inputs.cook-all-targets == 'true' && ' -- --all-targets' || '' }}"
    ) in text
    for path in _setup_soldr_sources():
        if path == build_setup:
            continue
        assert "prebuild-deps: soldr-cook" not in path.read_text(encoding="utf-8"), path


def test_soldr_workflows_can_quarantine_yanked_dependency_caches() -> None:
    """Top-level workflows stay least-privilege; jobs reaching setup-soldr grant actions: write."""
    for relative in (
        ".github/workflows/ci.yml",
        ".github/workflows/auto-release.yml",
    ):
        text = (ROOT / relative).read_text(encoding="utf-8")
        top_permissions = text.split("permissions:", 1)[1].split("\njobs:", 1)[0]
        assert "contents: read" in top_permissions, relative
        assert "actions: write" not in top_permissions, relative
        assert "id-token: write" not in top_permissions, relative

    build_target = (ROOT / ".github" / "workflows" / "_build-target.yml").read_text(
        encoding="utf-8"
    )
    assert "actions: write" in build_target.split("\njobs:\n", 1)[1]
    ci_yml = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    lint_job = ci_yml.split("\n  lint:\n", 1)[1].split("\n  pool-builds:\n", 1)[0]
    assert "actions: write" in lint_job


def test_ci_setup_soldr_cook_profile_matches_the_real_build() -> None:
    setup = ROOT / ".github" / "actions" / "setup-build" / "action.yml"
    build = ROOT / ".github" / "workflows" / "_build-target.yml"

    setup_text = setup.read_text(encoding="utf-8")
    build_text = build.read_text(encoding="utf-8")
    assert "${{ inputs.profile == 'release' && ' --release' || '' }}" in setup_text
    assert "profile: ${{ inputs.profile }}" in build_text


def test_mcp_sdk_is_a_base_dependency() -> None:
    # Hermes runs `python -m clud.mcp_server` from a plain `uv tool install
    # clud`; an opt-in extra was dropped by reinstalls and broke it silently.
    project = _pyproject()["project"]
    mcp = [d for d in project["dependencies"] if d.startswith("mcp")]
    assert mcp == ["mcp>=2.1; sys_platform != 'win32' or platform_machine != 'ARM64'"]
    # The extra stays as an empty alias so `clud[mcp]` still resolves.
    assert project["optional-dependencies"]["mcp"] == []


def test_bridge_fixture_skips_cleanly_when_mcp_sdk_is_absent(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Windows arm64 excludes `mcp` (and therefore `anyio`). Any test requesting
    # the shared `bridge` fixture must skip via pytest rather than failing with
    # `ModuleNotFoundError` when `src/clud/mcp_server.py` executes.
    from tests import conftest as root_conftest

    monkeypatch.setitem(sys.modules, "mcp", None)
    monkeypatch.setitem(sys.modules, "anyio", None)
    with pytest.raises(pytest.skip.Exception):
        next(cast(Any, root_conftest.bridge).__wrapped__(monkeypatch))


def test_setup_soldr_uses_its_current_repository() -> None:
    """setup-soldr moved to forge-ci; the old name works only by redirect (#2419)."""
    stale = [
        f"{path.relative_to(ROOT)}:{number}"
        for path in (ROOT / ".github").rglob("*.y*ml")
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1)
        if "uses:" in line and "zackees/setup-soldr@" in line
    ]
    assert not stale, f"repin to forge-ci/setup-soldr: {stale}"


def test_setup_soldr_cache_steps_wire_the_s3_remote_cache() -> None:
    """Every `cache: true` setup-soldr step gets the S3 cache, and its keys arrive.

    #2462: bucket/endpoint as inputs, credentials as step env. Reusable
    workflows get no secrets by default, so every caller that reaches such a
    step must pass `secrets: inherit`; the composite setup-build action cannot
    read secrets, so each of its callers forwards them as inputs.
    """
    workflows = ROOT / ".github" / "workflows"
    for path in _setup_soldr_sources():
        text = path.read_text(encoding="utf-8")
        name = path.relative_to(ROOT).as_posix()
        for block in re.split(r"\n\s*- (?:name: .*\n\s*(?:if: .*\n\s*)?)?uses: ", text)[1:]:
            if not block.startswith("forge-ci/setup-soldr@") or "cache: true" not in block:
                continue
            assert "s3-bucket: forge-ci-cache" in block, name
            assert "s3-endpoint: sfo3.digitaloceanspaces.com" in block, name
            assert "s3-region: sfo3" in block, name
            assert "s3-cache-limit: 50G" in block, name
            for key in ("SOLDR_S3_CACHE_ACCESS_KEY", "SOLDR_S3_CACHE_SECRET_KEY"):
                assert f"{key}: ${{{{" in block, f"{name}: {key} not exported"

    # Reusable workflows that (transitively) reach a cache step.
    # SEC-001: callers must forward explicit S3 secrets rather than `secrets: inherit`.
    reaching = {"_build-target.yml", "ci.yml", "installer-check.yml"}
    for path in workflows.glob("*.yml"):
        text = path.read_text(encoding="utf-8")
        assert not re.search(r"^\s*secrets:\s*inherit\s*$", text, re.M), (
            f"{path.name}: must forward explicit secrets instead of `secrets: inherit` (SEC-001)"
        )
        for match in re.finditer(
            r"^    uses: \./\.github/workflows/(\S+)\n((?:    #.*\n)*)(    \S.*)?$", text, re.M
        ):
            if match.group(1) not in reaching:
                continue
            job = text[match.start() :].split("\n\n  ")[0]
            assert "SOLDR_S3_CACHE_ACCESS_KEY: ${{ secrets.SOLDR_S3_CACHE_ACCESS_KEY }}" in job, (
                f"{path.name}: caller of {match.group(1)} lacks explicit SOLDR_S3_CACHE_ACCESS_KEY"
            )
            assert "SOLDR_S3_CACHE_SECRET_KEY: ${{ secrets.SOLDR_S3_CACHE_SECRET_KEY }}" in job, (
                f"{path.name}: caller of {match.group(1)} lacks explicit SOLDR_S3_CACHE_SECRET_KEY"
            )
        for match in re.finditer(
            r"uses: \./\.github/actions/setup-build\n((?:\s+.*\n){1,12})", text
        ):
            assert "s3-access-key: ${{ secrets.SOLDR_S3_CACHE_ACCESS_KEY }}" in match.group(1), (
                path.name
            )
            assert "s3-secret-key: ${{ secrets.SOLDR_S3_CACHE_SECRET_KEY }}" in match.group(1), (
                path.name
            )


def test_forge_ci_cache_budget_is_50_gib_and_uses_shared_cook_store_pin() -> None:
    """#3176/#3208/#3251/#3415/#3418: setup-soldr pin (wrapped in setup-build) and 50 GiB caps."""
    expected_sha = "b2adb4d556f6a3d73664602d0ea29a8ccaf1da61"
    sources = _setup_soldr_sources()
    assert [p.relative_to(ROOT).as_posix() for p in sources] == [
        ".github/actions/setup-build/action.yml"
    ]
    for path in sources:
        text = path.read_text(encoding="utf-8")
        pins = re.findall(r"forge-ci/setup-soldr@([0-9a-f]{40})", text)
        assert pins, f"{path}: expected forge-ci/setup-soldr SHA pin"
        assert set(pins) == {expected_sha}, f"{path}: unexpected pin {pins}"

    setup_build = (ROOT / ".github" / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    ci_yml = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    lint_job = ci_yml.split("\n  lint:\n", 1)[1].split("\n  dylint-crates:\n", 1)[0]

    assert "ZCCACHE_CACHE_SIZE_BYTES=53687091200" in setup_build
    expected_max = (
        "cache-payload-max-bytes: ${{ runner.environment == 'self-hosted' && '50GiB' || '8GiB' }}"
    )
    assert expected_max in setup_build
    assert (
        "build-cache-mode: ${{ runner.environment == 'self-hosted' && 'full' || 'thin' }}"
        in setup_build
    )
    assert "save-cache-remote: ${{ inputs.save-cache-remote }}" in setup_build
    assert "uses: ./.github/actions/setup-build" in lint_job
    assert 'dylint-cache: "true"' in lint_job
