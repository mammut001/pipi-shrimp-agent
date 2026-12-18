# Agent benchmark

Runs `pipishrimp run` on tasks with the real API and reports, per model and setting: pass rate (the acceptance
command is re-run here, not taken from the agent), requests per run, output tokens, **cost computed from the
provider's own usage numbers** (`PIPISHRIMP_USAGE_LOG`, not the CLI's estimate) and time.

```bash
tools/bench/bench.py --bin "$(which pipishrimp)" --models claude-haiku-5-5,claude-sonnet-5-5 \
    --tasks easy,hard --reps 3 --out /tmp/bench-1
# compare two settings of the same binary
tools/bench/bench.py --bin "$(which pipishrimp)" --tasks long --reps 3 --out /tmp/bench-2 \
    --variant default= --variant short-cache=PIPISHRIMP_CACHE_TTL=5m
```

It costs real money (a few cents per run on Haiku, several times more on Opus) and needs the **signed**
`pipishrimp` (the key comes from the keychain; never use an unsigned dev build). Every run gets its own temp
config and data directory, so your real sessions are not touched.

## Tasks

| group | what | notes |
| --- | --- | --- |
| `easy` | fix a bug, implement a function, rename across files, CSV to JSON, shell script, refactor | every current model passes all of them; they catch regressions in cost and plumbing |
| `hard` | a 60,000-line log needle, a mutable-default bug with a misleading traceback, an 11-file rename, a 30,000-row CSV, interval merging, finding the culprit commit in git history | also all passed on Sonnet 5.5 and Haiku 5.5 (2026-12-06): still no separation between models |
| `long` | big outputs: a code base question, TODO counting over 30 files, a long test run whose failure is printed last | for cost of large tool outputs and context growth |

Expected answers are kept outside the work directory (`../_expected`) so the agent cannot read them, and each
fixture is checked to FAIL its acceptance command before anyone touches it (a task that passes untouched
proves nothing).

## Real repository tasks (`--real`)

Synthetic tasks are too easy to tell models or harness settings apart. `mine.py` builds tasks from the
real bug-fix history of small Python libraries: a commit that changed one source file and a test; at its
parent the new test fails, with the fix it passes (both are run to check). The agent gets the parent tree
**without git history** (so the fix cannot be looked up), the failing test and the commit message as the
issue text.

```bash
python3 -m venv /tmp/benchenv && /tmp/benchenv/bin/pip install pytest
tools/bench/mine.py --python /tmp/benchenv/bin/python --repo https://github.com/pytoolz/toolz \
    --src toolz --tests toolz/tests --limit 4 >> tools/bench/tasks/real.jsonl
tools/bench/bench.py --bin "$(which pipishrimp)" --real tools/bench/tasks/real.jsonl \
    --python /tmp/benchenv/bin/python --models claude-sonnet-5-5 --reps 3 --out /tmp/bench-3
```

First baseline (2026-12-06, 15 tasks from toolz, boltons, tabulate and more-itertools; Sonnet 5.5 and Haiku 5.5, one run each):
all passed again, so pass rate still does not separate these models; what the real tasks do show is cost: they cost 3 to 20 times
a synthetic task, and one two-line fix cost $0.18 because the model read a 4,000-line module with one `read_file` call (about
62,000 tokens, 88% of the run's cost). The task data is not committed (it embeds third-party test diffs); `mine.py` regenerates it.
Commit messages often name the faulty function, so these tasks are easier than real issue reports.

Mining clones public repositories and runs their test suites, and the benchmark then lets an agent work in
them with all permissions: that is third-party code executing on your machine. Do it in a throwaway
environment, and only for repositories you are happy to run.

Everything the benchmark and the miner start runs under `guard.py`. Its watchdog has no limit to set and uses
the same rules as pipishrimp's own guard for agent commands: it measures the processes' private memory and what
the machine can still hand out, and stops the largest process the benchmark started only when the machine itself
is short and they are the cause (over 75% held with under 25% left; under 10% left while they hold 20% and keep
growing; or 2 s of growth while free memory falls that would use up the rest within 5 s). A timeout kills the run's whole process group, background jobs
included. Kills are printed and written to `<out>/guard.log`. Without it, one agent's reproduction script (`peekable` over an
infinite generator, the very bug of its task) grew to 284 GB in two minutes on a 24 GB Mac on 2026-12-08 and froze
it; macOS enforces no address-space limit, so the watchdog polls `ps` instead.

## Issue-backed benchmark (bench v2)

The first real-task set stopped separating settings: on 21 tasks the same 8 failed in every run and the rest
passed in nearly every run, so a harness change could only show up as noise (2026-12-09: three arms, identical
26/42). A blind review of those failures found the agent at fault in 30 of 32 runs, but three of the eight tasks
had a one-line commit title as their only problem statement. Bench v2 is built so that differences can show:

1. **Problem statement = the GitHub issue.** `mine.py --issues` finds the pull request of each fix commit
   (`gh api repos/<o>/<r>/commits/<sha>/pulls`) and the issue it closes, and uses that issue's title and body
   (at least 150 characters) as the task text, as SWE-bench does. Fixes may touch up to 3 files and 120 lines.
2. **Mechanical gates** (`--repeat 3`): with the commit's test changes applied, the parent fails on every run and
   the fix passes on every run (flaky tests are dropped); a parent that fails on an import or collection error
   is not failing on the bug and is dropped; test files slower than 90 s are dropped.
3. **Spec adequacy** (`adequacy.py`): the check SWE-bench Verified does by hand. `pipishrimp run` on Haiku 5.5
   reads the issue, the hidden test changes and the real fix, three times, and the task is kept only if a
   majority says a reasonable fix of the issue as written would pass (e.g. it drops a test that expects
   `LookupError` where the issue only asked for a fallback).
4. **Calibration and selection** (`select_tasks.py`): the released CLI runs each adequate task 4 times and
   the pass rate is recorded (at most 8 tasks per repository). Tasks are not dropped for always passing or
   always failing: the agent is very consistent per task (13 of 16 hard tasks passed 4/4, 2 failed 4/4), so a
   change shows as tasks that flip, and the always-passing ones carry the cost signal. Each task gets a fixed
   split by hash of its id: `dev` (70%, iterate on it) and `holdout` (30%, only to confirm a change at the
   end). Compare settings on new runs, never on the calibration runs.

```bash
export BENCH_DIR=~/bench2 PY=~/bench2/py311/bin/python   # a python with pytest + test dependencies
tools/bench/mine_all.sh                                   # ~2 h, needs gh signed in
REF_BIN=/path/to/released/pipishrimp BENCH_KEY_FILE=~/.config/bench-key tools/bench/pipeline.sh
tools/bench/bench.py --bin <build> --real $BENCH_DIR/tasks.jsonl --split dev --hidden-tests \
    --python $PY --cache $BENCH_DIR/cache --reps 2 --out /tmp/try-1
```

`BENCH_KEEP_API_KEY=1` passes `ANTHROPIC_API_KEY` to the agent (a machine without a keychain, such as a Linux
server); without it the key is removed from the environment and the signed CLI reads the keychain.

## Reading the traces

`traces.py <out> [<out> ...]` counts tool errors by kind and the requests that came after the last passing test
run, from the databases each run leaves behind. Run it before building a harness change: on 2026-12-07 it found
three tool bugs (broken nested `edit_file` lists, basic-regex grep, an over-wide edit diff) that together cost
more than a quarter of all requests.
