#!/usr/bin/env bash
# Regenerates src/services/core/__tests__/fixtures/orchestrator-wire.jsonl: the JSON events the REAL
# Rust core emits for an orchestrated `pipishrimp run --json` against a tiny fake OpenAI-style server
# (main agent spawns 3 workers; one runs a tool, one fails with HTTP 400). Dummy key, temp dirs, no
# keychain, no network. Usage: tools/gen-orchestrator-wire.sh [path/to/pipishrimp]
# (default: builds the debug CLI into a temp target dir and deletes it afterwards).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/src/services/core/__tests__/fixtures/orchestrator-wire.jsonl"
TMP="$(mktemp -d)"
trap 'kill ${SRV:-0} 2>/dev/null || true; rm -rf "$TMP"' EXIT
BIN="${1:-}"
if [ -z "$BIN" ]; then
  (cd "$ROOT/src-tauri" && CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$TMP/target" cargo build -p pipishrimp-cli)
  BIN="$TMP/target/debug/pipishrimp"
fi
python3 -I "$ROOT/tools/orchestrator-fake-server.py" > "$TMP/port" &
SRV=$!
for _ in $(seq 50); do [ -s "$TMP/port" ] && break; sleep 0.1; done
PORT="$(cat "$TMP/port")"
mkdir -p "$TMP/cfg" "$TMP/data" "$TMP/home" "$TMP/work"
printf 'provider = "openai"\nbase_url = "http://127.0.0.1:%s/v1"\nmodel = "fake-model"\n' "$PORT" > "$TMP/cfg/config.toml"
(cd "$TMP/work" && env -i PATH="$PATH" HOME="$TMP/home" PIPISHRIMP_CONFIG_DIR="$TMP/cfg" \
  PIPI_SHRIMP_DATA_DIR="$TMP/data" OPENAI_API_KEY=sk-fake \
  "$BIN" run "survey the repo" --orchestrate --json --no-plugins --no-context-files \
  < /dev/null > "$TMP/raw.jsonl")
# Machine-specific strings -> placeholders; keep every line small.
python3 -I - "$TMP/raw.jsonl" "$TMP" "$OUT" <<'PY'
import sys
raw, tmp, out = sys.argv[1:4]
real = tmp.replace("/private", "")
with open(raw) as f, open(out, "w") as o:
    for line in f:
        line = line.replace(tmp, "<TMP>").replace(real, "<TMP>")
        o.write(line)
PY
echo "wrote $OUT ($(wc -c < "$OUT") bytes)"
