#!/usr/bin/env bash
# Local development helper (macOS): build the pipishrimp CLI, sign it with a stable identity and
# link it into ~/.cargo/bin.
#
# Why sign: cargo produces an ad-hoc signature whose identifier changes on every build, so macOS
# treats each rebuild as a new program and asks again for permission to read the saved API key
# from the keychain. Signing with a certificate and a fixed identifier keeps one stable identity,
# so "Always Allow" only has to be clicked once.
#
# Usage: tools/dev-install-cli.sh [--no-link]
#   PIPISHRIMP_SIGN_IDENTITY  codesign identity (name or hash). Default: the first
#                             "Apple Development" identity found in the keychain.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
bin="$root/src-tauri/target/cli-release/pipishrimp"
identifier="com.pipishrimp.cli"

# Local dev builds use thin LTO (rebuilds in seconds, ~2 MB bigger). CI/release builds keep the
# profile default (fat LTO). Override with PIPISHRIMP_LTO=fat|thin|off.
export CARGO_PROFILE_CLI_RELEASE_LTO="${PIPISHRIMP_LTO:-thin}"

(cd "$root/src-tauri" && cargo build --profile cli-release -p pipishrimp-cli)

if [ "$(uname)" = "Darwin" ]; then
  identity="${PIPISHRIMP_SIGN_IDENTITY:-}"
  if [ -z "$identity" ]; then
    identity="$(security find-identity -v -p codesigning | sed -n 's/.*"\(Apple Development:[^"]*\)".*/\1/p' | head -1)"
  fi
  if [ -n "$identity" ]; then
    codesign --force --sign "$identity" --identifier "$identifier" "$bin"
    echo "signed $bin as $identifier with: $identity"
  else
    echo "warning: no code signing identity found; the keychain prompt will reappear after each rebuild" >&2
  fi
fi

if [ "${1:-}" != "--no-link" ]; then
  mkdir -p "$HOME/.cargo/bin"
  ln -sf "$bin" "$HOME/.cargo/bin/pipishrimp"
  echo "linked ~/.cargo/bin/pipishrimp -> $bin"
fi
"$bin" --version
