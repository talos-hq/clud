---
type: concept
title: "Platform Boundary, Single Home Resolver & Process Execution"
description: "Enforced boundaries for platform/ cfg code, home::user_home(), running-process, and the unversioned python interpreter name"
---

# Platform Boundary, Single Home Resolver & Process Execution

## Automated Guards

- **Platform boundary (`enforce_platform_boundary` Dylint):** Host checks (`#[cfg(windows)]`, `cfg!(unix)`, `target_os`) and native crates (`libc`, `windows_sys`) are permitted only inside `src/platform/` ([`docs/architecture/platform-boundary.md`](../architecture/platform-boundary.md)).
- **Single home resolver (`ban_dirs_home_dir` + `ci/banned_home_dir.py`):** Always call `crate::home::user_home()` so Windows and POSIX agree (`DD-161`).
- **Process execution (`ci/banned_imports.py`):** Python `subprocess` and Rust `std::process` are banned; always use `running-process` for non-blocking streamed I/O.
- **Unversioned interpreter (`ci/banned_python3.py`):** Always write `python` (never the version-suffixed name) across hooks, scripts, shebangs, and docs.
- **Complexity ratchet (`RUST-018` / `PY-004`):** Keep Rust under `too_many_lines` (100) / `cognitive_complexity` (25) and Python under Ruff `C901` (10).
