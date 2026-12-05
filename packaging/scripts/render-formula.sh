#!/usr/bin/env bash
# Render packaging/homebrew/pipishrimp.rb from a directory of release tarballs.
#
# Usage: render-formula.sh <version> <tarball-dir> <base-url> [output-file]
#   version      e.g. 0.1.0 (no "cli-v" prefix)
#   tarball-dir  directory containing pipishrimp-<version>-<target>.tar.gz
#   base-url     download prefix, e.g.
#                https://github.com/OWNER/REPO/releases/download/cli-v0.1.0
#   output-file  defaults to stdout
set -euo pipefail

if [ $# -lt 3 ]; then
  echo "usage: $0 <version> <tarball-dir> <base-url> [output-file]" >&2
  exit 2
fi

version="$1"; dir="$2"; base="${3%/}"; out="${4:-}"
here="$(cd "$(dirname "$0")" && pwd)"
template="$here/../homebrew/pipishrimp.rb"

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'
  else shasum -a 256 "$1" | awk '{print $1}'; fi
}

content="$(cat "$template")"
content="${content//@VERSION@/$version}"
# The template's own header ("do not publish as-is") must not end up in the published formula.
content="$(printf '%s\n' "$content" | sed '/^# Template:/,/^# packaging\/scripts\/render-formula\.sh/d')"

for target in aarch64-apple-darwin x86_64-apple-darwin \
              x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
  file="$dir/pipishrimp-$version-$target.tar.gz"
  [ -f "$file" ] || { echo "missing tarball: $file" >&2; exit 1; }
  key="$(echo "$target" | tr 'a-z-' 'A-Z_')"
  content="${content//@URL_${key}@/$base/$(basename "$file")}"
  content="${content//@SHA256_${key}@/$(sha256_of "$file")}"
done

if printf '%s' "$content" | grep -q '@[A-Z0-9_]*@'; then
  echo "unfilled placeholders remain" >&2; exit 1
fi

if [ -n "$out" ]; then printf '%s\n' "$content" > "$out"; else printf '%s\n' "$content"; fi
