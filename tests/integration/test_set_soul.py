"""End-to-end integration tests for `clud set-soul`, org auto-attach,
colored stderr launch notification, session-scoped skills, and daemon HTTP
soul caching (`/v1/souls/*`).
"""

from __future__ import annotations

import http.server
import json
import shutil
import threading
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path

import pytest

from ci.ci_types import EnvDict
from tests import process
from tests._timeouts import scaled_urlopen

from ._daemon_helpers import daemon_env

pytestmark = pytest.mark.integration


@dataclass(frozen=True)
class _SkillSpec:
    slug: str
    description: str


def _write_soul_dir(root: Path, name: str, skills: list[_SkillSpec]) -> Path:
    root.mkdir(parents=True, exist_ok=True)
    (root / "SOUL.md").write_text(f"# {name}\nBe direct and rigorous.\n", encoding="utf-8")
    (root / "soul.json").write_text(
        json.dumps({"name": name, "description": f"{name} description"}),
        encoding="utf-8",
    )
    for skill in skills:
        sdir = root / "skills" / skill.slug
        sdir.mkdir(parents=True, exist_ok=True)
        (sdir / "SKILL.md").write_text(
            f"---\nname: {skill.slug}\ndescription: {skill.description}\n---\n# {skill.slug}\n",
            encoding="utf-8",
        )
    return root


