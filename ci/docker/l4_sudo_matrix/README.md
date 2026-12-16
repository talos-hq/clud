# L4 Real-`sudo` / `sudo-rs` Container Matrix (#3307)

End-to-end containerized tests driving real `sudo` and `sudo-rs` binaries across five
Linux distributions through `clud sudo` and `lokr`'s `--session` wire protocol:

| Target | Base image | Sudo flavour |
|---|---|---|
| `debian12` | `debian:12-slim` | Classic `sudo` 1.9 |
| `fedora` | `fedora:41` | Classic `sudo` 1.9 + `pam_faillock` |
| `arch` | `archlinux:latest` | Classic `sudo` 1.9 + `pam_faillock` |
| `ubuntu2510` | `ubuntu:25.10` | `sudo-rs` (`%p` prompt expansion & `-S` behaviour) |
| `opensuse` | `opensuse/tumbleweed` | Classic `sudo` 1.9 |

## Scenarios verified in every container

1. Correct password (`Just this once`) + `%p` account expansion (`alice`).
2. Wrong-then-right password (inline retry inside a single `lokr` session window).
3. Three wrong attempts (exhausted, single window, command never executed).
4. `Defaults timestamp_timeout=0` (downgraded to `Just this once`, `-S` fallback).
5. `Defaults timestamp_type=global` (scope detection on classic `sudo`).
6. `Defaults targetpw` (`%p` expands to `root`, authenticates with root password).
7. `Defaults requiretty` (fails cleanly without hanging).
8. `pam_faillock` strike accounting (2 wrong + 1 right succeeds with no extra empty-line strike).
9. Session grant reuse, `clud sudo --status`, `clud sudo --forget`, short deadline expiry, and session-PID exit teardown.

## Running locally

```bash
python ci/docker/l4_sudo_matrix/run_matrix.py --clud-bin target/debug/clud
```
