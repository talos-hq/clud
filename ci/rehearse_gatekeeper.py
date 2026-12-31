"""Run the production gate on pinned reference assets on a disposable hosted Mac."""

import hashlib
import tempfile
from pathlib import Path

from ci import macos_package
from ci.public_release import public_bytes

VERSION = "2.8.86"
ASSETS = {
    macos_package.dmg_name(
        VERSION
    ): "25b28765293aab346d89ca3d785f94e67c97ed622a382313a6af4d8ffd11f821",
    macos_package.universal_name(
        VERSION
    ): "4141dbe12f4829f23650a4f42b007ca679d08e489dc5d755cbeff214b0d70d44",
}


def fetch_reference(directory: Path) -> None:
    for name, digest in ASSETS.items():
        data = public_bytes(f"https://github.com/talos-hq/clud/releases/download/{VERSION}/{name}")
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError(f"Gatekeeper reference digest mismatch for {name}")
        (directory / name).write_bytes(data)


def main() -> None:
    with tempfile.TemporaryDirectory(prefix="gatekeeper-reference-") as scratch:
        directory = Path(scratch)
        fetch_reference(directory)
        candidate = directory / macos_package.universal_name(VERSION)
        candidate.chmod(0o755)
        macos_package.check_before_stapling(candidate)
        # Reproduce the known-ticket state on the packaging Mac. A second
        # offline check must still have an independent negative control.
        macos_package.require_online_control(candidate)
        macos_package.gate(directory, VERSION)


if __name__ == "__main__":
    main()
