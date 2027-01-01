"""The JSON payload `git/clud-git-diff.py` hands to its webview."""

from __future__ import annotations

import importlib.util
import sys
import types
from pathlib import Path

SCRIPT = (
    Path(__file__).resolve().parents[1]
    / "crates"
    / "clud-bin"
    / "assets"
    / "tools"
    / "git"
    / "clud-git-diff.py"
)

DIFF = """diff --git a/x.txt b/x.txt
--- a/x.txt
+++ b/x.txt
@@ -3,3 +3,4 @@
 same
-old
+new
+extra
"""


def test_rows_keep_their_wire_kinds_and_key_order(monkeypatch) -> None:
    # The GUI dependency is not installed for unit tests.
    monkeypatch.setitem(sys.modules, "webview", types.ModuleType("webview"))
    name = "clud_test_git_diff"
    spec = importlib.util.spec_from_file_location(name, SCRIPT)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    monkeypatch.setitem(sys.modules, name, module)
    spec.loader.exec_module(module)

    (parsed,) = module.parse_diff(DIFF)
    payload = module.file_to_payload(parsed)
    assert payload == {
        "path": "x.txt",
        "sections": [
            {
                "header": "@@ -3 +3 @@",
                "left": [
                    {"ln": 3, "kind": "ctx", "text": "same"},
                    {"ln": 4, "kind": "del", "text": "old"},
                    {"ln": None, "kind": "blank", "text": ""},
                ],
                "right": [
                    {"ln": 3, "kind": "ctx", "text": "same"},
                    {"ln": 4, "kind": "add", "text": "new"},
                    {"ln": 5, "kind": "add", "text": "extra"},
                ],
            }
        ],
    }
    assert list(payload["sections"][0]["left"][0]) == ["ln", "kind", "text"]
