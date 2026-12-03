#!/usr/bin/env bash
# Build the `pipishrimp` CLI and stage it as the Tauri sidecar
# (bundle.externalBin = binaries/pipishrimp -> binaries/pipishrimp-<target-triple>).
#
# Usage: tools/build-cli-sidecar.sh [target-triple]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TAURI="$ROOT/src-tauri"
TRIPLE="${1:-${TAURI_ENV_TARGET_TRIPLE:-$(rustc -vV | sed -n 's/^host: //p')}}"
EXT=""
case "$TRIPLE" in *windows*) EXT=".exe" ;; esac

cd "$TAURI"
if [ "$TRIPLE" = "$(rustc -vV | sed -n 's/^host: //p')" ]; then
  cargo build --release -p pipishrimp-cli
  SRC="target/release/pipishrimp$EXT"
else
  cargo build --release -p pipishrimp-cli --target "$TRIPLE"
  SRC="target/$TRIPLE/release/pipishrimp$EXT"
fi

mkdir -p binaries
cp "$SRC" "binaries/pipishrimp-$TRIPLE$EXT"
echo "sidecar: $TAURI/binaries/pipishrimp-$TRIPLE$EXT"
