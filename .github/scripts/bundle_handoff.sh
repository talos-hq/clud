#!/usr/bin/env bash
# Hand the packed test bundle in bundle-archive/ to the Forge artifact cache.
# Needs VENV_PY, TARGET and the run's GitHub variables; used by _build-target.yml.
set -euo pipefail

path_args=()
for f in bundle-archive/*; do
  [ -e "$f" ] || continue
  path_args+=(--path "$(basename "$f")")
done
if [ "${#path_args[@]}" -eq 0 ]; then
  echo "::error::No bundle archive files found in bundle-archive/"
  exit 1
fi
key="clud/${GITHUB_RUN_ID}/${GITHUB_RUN_ATTEMPT}/bundle-${TARGET}.tar"
"$VENV_PY" .github/scripts/forge_artifact_transfer.py handoff \
  --oidc \
  --cache-url https://artifacts.forge-ci.com \
  --key "$key" \
  --base-dir bundle-archive \
  "${path_args[@]}" \
  --compress auto \
  --ttl-secs 21600 \
  --fallback-direct
