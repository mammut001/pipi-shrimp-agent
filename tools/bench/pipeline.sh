#!/bin/bash
# After mine_all.sh: spec-adequacy gate -> difficulty calibration -> selection and dev/holdout split.
#   BENCH_DIR=~/bench2 PY=~/bench2/py311/bin/python REF_BIN=/path/to/released/pipishrimp tools/bench/pipeline.sh
# REF_BIN is the reference agent (a released build); calibration runs it 4 times per task on Haiku 5.5.
# The API key: ANTHROPIC_API_KEY, or a file named by BENCH_KEY_FILE (never printed). Costs a few dollars.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
D=${BENCH_DIR:?set BENCH_DIR}; PY=${PY:?set PY}; BIN=${REF_BIN:?set REF_BIN}
export BENCH_CACHE=${BENCH_CACHE:-$D/cache} BENCH_KEEP_API_KEY=1
if [ -z "${ANTHROPIC_API_KEY:-}" ] && [ -n "${BENCH_KEY_FILE:-}" ]; then
  ANTHROPIC_API_KEY=$(cat "$BENCH_KEY_FILE"); export ANTHROPIC_API_KEY
fi
[ -n "${ANTHROPIC_API_KEY:-}" ] || { echo "no API key"; exit 1; }
[ -s "$D/pool.jsonl" ] || { echo "run mine_all.sh first"; exit 1; }
echo "=== adequacy $(date +%T)"
[ -s "$D/judged.jsonl" ] || python3 "$HERE/adequacy.py" "$D/pool.jsonl" --bin "$BIN" --votes 3 --parallel 4 \
  > "$D/judged.jsonl" 2> "$D/adequacy.err"
python3 -c "
import json, sys
for l in open(sys.argv[1]):
    if json.loads(l)['adequacy']['ok']: print(l.strip())" "$D/judged.jsonl" > "$D/ok.jsonl"
echo "pool $(wc -l < "$D/pool.jsonl"), adequate $(wc -l < "$D/ok.jsonl")"
echo "=== calibration $(date +%T)"
python3 "$HERE/bench.py" --bin "$BIN" --models claude-haiku-5-5 --real "$D/ok.jsonl" --hidden-tests --agents pipishrimp \
  --python "$PY" --cache "$BENCH_CACHE" --reps 4 --parallel 3 --out "$D/calib-haiku" > "$D/calib.log" 2>&1
echo "=== select $(date +%T)"
python3 "$HERE/select_tasks.py" "$D/judged.jsonl" "$D/calib-haiku" > "$D/tasks.jsonl" 2> "$D/select.err"
cat "$D/select.err"
echo PIPELINE_DONE