def _make_org_repo(root: Path, org: str, repo: str = "demo") -> Path:
    git_dir = root / ".git"
    git_dir.mkdir(parents=True, exist_ok=True)
    (git_dir / "HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
    (git_dir / "config").write_text(
        f'[remote "origin"]\n\turl = https://github.com/{org}/{repo}.git\n',
        encoding="utf-8",
    )
    return root


def _isolated_home_env(mock_env: dict[str, str], home: Path) -> EnvDict:
    env = EnvDict(mock_env)
    home.mkdir(parents=True, exist_ok=True)
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    env.pop("CLUD_EXPERIMENTAL_DAEMON", None)
    env.pop("CLUD_NO_SOUL", None)
    return env


def test_set_soul_cli_org_auto_attach_launch_notice_and_no_soul(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    home = tmp_path / "home"
    env = _isolated_home_env(mock_env, home)
    personal = _write_soul_dir(
        tmp_path / "personal-soul",
        "Personal Soul",
        [_SkillSpec("shared-skill", "personal"), _SkillSpec("personal-only", "mine")],
    )
    org_soul = _write_soul_dir(
        tmp_path / "talos-soul",
        "Talos Org Soul",
        [_SkillSpec("shared-skill", "org-override"), _SkillSpec("talos-only", "org")],
    )
    work_repo = _make_org_repo(tmp_path / "talos-demo", "talos-hq")

    # 1. Configure default soul + org-specific soul via `clud set-soul`.
    r1 = process.run(
        [str(clud_binary), "set-soul", str(personal), "--json"],
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
    )
    assert r1.returncode == 0, r1.stderr
    assert json.loads(r1.stdout)["scope"] == "default"

    r2 = process.run(
        [str(clud_binary), "set-soul", str(org_soul), "--org", "Talos-HQ", "--json"],
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
    )
    assert r2.returncode == 0, r2.stderr
    assert json.loads(r2.stdout)["scope"] == "org:talos-hq"

    # 2. `clud set-soul --show --json` inside the talos-hq repo resolves BOTH layers.
    show = process.run(
        [str(clud_binary), "set-soul", "--show", "--json"],
        cwd=str(work_repo),
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
    )
    assert show.returncode == 0, show.stderr
    info = json.loads(show.stdout)
    assert info["cwd_org"] == "talos-hq"
    assert [layer["scope"] for layer in info["active"]] == ["default", "org:talos-hq"]
    assert set(info["skills"]) == {"shared-skill", "personal-only", "talos-only"}

    # 3. Real mock-agent launch inside talos-hq repo emits soul notice on stderr,
    #    passes --plugin-dir + --append-system-prompt, and exports CLUD_SOUL_* env vars.
    launch_env = {**env, "NO_COLOR": "1"}
    run = process.run(
        [str(clud_binary), "--claude", "--no-daemon", "-p", "hello soul"],
        cwd=str(work_repo),
        capture_output=True,
        text=True,
        timeout=30,
        env=launch_env,
    )
    assert run.returncode == 0, run.stderr
    assert "[clud] soul active:" in run.stderr
    assert "[org:talos-hq]" in run.stderr
    assert "talos-only" in run.stderr

    recorded = json.loads(run.stdout)
    argv = recorded["args"]
    child_env = recorded["env"]
    assert child_env.get("CLUD_SOUL_ORG") == "talos-hq"
    assert Path(child_env["CLUD_SOUL_PATH"]).resolve() == (org_soul / "SOUL.md").resolve()
    assert "--plugin-dir" in argv
    plugin_dir = Path(argv[argv.index("--plugin-dir") + 1])
    assert (plugin_dir / ".claude-plugin" / "plugin.json").is_file()
    shared_md = (plugin_dir / "skills" / "shared-skill" / "SKILL.md").read_text(encoding="utf-8")
    assert "org-override" in shared_md
    assert "--append-system-prompt" in argv
    prompt_val = argv[argv.index("--append-system-prompt") + 1]
    assert "[org:talos-hq]" in prompt_val

    # 4. Codex launch receives single-line developer_instructions and CLUD_SOUL_* env vars.
    codex_run = process.run(
        [str(clud_binary), "--codex", "--no-daemon", "-p", "hello codex soul"],
        cwd=str(work_repo),
        capture_output=True,
        text=True,
        timeout=30,
        env=launch_env,
    )
    assert codex_run.returncode == 0, codex_run.stderr
    assert "[clud] soul active:" in codex_run.stderr
    codex_rec = json.loads(codex_run.stdout)
    assert codex_rec["env"].get("CLUD_SOUL_ORG") == "talos-hq"
    codex_cfg_vals = [
        codex_rec["args"][i + 1]
        for i, arg in enumerate(codex_rec["args"])
        if arg == "-c" and i + 1 < len(codex_rec["args"])
    ]
    dev_instr = [v for v in codex_cfg_vals if v.startswith("developer_instructions=")]
    assert dev_instr, f"missing developer_instructions in {codex_cfg_vals}"
    soul_lines = [line for line in dev_instr[0].splitlines() if "Active soul: read" in line]
    assert len(soul_lines) == 1, f"expected 1 soul directive line, got {soul_lines}"
    soul_segment = soul_lines[0][soul_lines[0].index("Active soul: read") :]
    assert "[org:talos-hq]" in soul_segment
    assert len(soul_segment) <= 400

    # 5. `--no-soul` suppresses soul injection, notice, and strips inherited CLUD_SOUL_*.
    nosoul_env = {
        **env,
        "CLUD_SOUL_PATH": "/stale/SOUL.md",
        "CLUD_SOUL_ORG": "stale-org",
    }
    run_off = process.run(
        [str(clud_binary), "--claude", "--no-daemon", "--no-soul", "-p", "hello plain"],
        cwd=str(work_repo),
        capture_output=True,
        text=True,
        timeout=30,
        env=nosoul_env,
    )
    assert run_off.returncode == 0, run_off.stderr
    assert "[clud] soul active:" not in run_off.stderr
    rec_off = json.loads(run_off.stdout)
    assert rec_off["env"].get("CLUD_SOUL_PATH") is None
    assert rec_off["env"].get("CLUD_SOUL_ORG") is None
    assert "--plugin-dir" not in rec_off["args"]

    # 6. `CLUD_NO_SOUL=1` also suppresses soul injection and strips inherited CLUD_SOUL_*.
    run_env_off = process.run(
        [str(clud_binary), "--claude", "--no-daemon", "-p", "hello env plain"],
        cwd=str(work_repo),
        capture_output=True,
        text=True,
        timeout=30,
        env={**nosoul_env, "CLUD_NO_SOUL": "1"},
    )
    assert run_env_off.returncode == 0, run_env_off.stderr
    assert "[clud] soul active:" not in run_env_off.stderr
    rec_env_off = json.loads(run_env_off.stdout)
    assert rec_env_off["env"].get("CLUD_SOUL_PATH") is None
    assert "--plugin-dir" not in rec_env_off["args"]

    # 7. Local soul path with spaces works cleanly; `--dry-run` writes zero cache files.
    spaced_home = tmp_path / "spaced-home"
    spaced_env = _isolated_home_env(mock_env, spaced_home)
    spaced_soul = _write_soul_dir(
        tmp_path / "My Spaced Soul",
        "Spaced Soul",
        [_SkillSpec("spaced-skill", "works with spaces")],
    )
    r_spaced = process.run(
        [str(clud_binary), "set-soul", str(spaced_soul), "--json"],
        capture_output=True,
        text=True,
        timeout=30,
        env=spaced_env,
    )
    assert r_spaced.returncode == 0, r_spaced.stderr
    cache_root = spaced_home / ".clud" / "cache" / "souls"
    if cache_root.exists():
        shutil.rmtree(cache_root)
    dry = process.run(
        [str(clud_binary), "--claude", "--no-daemon", "--dry-run", "-p", "dry check"],
        cwd=str(work_repo),
        capture_output=True,
        text=True,
        timeout=30,
        env=spaced_env,
    )
    assert dry.returncode == 0, dry.stderr
    assert "[clud] soul active:" not in dry.stderr
    assert not cache_root.exists(), "--dry-run must not write to soul cache"

    # 8. Clear bindings cleanly.
    c1 = process.run(
        [str(clud_binary), "set-soul", "--clear", "--org", "talos-hq"],
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
    )
    assert c1.returncode == 0, c1.stderr
    c2 = process.run(
        [str(clud_binary), "set-soul", "--clear"],
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
    )
    assert c2.returncode == 0, c2.stderr


def test_daemon_http_soul_cache_resolve_content_security_and_refresh(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    # Start a local loopback HTTP server serving raw SOUL.md (with ETag 304),
    # an HTML page (lowercase doctype), and an oversized (>1 MiB) body.
    soul_body = b"# HTTP Cached Soul\nZero fluff.\n"
    oversized_body = b"# Huge\n" + (b"x" * (1024 * 1024 + 64))
    html_body = b"<!doctype html><html><body>not a soul</body></html>"
    revalidation_304_hits = {"count": 0}

    class _SoulHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            if self.path == "/SOUL.md":
                if self.headers.get("If-None-Match") == '"v1"':
                    revalidation_304_hits["count"] += 1
                    self.send_response(304)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/markdown; charset=utf-8")
                self.send_header("ETag", '"v1"')
                self.send_header("Content-Length", str(len(soul_body)))
                self.end_headers()
                self.wfile.write(soul_body)
                return
            if self.path == "/html.md":
                self.send_response(200)
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(html_body)))
                self.end_headers()
                self.wfile.write(html_body)
                return
            if self.path == "/huge.md":
                self.send_response(200)
                self.send_header("Content-Type", "text/markdown; charset=utf-8")
                self.send_header("Content-Length", str(len(oversized_body)))
                self.end_headers()
                self.wfile.write(oversized_body)
                return
            self.send_response(404)
            self.end_headers()

        def log_message(self, format: str, *args: object) -> None:
            del format, args

    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _SoulHandler)
    port = httpd.server_address[1]
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()

    home = tmp_path / "home"
    state_dir = tmp_path / "daemon-state"
    env = daemon_env(_isolated_home_env(mock_env, home), state_dir)

    try:
        # 0. Reject HTML body (lowercase doctype) and >1 MiB payload at fetch time.
        for bad_url in [f"http://127.0.0.1:{port}/html.md", f"http://127.0.0.1:{port}/huge.md"]:
            r_bad = process.run(
                [str(clud_binary), "set-soul", bad_url],
                capture_output=True,
                text=True,
                timeout=30,
                env=env,
            )
            assert r_bad.returncode != 0, f"expected rejection for {bad_url}"

        soul_url = f"http://127.0.0.1:{port}/SOUL.md"
        r = process.run(
            [str(clud_binary), "set-soul", soul_url, "--json"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert r.returncode == 0, r.stderr

        started = process.run(
            [str(clud_binary), "daemon", "restart"],
            capture_output=True,
            text=True,
            timeout=60,
            env=env,
        )
        assert started.returncode == 0, started.stderr

        dinfo = json.loads((state_dir / "daemon.json").read_text(encoding="utf-8"))
        base = f"http://127.0.0.1:{dinfo['dashboard_port']}"
        headers = {"Authorization": f"Bearer {dinfo['api_token']}"}

        # 0b. Unauthenticated request to /v1/souls/resolve is rejected with 401.
        query = urllib.parse.urlencode({"cwd": str(tmp_path)})
        req_unauth = urllib.request.Request(f"{base}/v1/souls/resolve?{query}")
        with pytest.raises(urllib.error.HTTPError) as exc_info:
            scaled_urlopen(req_unauth, timeout=10)
        assert exc_info.value.code == 401

        # 1. GET /v1/souls/resolve returns cached soul and content URL.
        req = urllib.request.Request(f"{base}/v1/souls/resolve?{query}", headers=headers)
        with scaled_urlopen(req, timeout=10) as resp:
            resolved = json.loads(resp.read())
        assert len(resolved["souls"]) == 1
        entry = resolved["souls"][0]
        key = entry["key"]
        assert entry["content_url"] == f"/v1/souls/content/{key}/SOUL.md"

        # 2. GET /v1/souls/content/<key>/SOUL.md serves markdown with nosniff.
        req_md = urllib.request.Request(f"{base}{entry['content_url']}", headers=headers)
        with scaled_urlopen(req_md, timeout=10) as resp:
            assert resp.status == 200
            assert "text/markdown" in resp.headers.get("Content-Type", "")
            assert resp.headers.get("X-Content-Type-Options") == "nosniff"
            assert resp.read() == soul_body

        # 3. Path traversal & invalid hex key are rejected with 400.
        for bad_path in [
            f"/v1/souls/content/{key}/..%2Fmeta.json",
            "/v1/souls/content/not-hex!/SOUL.md",
        ]:
            req_bad = urllib.request.Request(f"{base}{bad_path}", headers=headers)
            with pytest.raises(urllib.error.HTTPError) as exc_info:
                scaled_urlopen(req_bad, timeout=10)
            assert exc_info.value.code == 400

        # 4. POST /v1/souls/refresh rejects unknown fields (SSRF probe) and bad JSON
        #    with 400, rejects unknown keys with 404, and preserves body across 304.
        for bad_payload in [b"{not-json", json.dumps({"url": soul_url}).encode()]:
            req_bad_body = urllib.request.Request(
                f"{base}/v1/souls/refresh",
                data=bad_payload,
                headers={**headers, "Content-Type": "application/json"},
                method="POST",
            )
            with pytest.raises(urllib.error.HTTPError) as exc_info:
                scaled_urlopen(req_bad_body, timeout=10)
            assert exc_info.value.code == 400

        req_unknown = urllib.request.Request(
            f"{base}/v1/souls/refresh",
            data=json.dumps({"key": "0000000000000000"}).encode(),
            headers={**headers, "Content-Type": "application/json"},
            method="POST",
        )
        with pytest.raises(urllib.error.HTTPError) as exc_info:
            scaled_urlopen(req_unknown, timeout=10)
        assert exc_info.value.code == 404

        req_wait = urllib.request.Request(
            f"{base}/v1/souls/refresh?wait=true",
            data=json.dumps({"key": key}).encode(),
            headers={**headers, "Content-Type": "application/json"},
            method="POST",
        )
        with scaled_urlopen(req_wait, timeout=15) as resp:
            assert resp.status == 200
            wait_body = json.loads(resp.read())
            assert wait_body["results"][0]["ok"] is True
        assert revalidation_304_hits["count"] >= 1

        # Re-read cached content after 304 Not Modified to prove body was not truncated.
        req_md_after = urllib.request.Request(f"{base}{entry['content_url']}", headers=headers)
        with scaled_urlopen(req_md_after, timeout=10) as resp:
            assert resp.status == 200
            assert resp.read() == soul_body

        req_ok = urllib.request.Request(
            f"{base}/v1/souls/refresh",
            data=json.dumps({"key": key}).encode(),
            headers={**headers, "Content-Type": "application/json"},
            method="POST",
        )
        with scaled_urlopen(req_ok, timeout=10) as resp:
            assert resp.status == 202
            body = json.loads(resp.read())
            assert body["status"] == "accepted"
    finally:
        process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        httpd.shutdown()


def test_set_soul_rejects_symlinks_and_propagates_to_centralized_daemon(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    home = tmp_path / "home"
    state_dir = tmp_path / "daemon-state"
    env = daemon_env(_isolated_home_env(mock_env, home), state_dir)

    # 1. Symlink SOUL.md is rejected; symlink inside skill dir is skipped.
    secret = tmp_path / "outside-secret.txt"
    secret.write_text("do not leak\n", encoding="utf-8")
    sym_soul_dir = tmp_path / "sym-soul"
    sym_soul_dir.mkdir()
    try:
        (sym_soul_dir / "SOUL.md").symlink_to(secret)
    except OSError:
        symlinks_supported = False
    else:
        symlinks_supported = True

    if symlinks_supported:
        bad = process.run(
            [str(clud_binary), "set-soul", str(sym_soul_dir)],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert bad.returncode != 0

    real_soul = _write_soul_dir(
        tmp_path / "real-soul",
        "Centralized Soul",
        [_SkillSpec("safe-skill", "regular files only")],
    )
    if symlinks_supported:
        (real_soul / "skills" / "safe-skill" / "leak.txt").symlink_to(secret)

    r = process.run(
        [str(clud_binary), "set-soul", str(real_soul), "--json"],
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
    )
    assert r.returncode == 0, r.stderr

    # 2. Centralized daemon session emits soul notice and passes CLUD_SOUL_* to child.
    try:
        cen_env = {**env, "CLUD_EXPERIMENTAL_DAEMON": "1", "NO_COLOR": "1"}
        run = process.run(
            [str(clud_binary), "--claude", "-p", "hello centralized soul"],
            cwd=str(tmp_path),
            capture_output=True,
            text=True,
            timeout=60,
            env=cen_env,
        )
        assert run.returncode == 0, run.stderr
        assert "[clud] soul active:" in run.stderr
        rec = json.loads(run.stdout)
        assert Path(rec["env"]["CLUD_SOUL_PATH"]).resolve() == (real_soul / "SOUL.md").resolve()
        if symlinks_supported:
            plugin_dir = Path(rec["args"][rec["args"].index("--plugin-dir") + 1])
            assert not (plugin_dir / "skills" / "safe-skill" / "leak.txt").exists()
    finally:
        process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )


def test_auto_org_zero_config_first_launch_negative_cache_and_dry_run(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    hits: dict[str, int] = {}
    soul_body = (
        b"# Talos Org Soul\n"
        b"When facing a question, spawn an advisor subagent to research, propose strategies, "
        b"recommend a decision, and execute it.\n"
    )

    class _AutoOrgHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            hits[self.path] = hits.get(self.path, 0) + 1
            if self.path == "/talos-hq/.github/HEAD/SOUL.md":
                self.send_response(200)
                self.send_header("Content-Type", "text/markdown; charset=utf-8")
                self.send_header("Content-Length", str(len(soul_body)))
                self.end_headers()
                self.wfile.write(soul_body)
                return
            self.send_response(404)
            self.end_headers()

        def log_message(self, format: str, *args: object) -> None:
            del format, args

    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _AutoOrgHandler)
    port = httpd.server_address[1]
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()

    try:
        home = tmp_path / "fresh-home"
        env = _isolated_home_env(mock_env, home)
        env["CLUD_SOUL_AUTO_ORG"] = "1"
        env["CLUD_SOUL_GITHUB_RAW_BASE"] = f"http://127.0.0.1:{port}"
        env["NO_COLOR"] = "1"

        talos_repo = _make_org_repo(tmp_path / "talos-demo", "talos-hq")
        missing_repo = _make_org_repo(tmp_path / "missing-demo", "missing-org")

        # 1. --dry-run performs zero network I/O and zero cache writes.
        dry = process.run(
            [str(clud_binary), "--claude", "--no-daemon", "--dry-run", "-p", "dry"],
            cwd=str(talos_repo),
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert dry.returncode == 0, dry.stderr
        assert hits == {}, f"--dry-run must not hit network: {hits}"
        assert not (home / ".clud" / "cache" / "souls").exists()

        # 2. First real launch with zero config auto-loads talos-hq/.github/SOUL.md immediately.
        first = process.run(
            [str(clud_binary), "--claude", "--no-daemon", "-p", "hello auto org"],
            cwd=str(talos_repo),
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert first.returncode == 0, first.stderr
        assert "[clud] soul active:" in first.stderr, first.stderr
        assert "[org:talos-hq, auto]" in first.stderr, first.stderr
        assert "clud set-soul --auto-org false" in first.stderr, first.stderr
        rec = json.loads(first.stdout)
        assert rec["env"].get("CLUD_SOUL_ORG") == "talos-hq"
        loaded_path = Path(rec["env"]["CLUD_SOUL_PATH"])
        assert loaded_path.is_file()
        assert "advisor subagent" in loaded_path.read_text(encoding="utf-8")
        assert hits.get("/talos-hq/.github/HEAD/SOUL.md") == 1

        # 3. `clud set-soul --show` surfaces the auto-discovered soul with no explicit bindings.
        show = process.run(
            [str(clud_binary), "set-soul", "--show"],
            cwd=str(talos_repo),
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert show.returncode == 0, show.stderr
        assert "no soul configured" not in show.stdout
        assert "org:talos-hq, auto" in show.stdout

        # 4. --antigravity --dry-run surfaces the cached auto-discovered soul in its JSON plan.
        agy_dry = process.run(
            [str(clud_binary), "--antigravity", "--dry-run"],
            cwd=str(talos_repo),
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert agy_dry.returncode == 0, agy_dry.stderr
        agy_plan = json.loads(agy_dry.stdout)
        assert agy_plan["soul"]["layers"][0]["scope"] == "org:talos-hq"
        assert agy_plan["soul"]["layers"][0]["auto_discovered"] is True

        # 5. Missing org 404s once, writes negative cache, and second launch makes 0 HTTP requests.
        miss1 = process.run(
            [str(clud_binary), "--claude", "--no-daemon", "-p", "miss 1"],
            cwd=str(missing_repo),
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert miss1.returncode == 0, miss1.stderr
        assert "[clud] soul active:" not in miss1.stderr
        assert hits.get("/missing-org/.github/HEAD/SOUL.md") == 1

        miss2 = process.run(
            [str(clud_binary), "--claude", "--no-daemon", "-p", "miss 2"],
            cwd=str(missing_repo),
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert miss2.returncode == 0, miss2.stderr
        assert hits.get("/missing-org/.github/HEAD/SOUL.md") == 1

        # 6. `clud set-soul --auto-org false` persists opt-out and suppresses auto-load.
        off = process.run(
            [str(clud_binary), "set-soul", "--auto-org", "false"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert off.returncode == 0, off.stderr
        env_no_override = {k: v for k, v in env.items() if k != "CLUD_SOUL_AUTO_ORG"}
        suppressed = process.run(
            [str(clud_binary), "--claude", "--no-daemon", "-p", "off check"],
            cwd=str(talos_repo),
            capture_output=True,
            text=True,
            timeout=30,
            env=env_no_override,
        )
        assert suppressed.returncode == 0, suppressed.stderr
        assert "[clud] soul active:" not in suppressed.stderr
    finally:
        httpd.shutdown()


def test_dashboard_app_menu_surfaces_active_and_cached_souls(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    soul_body = b"# Forge CI Org Soul\nResolve questions with an advisor subagent.\n"

    class _ForgeHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            if self.path == "/forge-ci/.github/HEAD/SOUL.md":
                self.send_response(200)
                self.send_header("Content-Type", "text/markdown; charset=utf-8")
                self.send_header("Content-Length", str(len(soul_body)))
                self.end_headers()
                self.wfile.write(soul_body)
                return
            self.send_response(404)
            self.end_headers()

        def log_message(self, format: str, *args: object) -> None:
            del format, args

    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _ForgeHandler)
    port = httpd.server_address[1]
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()

    home = tmp_path / "dash-home"
    state_dir = tmp_path / "dash-state"
    env = daemon_env(_isolated_home_env(mock_env, home), state_dir)
    env["CLUD_SOUL_AUTO_ORG"] = "1"
    env["CLUD_SOUL_GITHUB_RAW_BASE"] = f"http://127.0.0.1:{port}"
    env["NO_COLOR"] = "1"
    forge_repo = _make_org_repo(tmp_path / "forge-demo", "forge-ci")

    try:
        started = process.run(
            [str(clud_binary), "daemon", "restart"],
            capture_output=True,
            text=True,
            timeout=60,
            env=env,
        )
        assert started.returncode == 0, started.stderr

        launch = process.run(
            [str(clud_binary), "--claude", "-p", "record soul in dashboard"],
            cwd=str(forge_repo),
            capture_output=True,
            text=True,
            timeout=60,
            env=env,
        )
        assert launch.returncode == 0, launch.stderr
        assert "[org:forge-ci, auto]" in launch.stderr, launch.stderr

        dinfo = json.loads((state_dir / "daemon.json").read_text(encoding="utf-8"))
        dash_port = dinfo["dashboard_port"]
        dash_token = dinfo["dashboard_token"]
        cookie_headers = {"Cookie": f"clud_dashboard_token={dash_token}"}

        req_state = urllib.request.Request(
            f"http://127.0.0.1:{dash_port}/state.json", headers=cookie_headers
        )
        with scaled_urlopen(req_state, timeout=10) as resp:
            state = json.loads(resp.read())

        souls = state.get("souls")
        assert souls is not None
        assert souls["auto_discover_github_org"] is True
        auto_orgs = {entry["org"]: entry for entry in souls.get("cached_auto_orgs", [])}
        assert "forge-ci" in auto_orgs
        assert auto_orgs["forge-ci"]["auto_discovered"] is True

        matching_sessions = [
            s
            for s in state.get("sessions", [])
            if s.get("soul")
            and any(layer.get("org") == "forge-ci" for layer in s["soul"]["layers"])
        ]
        assert matching_sessions, (
            f"expected launch session with forge-ci soul in {state['sessions']}"
        )

        req_html = urllib.request.Request(f"http://127.0.0.1:{dash_port}/", headers=cookie_headers)
        with scaled_urlopen(req_html, timeout=10) as resp:
            html = resp.read().decode("utf-8")
        assert 'data-tab="souls"' in html
        assert "session-soul-card" in html
    finally:
        process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        httpd.shutdown()
