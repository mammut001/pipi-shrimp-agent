#!/bin/bash
# Mine the issue-backed task pool (mine.py --issues) from the repositories listed below, two at a time.
#   BENCH_DIR=~/bench2 PY=~/bench2/py311/bin/python tools/bench/mine_all.sh
# Needs `gh` signed in (the GitHub API finds the issue each fix closes) and a python with pytest and the
# repositories' test dependencies. Output: $BENCH_DIR/pool.jsonl (per repository: pool/<name>.jsonl, .err).
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
D=${BENCH_DIR:?set BENCH_DIR}; PY=${PY:?set PY to a python with pytest}
export BENCH_CACHE=${BENCH_CACHE:-$D/cache}
mkdir -p "$D/pool"
# name|url|src prefix|tests prefix|import root
REPOS="toolz|https://github.com/pytoolz/toolz|toolz|toolz/tests|.
more-itertools|https://github.com/more-itertools/more-itertools|more_itertools|tests|.
sqlparse|https://github.com/andialbrecht/sqlparse|sqlparse|tests|.
boltons|https://github.com/mahmoud/boltons|boltons|tests|.
click|https://github.com/pallets/click|src|tests|src
jinja|https://github.com/pallets/jinja|src|tests|src
marshmallow|https://github.com/marshmallow-code/marshmallow|src|tests|src
attrs|https://github.com/python-attrs/attrs|src|tests|src
sqlglot|https://github.com/tobymao/sqlglot|sqlglot|tests|.
tomlkit|https://github.com/python-poetry/tomlkit|tomlkit|tests|.
pyparsing|https://github.com/pyparsing/pyparsing|pyparsing|tests|.
humanize|https://github.com/python-humanize/humanize|src|tests|src
python-tabulate|https://github.com/astanin/python-tabulate|tabulate|test|.
parso|https://github.com/davidhalter/parso|parso|test|.
packaging|https://github.com/pypa/packaging|src|tests|src
cachetools|https://github.com/tkem/cachetools|src|tests|src
dateutil|https://github.com/dateutil/dateutil|src|tests|src
itsdangerous|https://github.com/pallets/itsdangerous|src|tests|src
mistune|https://github.com/lepture/mistune|src|tests|src
markdown-it-py|https://github.com/executablebooks/markdown-it-py|markdown_it|tests|.
rich|https://github.com/Textualize/rich|rich|tests|.
cattrs|https://github.com/python-attrs/cattrs|src|tests|src
arrow|https://github.com/arrow-py/arrow|arrow|tests|.
isort|https://github.com/PyCQA/isort|isort|tests|."
mine_one() {
  IFS='|' read -r name url src tests pp <<< "$1"
  [ -s "$D/pool/$name.done" ] && return
  python3 "$HERE/mine.py" --python "$PY" --repo "$url" --src "$src" --tests "$tests" --pythonpath "$pp" --issues \
    --max-files 3 --min-lines 3 --max-lines 120 --limit 10 --scan 1500 > "$D/pool/$name.jsonl" 2> "$D/pool/$name.err"
  echo "rc=$?" > "$D/pool/$name.done"
}
export -f mine_one; export D PY HERE
echo "$REPOS" | xargs -P 2 -I{} bash -c 'mine_one "$@"' _ {}
cat "$D"/pool/*.jsonl > "$D/pool.jsonl"
echo "MINE_DONE $(wc -l < "$D/pool.jsonl")"
