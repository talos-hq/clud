#!/usr/bin/env bash
# Only invoked on disposable hosted Macs. The production gate temporarily
# blocks the ticket service and installs the verified helper in a scratch home.
set -euo pipefail
assets="${RUNNER_TEMP:?}/gatekeeper-reference"
mkdir -p "$assets"
(
  cd "$assets"
  for file in clud-2.8.86-macos.dmg clud-2.8.86-universal-apple-darwin; do
    curl --fail --silent --show-error --location --retry 2 --max-time 120 \
      --proto '=https' "https://github.com/talos-hq/clud/releases/download/2.8.86/$file" -o "$file"
  done
  shasum -a 256 -c - <<'SUMS'
25b28765293aab346d89ca3d785f94e67c97ed622a382313a6af4d8ffd11f821  clud-2.8.86-macos.dmg
4141dbe12f4829f23650a4f42b007ca679d08e489dc5d755cbeff214b0d70d44  clud-2.8.86-universal-apple-darwin
SUMS
)
"$VENV_PY" -m ci.macos_package gate --dir "$assets" --version 2.8.86
