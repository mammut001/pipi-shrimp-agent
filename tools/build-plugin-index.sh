#!/bin/sh
# Rebuild the packages and index.json of a pipishrimp plugin registry from its plugin sources.
#
#   tools/build-plugin-index.sh [registry-dir]        (default: packaging/plugin-registry)
#
# Layout of a registry directory (this is also the layout of the future pipishrimp-plugins repo):
#   plugins/<name>/plugin.toml ...   plugin sources, one directory per plugin
#   packages/<name>-<version>.tar.gz built by `pipishrimp plugin pack` (deterministic, committed)
#   index.json                       the registry index (schema 1), rebuilt by this script
#
# Needs a pipishrimp binary: set PIPISHRIMP_BIN=/path/to/pipishrimp (default: `pipishrimp` on PATH).
# A version that was already published must keep its bytes: if repacking a plugin gives different
# contents for an existing packages/<name>-<version>.tar.gz the script stops; bump the version in
# plugin.toml instead. `suggest` hints in index.json are edited by hand and survive rebuilds.
#
# Signatures: if packages/<name>-<version>.tar.gz.minisig exists (made by the maintainer with
# `minisign -S -m packages/<name>-<version>.tar.gz`, outside this script; no key is ever handled
# here) it is embedded in the index entry as `signature`. Signing therefore happens after the
# first run of this script has written the archive, followed by a second run. If the archive
# bytes change, the old signature no longer matches and is refused when its key is trusted.
# POSIX sh (also runs under dash).
set -eu

REG=${1:-packaging/plugin-registry}
BIN=${PIPISHRIMP_BIN:-pipishrimp}

if [ ! -d "$REG/plugins" ]; then
    echo "error: $REG/plugins does not exist" >&2
    exit 2
fi
mkdir -p "$REG/packages"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT INT TERM

found=0
for dir in "$REG"/plugins/*/; do
    [ -f "${dir}plugin.toml" ] || continue
    found=1
    rm -rf "$TMP/out"
    "$BIN" plugin pack "$dir" --out "$TMP/out" --base-url packages >"$TMP/log" 2>&1 || {
        cat "$TMP/log" >&2
        exit 1
    }
    for built in "$TMP"/out/*.tar.gz; do
        name=$(basename "$built")
        if [ -f "$REG/packages/$name" ] && ! cmp -s "$built" "$REG/packages/$name"; then
            echo "error: $name is already published with different contents; bump the version in ${dir}plugin.toml" >&2
            exit 1
        fi
    done
    set --
    for built in "$TMP"/out/*.tar.gz; do
        sig="$REG/packages/$(basename "$built").minisig"
        if [ -f "$sig" ]; then
            set -- --signature "$sig"
        fi
    done
    "$BIN" plugin pack "$dir" --out "$REG/packages" --base-url packages --index "$REG/index.json" "$@" >"$TMP/log" 2>&1 || {
        cat "$TMP/log" >&2
        exit 1
    }
    sed -n '1,2p' "$TMP/log"
done

if [ "$found" -eq 0 ]; then
    echo "error: no plugin directories (with plugin.toml) under $REG/plugins" >&2
    exit 2
fi
echo "index: $REG/index.json"
