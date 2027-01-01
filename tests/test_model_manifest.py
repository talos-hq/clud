"""Model publication and server-settings refresh checks."""

import json
from datetime import datetime, timezone

import pytest

from models import preserve as installer_preserve
from models import publish, refresh_openrouter, refresh_server_settings
from models.manifest import (
    CodexDefault,
    CodexEffort,
    CodexFamily,
    FamilyMap,
    PublishedManifest,
    PublishTrigger,
    build_manifest,
    merge_manifest,
    parse_codex_effort,
    parse_manifest,
    parse_manifest_text,
    should_publish,
    validate_manifest,
)


def test_latest_stable_sol_and_luna_are_selected() -> None:
    ids = ["gpt-5.6-sol", "gpt-6-sol", "gpt-6-sol-pro", "gpt-6-luna", "gpt-7-sol-preview"]
    document = build_manifest(ids, checked_at="2026-09-26T21:00:00Z")
    assert document["defaults"] == {"codex": {"model": "gpt-6-sol", "effort": "low"}}
    assert document["families"] == {"sol": "gpt-6-sol", "luna": "gpt-6-luna"}


def test_astra_6_3_is_selected_as_default_when_present() -> None:
    ids = [
        "gpt-6-astra",
        "gpt-6.2-astra",
        "gpt-6.3-astra",
        "gpt-6.3-astra-preview",
        "gpt-6.2-sol",
        "gpt-6.1-terra",
        "gpt-6-luna",
    ]
    document = build_manifest(ids, checked_at="2026-12-15T00:00:00Z")
    assert document["families"] == {
        "astra": "gpt-6.3-astra",
        "sol": "gpt-6.2-sol",
        "luna": "gpt-6-luna",
        "terra": "gpt-6.1-terra",
    }
    assert document["defaults"] == {"codex": {"model": "gpt-6.3-astra", "effort": "medium"}}
    validate_manifest(document)


def test_developer_can_override_default_family_model_and_effort() -> None:
    ids = ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6.1-terra", "gpt-6-luna"]
    low_astra = build_manifest(
        ids,
        checked_at="2026-12-15T00:00:00Z",
        default_family=CodexFamily.ASTRA,
        default_effort=CodexEffort.LOW,
    )
    assert low_astra["defaults"] == {"codex": {"model": "gpt-6.3-astra", "effort": "low"}}
    validate_manifest(low_astra)

    pinned_sol = build_manifest(
        ids,
        checked_at="2026-12-15T00:00:00Z",
        default_model="gpt-6.2-sol",
        default_effort=CodexEffort.HIGH,
    )
    assert pinned_sol["defaults"] == {"codex": {"model": "gpt-6.2-sol", "effort": "high"}}
    validate_manifest(pinned_sol)

    # Empty effort with explicit default_family=CodexFamily.ASTRA keeps Astra's medium default,
    # and pinning an older stable checkpoint (gpt-6.2-astra) validates cleanly.
    astra_default_effort = build_manifest(
        ids,
        checked_at="2026-12-15T00:00:00Z",
        default_family=CodexFamily.ASTRA,
        default_effort=parse_codex_effort(""),
    )
    assert astra_default_effort["defaults"] == {
        "codex": {
            "model": "gpt-6.3-astra",
            "effort": "medium",
        }
    }
    older_pin = build_manifest(
        ids,
        checked_at="2026-12-15T00:00:00Z",
        default_model="gpt-6.2-astra",
        default_effort=CodexEffort.LOW,
    )
    assert older_pin["defaults"] == {"codex": {"model": "gpt-6.2-astra", "effort": "low"}}
    validate_manifest(older_pin)


def test_missing_family_fails_without_replacing_publication() -> None:
    with pytest.raises(ValueError, match="luna"):
        build_manifest(["gpt-6-sol"], checked_at="2026-09-26T21:00:00Z")


def test_equal_numeric_versions_choose_deterministically() -> None:
    ids = ["gpt-6-sol", "gpt-6.0-sol", "gpt-6-luna"]
    first = build_manifest(ids, checked_at="2026-09-26T21:00:00Z")
    second = build_manifest(reversed(ids), checked_at="2026-09-26T21:00:00Z")
    assert first["families"] == second["families"]


def test_additive_future_fields_are_valid() -> None:
    document = build_manifest(["gpt-7-sol", "gpt-7-luna"], checked_at="2026-09-26T21:00:00Z")
    families, codex = document["families"], document["defaults"]["codex"]
    published = {
        **document,
        "future": {"publisher": "example"},
        "families": {**families, "future": "gpt-7-terra"},
        "defaults": {"codex": {**codex, "future": True}},
    }
    parse_manifest_text(json.dumps(published))


def test_recent_manual_publication_skips_nightly_only() -> None:
    now = datetime(2026, 9, 26, 21, tzinfo=timezone.utc)
    previous = PublishedManifest(
        checked_at=datetime(2026, 9, 26, 18, tzinfo=timezone.utc),
        trigger=PublishTrigger.MANUAL,
        families=FamilyMap({"sol": "gpt-6-sol", "luna": "gpt-6-luna"}),
        codex_default=CodexDefault(model="gpt-6-sol", effort=CodexEffort.LOW),
        has_unknown_entries=False,
    )
    assert not should_publish(previous, now=now, trigger=PublishTrigger.NIGHTLY)
    assert should_publish(previous, now=now, trigger=PublishTrigger.MANUAL)


def test_public_sources_merge_new_models_and_retain_missing_family(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from models import manifest as manifest_mod

    monkeypatch.setattr(
        manifest_mod,
        "snapshot_families",
        lambda: {
            "astra": "gpt-6.3-astra",
            "sol": "gpt-6.2-sol",
            "terra": "gpt-6.1-terra",
            "luna": "gpt-6-luna",
        },
    )

    def catalog(url: str) -> bytes:
        if url == publish.OPENROUTER_MODELS:
            return b'{"data": [{"id": "openai/gpt-7-sol"}, {"id": "openai/gpt-6.4-astra"}]}'
        assert url == publish.MODELS_DEV
        return b'{"openai": {"models": {"gpt-7-sol": {}, "gpt-6.4-astra": {}}}}'

    monkeypatch.setattr(publish, "fetch", catalog)
    previous = build_manifest(["gpt-6-sol", "gpt-6-luna"], checked_at="2026-09-25T21:00:00Z")
    document = merge_manifest(
        previous["families"],
        publish.observed_model_ids(),
        checked_at="2026-09-26T21:00:00Z",
        trigger=PublishTrigger.MANUAL,
    )
    assert document["families"] == {
        "astra": "gpt-6.4-astra",
        "sol": "gpt-7-sol",
        "luna": "gpt-6-luna",
        "terra": "gpt-6.1-terra",
    }
    assert document["defaults"] == {"codex": {"model": "gpt-6.4-astra", "effort": "medium"}}


def test_source_outages_never_remove_published_families(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from models import manifest as manifest_mod

    monkeypatch.setattr(
        manifest_mod,
        "snapshot_families",
        lambda: {
            "astra": "gpt-6.3-astra",
            "sol": "gpt-6.2-sol",
            "terra": "gpt-6.1-terra",
            "luna": "gpt-6-luna",
        },
    )
    previous = build_manifest(
        ["gpt-6.4-astra", "gpt-7-sol", "gpt-7-luna"], checked_at="2026-09-25T21:00:00Z"
    )

    previous_families = previous["families"]
    assert isinstance(previous_families, dict)

    def one_source(url: str) -> bytes:
        if url == publish.OPENROUTER_MODELS:
            raise OSError("offline")
        return b'{"openai": {"models": {"gpt-6-sol": {}, "gpt-6-luna": {}}}}'

    monkeypatch.setattr(publish, "fetch", one_source)
    merged = merge_manifest(
        previous["families"],
        publish.observed_model_ids(),
        checked_at="2026-09-26T21:00:00Z",
        trigger=PublishTrigger.MANUAL,
    )
    assert merged["families"] == {**previous_families, "terra": "gpt-6.1-terra"}

    def both_offline(url: str) -> bytes:
        raise OSError("offline")

    monkeypatch.setattr(publish, "fetch", both_offline)
    assert publish.observed_model_ids() == set()
    retained = merge_manifest(
        previous["families"], [], checked_at="2026-09-26T21:00:00Z", trigger=PublishTrigger.MANUAL
    )
    assert retained["families"] == {**previous_families, "terra": "gpt-6.1-terra"}


def test_blocked_chatgpt_model_rolls_back_even_when_catalogs_and_previous_list_it(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from models import manifest as manifest_mod

    monkeypatch.setattr(
        manifest_mod,
        "snapshot_families",
        lambda: {
            "astra": "gpt-6.3-astra",
            "sol": "gpt-6.2-sol",
            "terra": "gpt-6.1-terra",
            "luna": "gpt-6-luna",
        },
    )
    previous = build_manifest(
        ["gpt-6.2-sol", "gpt-6.1-sol", "gpt-6-luna"], checked_at="2026-09-30T11:13:37Z"
    )
    document = merge_manifest(
        previous["families"],
        ["gpt-6.2-sol", "gpt-6.1-sol", "gpt-6-sol", "gpt-6-luna"],
        checked_at="2026-10-03T21:00:00Z",
        trigger=PublishTrigger.MANUAL,
        blocked_ids=["gpt-6.2-sol", "gpt-6.1-sol"],
        default_family=CodexFamily.SOL,
        default_effort=CodexEffort.LOW,
    )
    assert document["families"] == {
        "astra": "gpt-6.3-astra",
        "sol": "gpt-6-sol",
        "luna": "gpt-6-luna",
        "terra": "gpt-6.1-terra",
    }
    assert document["defaults"] == {"codex": {"model": "gpt-6-sol", "effort": "low"}}


def test_model_stage_applies_server_policy_and_publishes_default_only_changes(
    monkeypatch: pytest.MonkeyPatch, tmp_path
) -> None:
    previous = build_manifest(
        ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6.1-terra", "gpt-6-luna"],
        checked_at="2026-09-30T11:13:37Z",
        default_family=CodexFamily.ASTRA,
        default_effort=CodexEffort.MEDIUM,
    )
    policy = tmp_path / "policy.json"
    policy.write_text(
        json.dumps(
            {
                "blocked_chatgpt_backend_models": ["gpt-6.2-sol"],
                "default_codex_family": "astra",
                "default_codex_effort": "low",
            }
        )
    )
    monkeypatch.setattr(publish, "POLICY_PATH", policy)
    monkeypatch.setattr(publish, "_previous_document", lambda: parse_manifest(previous))
    monkeypatch.setattr(
        publish, "observed_model_ids", lambda: {"gpt-6.3-astra", "gpt-6.2-sol", "gpt-6-luna"}
    )
    monkeypatch.setattr(publish, "fetch", lambda _: b"preserved installer")
    assert (
        publish.stage_site(
            tmp_path,
            trigger=PublishTrigger.MANUAL,
            now=datetime(2026, 10, 3, 21, tzinfo=timezone.utc),
        )
        == "publish"
    )
    staged = json.loads((tmp_path / "models" / "manifest.json").read_text())
    assert staged["families"]["sol"] == "gpt-6-sol"
    assert staged["defaults"]["codex"] == {"model": "gpt-6.3-astra", "effort": "low"}


def test_reviewed_baseline_upgrades_legacy_family_during_outage(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from models import manifest as manifest_mod

    monkeypatch.setattr(
        manifest_mod,
        "snapshot_families",
        lambda: {
            "astra": "gpt-6.3-astra",
            "sol": "gpt-6.2-sol",
            "terra": "gpt-6.1-terra",
            "luna": "gpt-6-luna",
        },
    )
    previous = build_manifest(["gpt-5.6-sol", "gpt-5.6-luna"], checked_at="2026-09-25T21:00:00Z")
    merged = merge_manifest(
        previous["families"], [], checked_at="2026-09-26T21:00:00Z", trigger=PublishTrigger.MANUAL
    )
    assert merged["families"] == {
        "astra": "gpt-6.3-astra",
        "sol": "gpt-6.2-sol",
        "luna": "gpt-6-luna",
        "terra": "gpt-6.1-terra",
    }
    assert merged["defaults"] == {"codex": {"model": "gpt-6.3-astra", "effort": "medium"}}


def test_model_only_stage_preserves_installer_bytes(
    monkeypatch: pytest.MonkeyPatch, tmp_path
) -> None:
    now = datetime(2026, 9, 26, 21, tzinfo=timezone.utc)
    monkeypatch.setattr(publish, "_previous_document", lambda: None)
    monkeypatch.setattr(publish, "observed_model_ids", lambda: set())
    original = {
        f"{publish.PAGES}/{name}": (name + " contents").encode()
        for name in publish.published_paths()
    }
    monkeypatch.setattr(publish, "fetch", lambda url: original[url])
    assert publish.stage_site(tmp_path, trigger=PublishTrigger.MANUAL, now=now) == "publish"
    for url, body in original.items():
        assert (tmp_path / url.removeprefix(f"{publish.PAGES}/")).read_bytes() == body
    assert (tmp_path / "models" / "manifest.json").exists()


def test_issue_1480_model_stage_preserves_added_installer_asset(
    monkeypatch: pytest.MonkeyPatch, tmp_path
) -> None:
    from installer import site as installer_site

    monkeypatch.setattr(installer_site, "STATIC_ASSETS", {"install/site.css": b"body {}"})
    monkeypatch.setattr(publish, "_previous_document", lambda: None)
    monkeypatch.setattr(publish, "observed_model_ids", lambda: set())
    copied = []

    def fake_fetch(url: str) -> bytes:
        copied.append(url)
        return b"body {}" if url.endswith("site.css") else b"existing"

    monkeypatch.setattr(publish, "fetch", fake_fetch)
    now = datetime(2026, 9, 26, 21, tzinfo=timezone.utc)
    assert publish.stage_site(tmp_path, trigger=PublishTrigger.MANUAL, now=now) == "publish"
    assert (tmp_path / "install" / "site.css").read_bytes() == b"body {}"
    assert f"{publish.PAGES}/install/site.css" in copied


def test_issue_1480_installer_stage_preserves_published_model_document(
    monkeypatch: pytest.MonkeyPatch, tmp_path
) -> None:
    document = build_manifest(["gpt-6-sol", "gpt-6-luna"], checked_at="2026-09-26T21:00:00Z")
    original = json.dumps(document, indent=2).encode()
    monkeypatch.setattr(installer_preserve, "fetch", lambda _: original)
    assert installer_preserve.preserve(tmp_path)
    assert (tmp_path / "models" / "manifest.json").read_bytes() == original


def test_recent_manual_and_unchanged_do_not_stage(
    monkeypatch: pytest.MonkeyPatch, tmp_path
) -> None:
    from models import manifest as manifest_mod

    now = datetime(2026, 9, 26, 21, tzinfo=timezone.utc)
    policy = tmp_path / "policy.json"
    policy.write_text(
        json.dumps(
            {
                "blocked_chatgpt_backend_models": [],
                "default_codex_family": "astra",
                "default_codex_effort": "medium",
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(publish, "POLICY_PATH", policy)
    monkeypatch.setattr(
        manifest_mod,
        "snapshot_families",
        lambda: {
            "astra": "gpt-6.3-astra",
            "sol": "gpt-6.2-sol",
            "terra": "gpt-6.1-terra",
            "luna": "gpt-6-luna",
        },
    )
    previous = build_manifest(
        ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6-luna", "gpt-6.1-terra"],
        checked_at="2026-09-26T20:00:00Z",
        default_family=CodexFamily.ASTRA,
        default_effort=CodexEffort.MEDIUM,
    )
    monkeypatch.setattr(publish, "_previous_document", lambda: parse_manifest(previous))
    monkeypatch.setattr(publish, "observed_model_ids", lambda: set())
    site_dir = tmp_path / "site"
    site_dir.mkdir()
    assert publish.stage_site(site_dir, trigger=PublishTrigger.NIGHTLY, now=now) == "recent-manual"
    assert publish.stage_site(site_dir, trigger=PublishTrigger.MANUAL, now=now) == "unchanged"
    assert not list(site_dir.iterdir())


def test_openrouter_refresh_selects_latest_stable_astra_sol_terra_luna() -> None:
    ids = {
        "gpt-6-astra",
        "gpt-6.3-astra",
        "gpt-6.3-astra-preview",
        "gpt-6-sol",
        "gpt-6.2-sol",
        "gpt-6.2-sol-pro",
        "gpt-5.6-terra",
        "gpt-6.1-terra",
        "gpt-6-luna",
    }
    assert refresh_openrouter.latest_models(ids) == {
        "astra": "gpt-6.3-astra",
        "sol": "gpt-6.2-sol",
        "terra": "gpt-6.1-terra",
        "luna": "gpt-6-luna",
    }


def test_bundled_openrouter_models_are_valid() -> None:
    from models.manifest import is_valid_codex_model_id, snapshot_families

    # Invariants rather than pinned versions: automated daily refreshes advance
    # codex-models.json when OpenAI ships newer checkpoints.
    families = snapshot_families()
    for required in ("astra", "sol", "terra", "luna"):
        assert required in families, f"missing {required} in bundled snapshot"
        assert is_valid_codex_model_id(families[required])
        assert families[required].endswith(f"-{required}")


def test_refresh_server_settings_scrapes_newer_astra_and_persists_overrides(
    monkeypatch: pytest.MonkeyPatch, tmp_path
) -> None:
    settings_path = tmp_path / "server-settings.json"
    codex_models_path = tmp_path / "codex-models.json"
    policy_path = tmp_path / "selection-policy.json"

    settings_path.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "sections": {
                    "codex": {
                        "default_model": "gpt-6.3-astra",
                        "default_effort": "medium",
                        "families": {
                            "astra": "gpt-6.3-astra",
                            "sol": "gpt-6.2-sol",
                            "terra": "gpt-6.1-terra",
                            "luna": "gpt-6-luna",
                        },
                    },
                    "deepseek": {
                        "default_model": "deepseek-flash",
                        "subagent_model": "deepseek-flash[1m]",
                    },
                },
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    codex_models_path.write_text(
        json.dumps(
            {
                "source": "https://openrouter.ai/api/v1/models",
                "checked_at": "2026-12-15T00:00:00Z",
                "families": {
                    "astra": "gpt-6.3-astra",
                    "sol": "gpt-6.2-sol",
                    "terra": "gpt-6.1-terra",
                    "luna": "gpt-6-luna",
                },
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    policy_path.write_text(
        json.dumps(
            {
                "blocked_chatgpt_backend_models": [],
                "default_codex_family": "astra",
                "default_codex_effort": "medium",
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )

    monkeypatch.setattr(refresh_server_settings, "SERVER_SETTINGS_PATH", settings_path)
    monkeypatch.setattr(refresh_server_settings, "CODEX_MODELS_PATH", codex_models_path)
    monkeypatch.setattr(refresh_server_settings, "POLICY_PATH", policy_path)
    monkeypatch.setattr(
        refresh_server_settings,
        "observed_model_ids",
        lambda: {"gpt-6.4-astra", "gpt-6.2-sol", "gpt-6.1-terra", "gpt-6-luna"},
    )

    assert refresh_server_settings.main(["--default-effort", "low", "--update-policy"]) == 0

    updated_settings = json.loads(settings_path.read_text(encoding="utf-8"))
    assert updated_settings["sections"]["codex"] == {
        "default_model": "gpt-6.4-astra",
        "default_effort": "low",
        "families": {
            "astra": "gpt-6.4-astra",
            "sol": "gpt-6.2-sol",
            "terra": "gpt-6.1-terra",
            "luna": "gpt-6-luna",
        },
    }
    assert updated_settings["sections"]["deepseek"]["default_model"] == "deepseek-flash"

    updated_snapshot = json.loads(codex_models_path.read_text(encoding="utf-8"))
    assert updated_snapshot["families"]["astra"] == "gpt-6.4-astra"

    updated_policy = json.loads(policy_path.read_text(encoding="utf-8"))
    assert updated_policy["default_codex_effort"] == "low"

    # An invalid developer override must fail cleanly without mutating selection-policy.json.
    before_bad = policy_path.read_text(encoding="utf-8")
    rc = refresh_server_settings.main(["--default-model", "not-a-codex-id", "--update-policy"])
    assert rc != 0
    assert policy_path.read_text(encoding="utf-8") == before_bad


def test_model_stage_preserves_same_origin_downloads(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr(publish, "_previous_document", lambda: None)
    monkeypatch.setattr(publish, "observed_model_ids", lambda: set())
    relative = "downloads/windows/x86_64/clud-2.9.0-x86_64-pc-windows-msvc.exe"
    page = (
        f'<a href="/clud/{relative}" download="clud.exe">Download</a>'
        f'<a href="/clud/{relative}" download="clud-setup.exe">Setup</a>'
    ).encode()
    original = {f"{publish.PAGES}/{name}": b"existing" for name in publish.published_paths()}
    original[f"{publish.PAGES}/index.html"] = page
    original[f"{publish.PAGES}/{relative}"] = b"verified executable"
    monkeypatch.setattr(publish, "fetch", lambda url, **_kwargs: original[url])
    assert (
        publish.stage_site(
            tmp_path,
            trigger=PublishTrigger.MANUAL,
            now=datetime(2026, 10, 3, 21, tzinfo=timezone.utc),
        )
        == "publish"
    )
    assert (tmp_path / relative).read_bytes() == b"verified executable"


def test_binary_fetch_can_exceed_document_limit(monkeypatch) -> None:
    from io import BytesIO

    body = b"x" * (publish.MAX_RESPONSE + 1)
    monkeypatch.setattr(publish.urllib.request, "urlopen", lambda *_a, **_kw: BytesIO(body))
    with pytest.raises(ValueError, match="response too large"):
        publish.fetch("https://example.com/document")
    assert publish.fetch("https://example.com/binary", max_response=128_000_000) == body


def test_explicit_default_family_clears_pinned_policy_model_in_refresh_and_publish(
    tmp_path, monkeypatch
) -> None:
    from models import refresh_server_settings

    settings_path = tmp_path / "server-settings.json"
    codex_models_path = tmp_path / "codex-models.json"
    policy_path = tmp_path / "selection-policy.json"

    settings_path.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "sections": {
                    "codex": {
                        "default_model": "gpt-6.3-astra",
                        "default_effort": "medium",
                        "families": {
                            "astra": "gpt-6.3-astra",
                            "sol": "gpt-6.2-sol",
                            "terra": "gpt-6.1-terra",
                            "luna": "gpt-6-luna",
                        },
                    }
                },
            }
        ),
        encoding="utf-8",
    )
    policy_path.write_text(
        json.dumps(
            {
                "default_codex_family": "astra",
                "default_codex_model": "gpt-6.3-astra",
                "default_codex_effort": "medium",
                "blocked_chatgpt_backend_models": [],
            }
        ),
        encoding="utf-8",
    )
    codex_models_path.write_text(
        json.dumps(
            {
                "source": "test",
                "checked_at": "2026-12-15T00:00:00Z",
                "families": {
                    "astra": "gpt-6.3-astra",
                    "sol": "gpt-6.2-sol",
                    "terra": "gpt-6.1-terra",
                    "luna": "gpt-6-luna",
                },
            }
        ),
        encoding="utf-8",
    )
    observed = {"gpt-6.3-astra", "gpt-6.2-sol", "gpt-6.1-terra", "gpt-6-luna"}
    monkeypatch.setattr(refresh_server_settings, "SERVER_SETTINGS_PATH", settings_path)
    monkeypatch.setattr(refresh_server_settings, "CODEX_MODELS_PATH", codex_models_path)
    monkeypatch.setattr(refresh_server_settings, "POLICY_PATH", policy_path)
    monkeypatch.setattr(refresh_server_settings, "observed_model_ids", lambda: observed)

    rc = refresh_server_settings.main(
        [
            "--default-family",
            "sol",
            "--default-effort",
            "low",
            "--update-policy",
        ]
    )
    assert rc == 0
    saved_settings = json.loads(settings_path.read_text(encoding="utf-8"))
    saved_policy = json.loads(policy_path.read_text(encoding="utf-8"))
    assert saved_settings["sections"]["codex"]["default_model"] == "gpt-6.2-sol"
    assert saved_settings["sections"]["codex"]["default_effort"] == "low"
    assert saved_policy["default_codex_family"] == "sol"
    assert "default_codex_model" not in saved_policy

    # Also verify publish.stage_site honors explicit default_family over a pinned policy model.
    monkeypatch.setattr(publish, "_previous_document", lambda: None)
    monkeypatch.setattr(publish, "observed_model_ids", lambda: observed)
    monkeypatch.setattr(
        publish,
        "load_policy",
        lambda: publish.SelectionPolicy(
            blocked_chatgpt_backend_models=(),
            default_codex_family=CodexFamily.ASTRA,
            default_codex_model="gpt-6.3-astra",
            default_codex_effort=CodexEffort.MEDIUM,
        ),
    )
    original = {f"{publish.PAGES}/{name}": b"existing" for name in publish.published_paths()}
    monkeypatch.setattr(publish, "fetch", lambda url, **_kwargs: original[url])
    site_dir = tmp_path / "site"
    status = publish.stage_site(
        site_dir,
        trigger=PublishTrigger.MANUAL,
        now=datetime(2026, 12, 20, 12, tzinfo=timezone.utc),
        default_family=CodexFamily.SOL,
        default_effort=CodexEffort.LOW,
    )
    assert status == "publish"
    staged = json.loads((site_dir / "models" / "manifest.json").read_text(encoding="utf-8"))
    assert staged["defaults"]["codex"] == {"model": "gpt-6.2-sol", "effort": "low"}
