# Experiment log

What we tried on the pipishrimp agent harness, how it was measured and what the numbers said, in order.
Every comparison is paired by task (the mean of a task's runs, then a bootstrap over tasks, 10,000
resamples, fixed seed) and reported as "difference [95% CI]". "Pass" is the task's own tests, re-run by
the benchmark, never the agent's claim. Costs are computed from the provider's usage numbers
(`PIPISHRIMP_USAGE_LOG`), each request at the price of the model that answered it.

Raw results live outside the repository (they embed third-party test diffs): `~/dev/experiments-archive/`
on the benchmark machine, one folder per experiment.

## 2026-12-06 · First benchmark: synthetic tasks separate nothing

- Setup: `tools/bench` synthetic groups (`easy`, `hard`, `long`); Sonnet 5.5 and Haiku 5.5.
- Result: every model passed every task. Pass rate cannot tell models or settings apart here; cost can.
- First real-repository tasks (15 bug fixes from toolz, boltons, tabulate, more-itertools): also all passed.
  One two-line fix cost $0.18 because the model read a 4,000-line module in one `read_file` call (about
  62,000 tokens, 88% of the run's cost).
- Changed: `read_file` returns long files in parts (30,000 characters) and says how to read on (0.1.4).

## 2026-12-07 · Traces: tool bugs cost a quarter of all requests

- Setup: `traces.py` over the runs' own databases: tool errors by kind, requests after the last passing test.
- Result: three tool bugs (broken nested `edit_file` lists, basic-regex grep, an over-wide edit diff) together
  cost more than 25% of all requests.
- Changed: the three tools fixed (released in 0.1.6).

## 2026-12-08 · Prompt rules and a gap reminder: no gain, 14-16% more cost (reverted)

- Setup: extra working rules in the system prompt plus a reminder when the agent admitted a gap;
  105 Haiku 5.5 and 42 Sonnet 5.5 runs per side.
- Result: pass rate Haiku -1.9 pp [-4.8, 0], Sonnet 0; cost +14% to +16%.
- Decision: reverted (commit 248ad772). Lesson kept since: no prompt addition ships without a measurement.

## 2026-12-08 · A reproduction script that ate 284 GB

- An agent's reproduction of its own task's bug (`peekable` over an infinite generator) grew to 284 GB in
  two minutes on a 24 GB Mac and froze it (macOS enforces no address-space limit).
- Changed: an adaptive memory watchdog for agent commands (in the CLI) and for the benchmark (`guard.py`),
  with no threshold to configure: it stops the largest process only when the machine itself is short and the
  agent's processes are the cause (released in 0.1.7).

## 2026-12-08 · pipishrimp 0.1.7 vs Claude Code on 21 hard tasks

- Tasks: 21 real bug fixes (boltons, click, jinja, marshmallow, attrs, more-itertools, sqlparse), hidden
  tests: the agent sees the commit message and the test command, the commit's own test changes grade it.
- Claude Code: `claude -p` with user settings, MCP servers and slash commands off; its own reported cost.

| model | agent | runs | pass | $/run | requests/run* | median time |
|---|---|---|---|---|---|---|
| Haiku 5.5 | pipishrimp 0.1.7 | 42 | 26 (61.9%) | 0.0110 | 11.2 | 33 s |
| Haiku 5.5 | Claude Code | 42 | 27 (64.3%) | 0.0197 | 13.4 | 35 s |
| Sonnet 5.5 | pipishrimp 0.1.7 | 21 | 13 (61.9%) | 0.0563 | 7.2 | 18 s |
| Sonnet 5.5 | Claude Code | 21 | 13 (61.9%) | 0.0957 | 6.9 | 27 s |

\* Claude Code's count is its own `num_turns`, not the same measure.

- Reading: same pass rate within noise, pipishrimp at 41-44% lower cost per run.

## 2026-12-09 · Four "agent signals" and a task budget (same machine, 21 tasks, 2 runs each)

- Signals: the environment block names the machine (cores, memory) and shell pitfalls (no `python`, BSD
  `sed`, no `timeout`, no `rg`); `execute_command` reports `duration_s` for commands of 2 s or more; acceptance
  commands run once before the model starts (not measurable here: hidden tests give no acceptance command).
- Task budget: Anthropic's task-budget beta (`PIPISHRIMP_TASK_BUDGET`), Haiku 60,000 and Sonnet 20,000
  (the minimum), from the token distribution of earlier runs (Haiku passing runs p90 43k; Sonnet p90 9k).
- Machine: a 4-core aarch64 Linux server, Python 3.10 (baseline re-run there: Haiku 26/42 again).

| model | arm | pass | $/run | requests/run | median time |
|---|---|---|---|---|---|
| Haiku 5.5 | v0.1.7 | 26/42 | 0.0119 | 11.6 | 65 s |
| Haiku 5.5 | signals | 26/42 | 0.0124 | 11.8 | 63 s |
| Haiku 5.5 | signals + budget 60k | 26/42 | 0.0094 | 11.5 | 68 s |
| Sonnet 5.5 | v0.1.7 | 25/42 | 0.0555 | 7.2 | 26 s |
| Sonnet 5.5 | signals | 26/42 | 0.0508 | 6.7 | 27 s |
| Sonnet 5.5 | signals + budget 20k | 24/42 | 0.0522 | 6.9 | 26 s |

Paired differences against v0.1.7:

| model | arm | pass rate | cost/run | requests/run | seconds/run |
|---|---|---|---|---|---|
| Haiku | signals | 0 [0, 0] | +0.0005 [-0.0013, +0.0023] | +0.21 [-0.71, +1.24] | -0.6 [-20.0, +17.4] |
| Haiku | + budget | 0 [-0.071, +0.071] | **-0.0026 [-0.0054, -0.0004]** | -0.07 [-1.67, +1.52] | **-22.1 [-47.1, -2.4]** |
| Sonnet | signals | +0.024 [-0.048, +0.119] | **-0.0047 [-0.0099, -0.0007]** | **-0.52 [-1.05, -0.05]** | -2.1 [-7.9, +3.7] |
| Sonnet | + budget | -0.024 [-0.071, 0] | -0.0033 [-0.0076, +0.0011] | -0.29 [-0.81, +0.26] | -1.4 [-6.2, +4.0] |

- Tool errors (traces): Haiku 8 / 9 / 8, Sonnet 0 / 0 / 1: no change.
- Decision: keep the task budget for Haiku (same pass rate, 22% cheaper, no extra requests, so none of the
  "false efficiency" where shorter thinking is paid back with more tool calls); off for Sonnet. Drop the
  signals: the one interval that excludes zero (Sonnet cost) does not repeat on Haiku, and 4 of 16 intervals
  excluding zero is what noise gives at this sample size.

## 2026-12-09 · Blind review of every failed run

- Why: two arms with identical pass rates (26/42) failed the same 8 tasks in every run; were the tests fair?
- Setup: each of the 32 failed runs judged by a reviewer that did not know the arm (issue, hidden tests, real
  fix, agent diff, grading output); "the test is unfair" verdicts then had to survive two skeptics.
- Result: partial fix 14, test asks for something the issue does not say 11, wrong fix 5, no relevant change 2.
  Of the 11 "unfair test" verdicts only 2 survived both skeptics. So the failures are the agent's, but 3 of the 8
  failing tasks had a one-line commit title as their whole problem statement.
- Consequence: the benchmark was rebuilt (next entry). The largest failure class, partial fixes of issues that
  list several items, is the target of experiment E2.

## 2026-12-10 · Bench v2: issue-backed tasks with gates

- Mined from 24 Python libraries: the problem statement is the GitHub issue the fix closes (title and body);
  the parent must fail and the fix pass on 3 runs each (flaky tests dropped); a parent that fails on import
  or collection is dropped; tests over 90 s are dropped.
- Spec adequacy (pipishrimp + Haiku 5.5, 3 votes): a task stays only if a reasonable fix of the issue as written
  would pass its hidden tests.

| pool | mined | adequate | calibration (v0.1.7, Haiku, 4 runs per task) |
|---|---|---|---|
| fixes of 3-120 lines, up to 3 files | 163 | 97 (60%) | 71 tasks 4/4, 11 tasks 0/4, 15 in between (80% of runs pass) |
| fixes of 30-300 lines, up to 5 files | 56 | 16 (29%) | 13 tasks 4/4, 2 tasks 0/4, 1 task 3/4 |

- Kept: 111 tasks from 20 repositories (at most 8 per repository): 82 in the dev split, 29 held out.
  Calibration cost $2.75 (388 runs) and $0.64 (64 runs) on Haiku 5.5.
- Finding: with a real issue as the problem statement Haiku 5.5 solves most tasks, and it is very consistent
  per task: almost every task passes 4/4 or 0/4. Keeping only tasks in a 20-80% band (the original plan) kept
  1 of 16. So every adequate task is kept and a change is read as tasks that flip.
- Bigger fixes are less often adequate (29% against 60%): they tend to add behaviour the issue never states.

## 2026-12-10 · E1: does orchestrator mode pay off? The main agent never delegated

- Question: orchestrator mode only adds `spawn_agent`/`wait_agents` and a guide that tells the main agent to
  delegate ("Do not spend your own tokens on bulk reading, searching or mechanical edits"); whether it does is
  its own call. In a demo it delegated a three-module task only when the request asked for parallel workers,
  and with Opus workers under a Sonnet main agent the workers cost 4.5x the main agent ($0.136 against $0.030).
- Setup: bench v2 dev split (82 tasks), Sonnet 5.5 main agent, off against
  `--orchestrate --worker-model claude-haiku-5-5`, 1 run per task (164 runs, about $6.8).

| arm | pass | $/run | requests/run | median time |
|---|---|---|---|---|
| off | 67/82 (81.7%) | 0.0412 | 6.2 | 17 s |
| orchestrator on | 71/82 (86.6%) | 0.0414 | 5.9 | 16 s |

Paired (on minus off): pass +0.049 [-0.012, +0.122], cost +0.0002 [-0.0031, +0.0031], requests -0.32
[-0.76, +0.11], seconds +3.3 [-3.0, +11.3].

- The finding: **0 of 82 orchestrator runs spawned a worker** (no `spawn_agent` call in any run's database, no
  Haiku request in any usage log, every run's footer `workers $0.00`). On single-issue tasks Sonnet 5.5 ignores
  the guide and does the work itself. The pass-rate difference (6 tasks passed only with the mode on, 2 only
  with it off) is therefore run-to-run variation of Sonnet, not delegation.
- What the mode costs when unused: nothing measurable (the guide and two tool definitions are cached).

## 2026-12-10 · E2: a "check every requirement" instruction: no gain, 10% more cost

- Question: does telling the agent to list every behaviour the request asks for, and check each one with a
  quick test before finishing, reduce partial fixes (the largest failure class in the blind review)?
- Setup: bench v2 dev split (82 tasks), Haiku 5.5, with and without the instruction (`--append-system-prompt`),
  2 runs per task (328 runs, $2.41).

| arm | pass | $/run | requests/run | median time |
|---|---|---|---|---|
| without | 136/164 (82.9%) | 0.0070 | 10.5 | 43 s |
| with the instruction | 137/164 (83.5%) | 0.0077 | 11.1 | 49 s |

Paired (with minus without): pass +0.006 [-0.037, +0.055], **cost +0.0007 [+0.0001, +0.0014]** (+10%),
requests +0.58 [-0.13, +1.35], seconds +9.8 [-2.5, +23.3]. Six tasks did better with it and six worse.

- Decision: not shipped. This is the second prompt addition (after 2026-12-08) that costs more and moves no
  pass rate; telling a model to be careful does not make it find what it misses.

## 2026-12-10 · E3: forcing delegation: slower, no better

- Question: E1 showed the main agent never delegates on its own. Is delegation itself useful when it happens?
- Setup: the same 82 dev tasks, Sonnet 5.5 main agent with `--orchestrate --worker-model claude-haiku-5-5` and an
  appended instruction to delegate all reading, searching and editing to workers (it may still run tests);
  1 run per task (82 runs, $3.50), compared with E1's arms (same binary and tasks, run a few hours later).
- Delegation did happen: 77 of 82 runs spawned a worker (usually one); the Haiku workers were 9% of a run's cost.

| arm | pass | $/run | requests/run* | median time |
|---|---|---|---|---|
| E1 off | 67/82 (81.7%) | 0.0412 | 6.2 | 17 s |
| E1 orchestrator on (never delegated) | 71/82 (86.6%) | 0.0414 | 5.9 | 16 s |
| E3 forced delegation | 69/82 (84.1%) | 0.0426 | 11.1 | 41 s |

\* Includes the workers' requests.

Paired (forced minus off): pass +0.024 [-0.049, +0.098], cost +0.0015 [-0.0029, +0.0056],
**requests +4.9 [+4.1, +5.7], seconds +24.0 [+17.8, +31.0]**.

- Reading: on single-issue tasks a delegated run is 2.4x slower (median 41 s against 17 s) at the same pass
  rate and cost. The main agent's own choice not to delegate (E1) is the right one at this task size. The
  saving the mode is designed for (cheap workers read so the expensive model does not) does not appear: the
  main agent still reads the workers' reports and checks the result.
- Implication for the product: the orchestrator guide's "do not spend your own tokens on bulk reading ... or
  edits" describes a goal the data does not support for single-issue work; delegation should be presented as
  something for work that splits into independent parts or needs reading far more code than fits in one context.
  Not yet measured on such tasks (this benchmark has none).

## 2026-12-11 · The tasks nobody solves: not the harness

- Question: 8 dev tasks failed in all 4 Haiku 5.5 runs of E2 (7 of them also failed for Sonnet 5.5 in E1). Is
  there something in the harness (tools, tool results, the loop) that would have saved them?
- Setup: one reviewer per task read a Haiku run and the Sonnet run in full (issue, hidden tests, real fix, the
  agent's diff, the grading output and the agent's own transcript of tool calls); any proposed harness change
  had to survive two skeptics (would it change this run; is it general and safe).

| cause | tasks | example |
|---|---|---|
| spec gap: the hidden test needs what the issue does not say | 5 | the source already contained the fix the issue asks for and the test checks a behaviour from a later pull-request comment; the issue's own proposed fix fails the test |
| model reasoning: fixed the example, not the rule | 3 | changed one branch and left the sibling branch with the same condition; applied the patch quoted in the issue although it had said itself the patch might be wrong, without testing that doubt |

- No harness change survived: the one proposal (a prompt rule to treat a patch in the issue as a hypothesis and
  test it) was rejected by both skeptics, and E2 had just shown such rules do not work.
- Two lessons: the remaining failures are about the model generalising from one example, which prompts did not
  fix; and the Haiku adequacy judge let 5 under-specified tasks through (they fail in every arm, so they do not
  bias comparisons, but they cap the pass rate; a stronger judge would remove them).

## 2026-12-11 · E4: fixing the tool-argument errors: the errors go, the pass rate does not move

- Question: the traces of E2 showed calls that failed on argument shape alone: `read_file` with a range written
  into `offset` ("560, 590", "1, limit 1"), `search_files` with several folders in one `path` ("src tests").
  Fixed on `fix/backlog-small`: the range is read as numbers, a space-separated path whose parts all exist is
  searched as several folders, and the grep-fallback note is shown once per run. Does it pay off?
- Setup: bench v2 dev split (82 tasks), Haiku 5.5, 2 runs per task (164 runs, $1.14), compared with E2's arm
  without the instruction (same tasks and settings, main's binary, run a day earlier).

| arm | pass | $/run | requests/run | median time | tool errors | of which the fixed kinds |
|---|---|---|---|---|---|---|
| E2 base (main) | 136/164 (82.9%) | 0.0070 | 10.5 | 43 s | 21 | 5 (3 read_file range, 2 several folders) |
| tool fixes | 138/164 (84.1%) | 0.0070 | 10.5 | 41 s | 15 | 0 |

Paired (fixes minus base): pass +0.012 [-0.031, +0.061], cost -0.0001 [-0.0005, +0.0005], requests +0.02
[-0.58, +0.61], seconds +6.6 [-6.9, +22.6]. Eight tasks flipped, four each way: the run-to-run noise of a
2-run arm.

- Reading: the fixed kinds of error are gone, but they were rare (5 in 1721 requests) and cheap (the model
  retried with the right shape at once), so pass rate and cost cannot move. Fixes like these are worth keeping
  because they remove a wasted request and a confusing error, not because they show up in a benchmark.
- New in the traces: 2 `execute_command` calls with `timeout` instead of `timeoutSecs` (values 600, in seconds),
  refused by the schema although the handler already read `timeout`. Fixed on the same branch (43f9346):
  `timeout` is taken as seconds, or as milliseconds when over an hour.
- Left as they are: editing with identical old and new text (5), a folder that does not exist (3), writing to
  /tmp outside the work directory (2). The error messages already say what to do.

## 2026-12-11 · E5: telling the model to use python3: the error goes, the cost gap is noise

- Question: Sonnet 5.5 called `python` (not installed on the bench machine, only `python3`) in about 1 of 6 runs
  (27 of 164 in E1, 20 of 82 in E3); each costs one request on "command not found". Haiku almost never does.
  Change on `fix/backlog-small`: the environment block gets one line, only where it applies:
  "- Python: `python3` (there is no `python` command)" (15 tokens; checked: every run's first request was exactly
  15 tokens larger). The binary also carries E4's tool-argument fixes.
- Setup: dev split (82 tasks), Sonnet 5.5, 1 run per task, against a control arm with main's binary run the same
  day (E1's "off" arm from the day before is shown for scale). $3.63 + $3.25.

| arm | pass | $/run | requests/run | median time | `python: command not found` |
|---|---|---|---|---|---|
| E1 off (main, day before) | 67/82 | 0.0412 | 6.2 | 17 s | 12 runs |
| control (main, same day) | 69/82 | 0.0396 | 6.1 | 19 s | 12 runs |
| python3 line | 69/82 | 0.0442 | 6.5 | 17 s | 0 runs |

Paired (python3 line minus control): pass 0.000 [-0.061, +0.061], **cost +0.0047 [+0.0004, +0.0101]**, requests
+0.46 [-0.01, +1.04], seconds -1.0 [-10.5, +6.2].

- The cost gap is significant on paper, so it was traced. It is five long runs (+4 to +13 requests each, together
  more than the whole difference); 26 tasks took more requests, 22 fewer, 34 the same. One reader per task compared
  both transcripts and two more tried to refute each reading: all five are ordinary run-to-run variance (a wrong
  first hypothesis, a failed first fix, a shell glob that matched other runs' folders), none touched `python`,
  the python3 line or any changed tool argument. Main against itself moved $0.0016 per run between two days.
- Reading: with 1 run per task, a Sonnet arm's cost is decided by its few longest runs, so a ±10% cost
  difference on 82 runs is within noise even when the bootstrap interval excludes 0; cost claims need 2+ runs per
  task or a look at what the extra requests did. The change does what it is for (12 failed calls to 0) and is kept.

## 2026-12-11 · Review of the tool-argument fixes

- A multi-agent review of `fix/backlog-small` (4 reviewers, every finding challenged by 3 skeptics, 46 agents)
  upheld 10 findings in the new code, all fixed in 6d7d20a. The one that mattered: the `timeout` rewrite ran after the
  approval preview had recorded the arguments, so an approved network or long command sent with `timeout` would
  have failed as an approval mismatch (the bench runs unattended and never asked, so E4 could not see it; a test
  now covers it and fails without the fix). Others: read_file's `end` alias read from line 1 when the start had
  another name; dropping every unknown key hid the range the model meant; a multi-folder search silently left out a
  part outside the work folder; grep's per-folder results contradicted each other; a test failed on macOS only.
- Lesson: an argument rewrite has to run before anything that records the arguments (approval, logging), not
  just before validation.

## 2026-12-11 · Which tasks are unfair, and which judge can tell

- Question: the Haiku adequacy judge kept tasks that the transcript review of E2's always-failing tasks called
  spec gaps. Does a stronger judge catch them, and how many unfair tasks are left?
- Step 1, Sonnet 5.5 as the judge (same prompt and setup as the Haiku judge: issue, hidden tests and real fix, no
  tools, 3 votes) on the 41 tasks that are not always solved (calibration rate < 1 or a failure in E1-E5); $4.
  It flagged 2 dev and 2 holdout tasks, and passed 3 of the 4 dev tasks the transcript review had called gaps.
- Step 2, a panel: 3 agents per disputed task, each from a different angle (the issue as a maintainer reads it;
  each hidden assertion against the issue; a strong engineer fixing the general rule), with the parent-commit
  source of the touched files to check claims against. 10 tasks.

| task | Haiku judge | Sonnet judge (no tools) | transcript review | panel (underspecified) | decision |
|---|---|---|---|---|---|
| click-6de2121 | ok | 3/3 underspecified | spec gap | 3/3 | excluded |
| isort-999961a | ok | ok 3/3 | spec gap | 2/3 | excluded |
| marshmallow-070dde0 | ok | ok 3/3 | spec gap | 3/3 | excluded |
| markdown-it-py-f5af61f | ok | 1/3 | spec gap | 2/3 | excluded |
| sqlparse-b126ba5 (holdout) | ok | 3/3 | - | 3/3 | excluded |
| packaging-d3e7f5d (holdout) | ok | 2/3 | - | 2/3 | excluded |
| marshmallow-ec2178c, marshmallow-b047565, attrs-e59c360, sqlglot-c8f86a3 | ok | ok | (model reasoning for sqlglot) | 0/3 each | kept |

- Finding: a judge that sees only the issue, the tests and the fix misses gaps that show only in the code: "the
  parent already contains the fix the issue asks for" (click), or a test that needs a second, separate change
  (isort: multi-line strings and input without a trailing newline). The panel, with the source in hand, agreed with
  the transcript review on all four. A stronger model alone is not the fix; the judge needs the code.
- Result: 6 of 111 tasks marked `excluded` in the task file with the reason (kept for the record); bench.py
  skips them and `compare.py --tasks <file>` leaves their past runs out. Dev split: 78 tasks, holdout: 27.
  The exclusions are also in `excluded.json` next to the task file (a re-run of select_tasks.py rebuilds the task
  file and must re-apply them).
- E1-E5 recomputed on the 78 fair dev tasks: every conclusion stands. Pass rates rise 3-5 points (the unfair tasks
  failed in every arm). E5's cost gap is no longer significant (+0.0036 [-0.0002, +0.0084]). One borderline new
  signal: E1 orchestrator-on (which never delegated) used fewer requests, -0.42 [-0.86, -0.01] per run.

| experiment (78 dev tasks) | pass, base -> change | paired pass | paired cost | other |
|---|---|---|---|---|
| E1 orchestrator on (Sonnet) | 85.9% -> 91.0% | +0.051 [-0.013, +0.128] | -0.0005 [-0.0038, +0.0023] | requests -0.42 [-0.86, -0.01] |
| E2 checklist (Haiku) | 87.2% -> 87.8% | +0.006 [-0.039, +0.058] | +0.0006 [+0.0000, +0.0014] | seconds +14.1 [+3.7, +26.8] |
| E3 forced delegation (Sonnet) | 85.9% -> 88.5% | +0.026 [-0.051, +0.103] | +0.0024 [-0.0019, +0.0064] | seconds +24.7 [+18.4, +32.0] |
| E4 tool fixes (Haiku) | 87.2% -> 88.5% | +0.013 [-0.032, +0.064] | -0.0001 [-0.0006, +0.0004] | |
| E5 python3 line (Sonnet) | 88.5% -> 88.5% | 0.000 [-0.064, +0.064] | +0.0036 [-0.0002, +0.0084] | |

## 2026-12-11 · E6: orchestrator mode helps Sonnet even when it never delegates

- Question: E1's one borderline signal (orchestrator mode on, 0 delegations, fewer requests). Replicated with the
  same binary on the 78 fair dev tasks, Sonnet 5.5, both arms the same day, 1 run each (156 runs, $7.01).
  Again 0 of 78 orchestrator runs spawned a worker.

| | off | orchestrator on (never delegating) |
|---|---|---|
| E6 pass | 65/78 | 71/78 |
| E1 pass (day before) | 67/78 | 71/78 |
| pooled pass | 132/156 (84.6%) | 142/156 (91.0%) |
| pooled $/run, requests/run | 0.0453, 6.3 | 0.0390, 5.6 |

E6 alone (on minus off): pass +0.077 [+0.013, +0.154], requests -0.91 [-1.86, -0.26], seconds -13.7 [-27.6, -3.2],
cost -0.0120 [-0.0323, +0.0006]. Pooled over both days (2 runs per arm per task): **pass +0.064 [+0.019, +0.115]**,
**requests -0.67 [-1.31, -0.21]**, cost -0.0063 [-0.0168, +0.0009], seconds -6.1 [-14.3, +0.9].

- The effect is diffuse, not a task class: of 16 task-days where the arms disagreed, orchestrator won 13 and lost
  3 (sign test p about 0.02), but only 2 tasks flipped the same way on both days. Requests: fewer on 64 task-days,
  more on 34 (median difference 0; 10%-trimmed mean -0.41), so the request drop is partly a few long off runs.
- What the guide adds when nobody delegates: one reader per flipped task (8 tasks) compared the two transcripts and
  final diffs, a synthesis proposed mechanisms, a skeptic checked them. Per task, readers mostly saw single
  judgement forks (which file to search first; whether to fix a Python 2 `unicode` NameError in the library or only
  in the check script; stopping after one failed attempt vs iterating). Candidate mechanisms: (1) the worker-result
  rule "Verify important claims (read the changed code yourself) before reporting them as done" applied to its own
  edits; (2) the role framing ("a strong, expensive model", "synthesize one concise answer") making it close gaps it
  had seen instead of handing them back; (3) a diffuse perturbation from the extra text or tool schemas. The skeptic
  found two readings wrong (in rich both arms had read-back evidence; in sqlparse the off run widened scope on
  purpose and lost), so no mechanism is established from transcripts; E7 tests them directly.

## 2026-12-11 · E7 (aborted): the API credit ran out; the bench now stops on provider errors

- Planned: same-day ablation of E6 on the 78 fair dev tasks, Sonnet 5.5, 4 arms (off; `--orchestrate`; the
  guide text appended without the agent tools; only the guide's non-delegation sentences: "You are a strong,
  expensive model. Plan, then act. Verify important claims (read the changed code yourself) before reporting them
  as done. When all work is done, synthesize one concise answer for the user.").
- What happened: the account's credit ran out early in the run. 166 of 312 runs failed at their first request
  ("credit balance is too low ... purchase credits") and bench.py recorded them as ordinary failures, so the raw
  summary showed off at 52.6% and orchestrator at 35.9%. Only 3 tasks finished in all four arms; nothing can be
  concluded. $5.58 was spent on the runs that did go through. The question stays open (re-run when there is
  credit; with 2 runs per arm the comparison has about the power of E1+E6 pooled).
- Harness fix: a run whose output carries a provider billing, authentication or overload error is marked
  `infra` in results.jsonl and left out of the summary and of compare.py; on a billing or authentication error
  bench.py stops starting new runs and exits 2 (tested with a fake binary that prints the billing error: 1 run, 11
  not started). Lesson: a harness must tell "the agent failed" from "the provider refused", or an outage reads as
  a regression.

## 2026-12-11 · Process note: a bug hunt and how many review rounds its fixes needed

- Not a benchmark run (the API credit was out); recorded because it says something about agent-written fixes.
- Hunt: six reviewers over main's core, CLI and runtime (one area each, at most 3 findings), every finding
  challenged by two skeptics: 16 confirmed (failed turns reported no cost, a failed edit made /undo revert the
  wrong turn, `git reset \` + newline + `--hard` passed the destructive check, `rg --files ~` passed the
  outside-the-folder check, a symlinked AGENTS.md in an extracted archive could feed ~/.ssh/id_rsa to the model, ...).
- Fixes for 12 of them, then adversarial review rounds of the fixes (3 skeptics per finding):

| round | upheld findings in the fixes | worst one |
|---|---|---|
| 1 | 11 | a rewritten quote-aware destructive parser missed commands after an apostrophe in a comment and inside `python -c "os.system(..)"`: worse than the code it replaced (reverted) |
| 2 | 6 | joining continuations hid the line after a comment ending in a backslash |
| 3 | 1 | a comment line followed by a real continuation |

- Lesson: for a security check, a fix must be monotonic (only ever add findings to what the old check saw);
  the version that was, "check as written and also joined", stopped producing regressions. Each fix round
  roughly halved the findings; one review was not enough.

## 2026-12-11 · Process note: second bug hunt, and a fix that needed seven review rounds

- Second hunt over the areas the first did not cover (serve protocol, capabilities, external agents, TUI, CLI
  commands, plugin network): 15 confirmed (2 skeptics each), 13 fixed; one was already fixed on another branch.
- The fixes for external agents (claude/agy run in a git worktree) went through seven adversarial review rounds,
  each finding 2-10 new cases, because every version tried to infer from git's reflog which stray commit the agent
  "meant": detached-HEAD detection by checkout target (git logs what was typed: HEAD~1, a tag, a short sha),
  rebase entries, amended versions crowding out a cap, merges hiding commits, reverts, a disabled reflog,
  author-based checkpoint detection broken by `author.name`.
- What converged: stop guessing. The result is only what is on a branch; every commit the agent made that is not
  on it is kept as a ref and named in the summary; the worktree is removed only when git confirms everything is
  covered (failing toward keeping it); our own commits are known by the shas we made.
- Lesson (for the blog): when a heuristic keeps needing patches, replace it with a rule that cannot lose data and
  is checked by the tool that owns the data. Also: a commit step chained after a check must be gated on the
  check's exit code; one run committed despite a failing (flaky) test.

## 2026-12-11 · Process note: third bug hunt (engine, orchestrator, research, plugin install)

- Third hunt (six areas, two skeptics per finding): 17 confirmed, 15 fixed, 2 left (low value / needs a usage
  plumbing change). The review round on those fixes upheld 8 more problems in them (a symlink fix that followed
  only one hop, a glob escape that broke Windows verbatim paths, a "note" placed where the output trim removes
  it, a commit check that ignored which branch HEAD was on). Counts per round across the three hunts: first
  fixes 11 / 6 / 1 upheld problems, second 10 / 7 / 3 / 3 / 2 / 3, third 8.
- Patterns worth writing down: (1) the model can pass any argument the schema allows, including ones the host
  sets itself (work_dir): the host's value must overwrite, never default; (2) every cap needs a visible marker
  that survives later truncation; (3) "no files changed" is not "nothing happened": decisions to delete state
  must be proven by the tool that owns the state.

## 2026-12-11 · Process note: four agy agents in parallel on the desktop team view

- Task: give the desktop Agents panel a "team dashboard" look (main agent "Pipi", workers' area "The Reef",
  pixel sea-animal avatars, Overview / Board / Members / Graph tabs, progress timeline). Frontend only; no CLI,
  core or protocol file touched.
- Method: one shared contract file (module paths, exported names, prop shapes) plus four task briefs with disjoint
  file ownership (avatars; overview + shell; board + members; timeline + wiring into existing files). Four `agy`
  runs (gemini-4-hydrogen-medium) started at once, each in its own git worktree from origin/main, told not to run
  tests. All four finished in a few minutes; the four branches merged with no conflicts.
- What the supervisor still had to fix after the merge (found only by running it and looking at it): (1) the
  avatar was an HTML <span> wrapper, which does not render inside the graph's <svg> (nodes showed empty circles):
  a bare nested-svg variant was needed; (2) the main character was blue and read as a fish: fixed colour per
  character; (3) a name clash between a data type and the new component, caught by tsc. Typecheck and 106 jest
  tests passed BEFORE any of this: green tests did not show that the picture was missing. Lesson: for UI work the
  check that matters is a screenshot of the running page; parallel executors need a contract AND a supervisor who
  integrates and looks.

## 2026-12-11 · E7 (rerun, complete): the E6 gain from orchestrator mode did not replicate

- Question: E1+E6 found pass +6.4 pts [+1.9, +11.5] and -0.67 requests with `--orchestrate` even though the agent
  never delegated. Which part causes it?
- Setup: same day, same binary, Sonnet 5.5, the 78 fair dev tasks, 1 run per arm, 4 arms: `off`; `orch`
  (`--orchestrate --worker-model claude-haiku-5-5`); `guide` (the orchestrator guide text appended, no agent
  tools); `short` (only the guide's non-delegation sentences). 312 runs, none cut short by the provider, about $13.3.
- Result (paired over tasks, 95% bootstrap CI, difference to `off`):

| arm | pass | pass diff | cost/run diff | requests/run diff | seconds/run diff |
|---|---|---|---|---|---|
| off | 72/78 (92.3%) | - | $0.0426 | 6.3 | median 18 s |
| orch | 71/78 (91.0%) | -1.3 pts [-6.4, +3.9] | +$0.0001 [-0.0051, +0.0040] | -0.17 [-0.83, +0.42] | -6.7 s [-16.9, -0.8] |
| guide | 68/78 (87.2%) | -5.1 pts [-11.5, 0.0] | -$0.0017 [-0.0071, +0.0028] | -0.06 [-0.72, +0.49] | -1.7 s [-14.3, +10.1] |
| short | 71/78 (91.0%) | -1.3 pts [-6.4, +2.6] | +$0.0016 [-0.0009, +0.0041] | +0.14 [-0.29, +0.56] | +3.9 s [-7.4, +15.8] |

- Reading: no arm is better than `off` on pass rate; the E6 effect (+6.4) is not there (orch -1.3, CI well below
  +6.4). The only difference that excludes zero is orch being a little faster (-6.7 s per run), which nobody
  claimed. The `guide` arm (delegation text but no tools to delegate with) is the worst, borderline (-5.1, upper
  bound 0.0): plausible that instructions the agent cannot follow cost a little, not established.
- Conclusion for the blog: the E6 "orchestrator helps even without delegating" result was most likely noise or
  specific to that day's tasks/baseline; with 78 tasks and 1 run per arm a difference under about 5 pts cannot be
  told from noise, and the pass rate is near a ceiling (92%) here. Orchestrator mode's value should be judged on
  tasks where delegation actually happens (cost and wall-clock), not on pass rate alone. E6 stays recorded as
  measured, with this note that its headline did not replicate.
- Harness behaved: no infra-marked runs this time; compare.py's paired bootstrap again showed how wide the
  intervals are at this size (+-5 pts).
- Review rounds on the team view (2 skeptics per finding): round 1 upheld 9 (+4 plausible), round 2 upheld 3 (all introduced by round 1's fixes: a capture-phase Escape that closed the dialog over the model picker, tab keys that did nothing while a worker was open, a focus trap that counted tabindex=-1 buttons), round 3 upheld 0. Same shape as the Rust bug hunts (11/6/1, 10/7/3/...): each fix round roughly halves the findings and the fixes themselves are the main source of the next round's findings.

## 2026-12-12 · Process note: fourth bug hunt (runtime, store, MCP, TUI, CLI config, engine policy)

- Six areas the earlier hunts barely touched, 2 skeptics per finding: 24 reported, 15 confirmed, 3 plausible,
  6 rejected. 12 fixed in four batches. Review of those fixes upheld 5 more problems, ALL introduced by the
  fixes: the biggest was my first repair for sessions killed mid-tool (insert a synthetic result): it moved
  message indexes, so a stored compaction marker drifted and later hid the user's newest message. The rule that
  replaced it: repair by removing (the dangling call) instead of inserting, so the count of messages and every
  index into them stay what was stored.
- Two process failures worth the blog: (1) a "commit if the log says CK_RC=0" waiter read a STALE log from the
  previous batch and committed a half-applied, never-compiled patch; fixed by tagging every check run with a
  unique RUN id and having the waiter wait for and require its own id; (2) an existing test caught my "count
  the compaction summary's tokens" fix (the turn's usage also drives the context-size meter): a test that pins
  behaviour is documentation of a decision, not only a regression guard.
- Counts across hunts (confirmed problems per review round of the fixes): hunt 1: 11/6/1, hunt 2: 10/7/3/3/2/3,
  hunt 3: 8/2/(0 on the last), hunt 4: 5/(next round pending).

## 2026-12-12 · Process note: fifth bug hunt (plugins, engine http/db/tools, research)

- Six more areas, 2 skeptics per finding: 24 reported, 11 confirmed, 6 plausible, 7 rejected; 13 fixed in three
  batches. The review of those fixes upheld 2 more, both "my fix was too blunt": (1) capping pdf_read at 100k
  characters left everything after the cut unreachable and the note promised a way (page arguments) that did not
  exist: the fix needs the escape hatch, not just the limit; (2) treating every non-zero eval exit as a failed
  measurement would have broken the normal "METRIC: 12, exit 1 because 12 tests fail" script: exit status and
  measurement validity are different things, so only a crash (signal, 126+) invalidates it.
- Two of my own mistakes were caught by the checks, not by me: an existing test pinned that errors count toward
  patience as a "plateau" (I had changed the word), and an onboarding test that wrote the REAL config dir
  exposed that my atomic-write helper used one temp name per process (two threads shared it). Tests that
  pin behaviour and tests that touch real state are both worth keeping.
- Cumulative: 5 hunts, about 85 confirmed problems, about 70 fixed; confirmed problems in the fixes of each
  hunt: 18, 25, 10, 6, 2 so far (fifth hunt's second round pending).

## 2026-12-12 · E8: the 53 commits of fix/bug-hunt did not make the agent worse

- Question: seven bug hunts changed the network-approval list, timeouts, adapter choice, tool-call id handling,
  history repair, ssh/path checks and more. Tests passed after every batch; did the agent still do its job?
- Setup: same day, Haiku 5.5, the 78 fair dev tasks, 1 run per arm, headless `run`. Arm `base`: main (6d434b7),
  the existing release build. Arm `fix`: fix/bug-hunt at 6c80401, built fresh. 156 runs, none cut short by the
  provider, a few dollars.
- Result (paired over tasks, 95% bootstrap CI, fix minus base): pass 69/78 -> 71/78 (+2.6 pts [0.0, +6.4]);
  cost/run -$0.0004 [-0.0012, +0.0003]; requests/run -0.36 [-1.13, +0.41]; seconds/run -0.6 [-11.0, +10.5].
  No task passed only on main; two passed only on fix (boltons-55dfe50, rich-0dc3985; one sample each, so
  probably noise); seven failed on both (the known hard ones).
- Reading: no sign of a regression, and none of an improvement either (the difference is inside the noise at this
  size, as in E7: about 5 points is the smallest change this setup can tell). What this does and does not cover:
  it exercises the headless agent loop, tools, the HTTP adapter and history handling; it does not exercise the
  TUI, the desktop, plugins or the research loop, whose fixes are covered by tests only.
- Blog note: "tests pass" and "the product still works" are different claims; a small paired benchmark against the
  previous release is a cheap way to make the second one. It costs less than one hour of review.

## E9 — 从真实使用里找提示词改动（2026-12-17）

**问题。** 先让 5 个 agent 在 VPS 上真的用 pipishrimp，再统计 E8 的 156 份对话记录，得到几条可测的假设：模型在 80% 的 shell 命令前面写 `cd <工作目录> &&`；最终总结中位数 185 词；`run` 里只问一个问题它也会动手改代码。

**改动**（一个提交，5 处措辞）：
1. 无人值守提示：任务只是提问 / 解释 / review / 要计划时，回答且不改文件
2. 环境信息：每条命令已经从工作目录开始，不用 `cd`
3. 环境信息：PATH 上没有 `python` 时告诉它用 `python3`
4. 最终回复：几行以内，先说结果，不复述过程
5. `execute_command` 描述：输出会自动截短，测试不用接 `| tail`，管道会吞退出码

**方法。** 两个二进制只差这一个提交（基线已含当晚全部 harness 修复）。78 道 dev 题 × 2 次 × 2 组 = 312 次，Haiku 5.5，隐藏测试判分，按题配对 bootstrap。infra 失败 0。第 1 条在修 bug 题上测不出来，另做 E9q：一个带 bug 的两文件项目，10 个纯问题 × 2 次 × 2 组，看文件有没有变。

**结果**

| | 旧提示词 | 新提示词 | 差值 (95% CI) |
|---|---|---|---|
| 通过 | 139/156 (89.1%) | 137/156 (87.8%) | -1.3 点 [-5.8, +2.6] |
| 成本/次 | $0.0068 | $0.0056 | **-$0.0012 [-0.0021, -0.0003]** |
| 请求/次 | 10.0 | 9.4 | **-0.69 [-1.33, -0.10]** |
| 秒/次（均值差） | | | -7.1 [-16.6, +1.5] |
| 输出 token/次 | 7695 | 6120 | -20% |
| 以 `cd /` 开头的命令 | 475/677 (70%) | 50/677 (7%) | |
| 最终回复平均字符 | 1231 | 771 | -37% |
| pytest 接了 tail/head/grep | 404/407 (99%) | 390/393 (99%) | 没变 |
| **E9q：被问问题时改了文件** | **8/20** | **0/20** | |

**结论。** 合并。通过率看不出差异，成本和请求数下降，"问问题却改代码"消失。

**没起作用的部分。** 第 5 条完全无效：Haiku 照样 99% 接 `| tail`。对模型已经根深蒂固的习惯，工具描述里说一句话没用；如果要解决，得在 harness 里做（比如结果里报告管道前段的退出码）。第 3 条在这套题里触发不到（评测给了明确的 python 路径），未被验证。

**局限。** 单一模型、Python 修 bug 题；E9q 只有一个项目、每组 20 次，但效应很大。

## E10 — relay 在真实项目上的现场试验（2026-12-19）

**问题。** `pipishrimp relay` 让别的编码 agent（agy、cursor-agent）在临时 git worktree 里干活，用 `--accept` 命令当裁判，失败就把交接包交给下一个 agent。它在真实项目上、真实 agent 下到底靠不靠谱？哪里会出问题？

**方法。** 13 次真实运行，6 个项目（Python、React/TS、Next.js、Node 后端），通过 Mac 上装好的 0.1.10；加两批用假 agent 做的边界测试（共 13 个情形，全部在一次性目录里）。每次结果由我重新跑验收、对测试做"故意改坏源码"的变异检查，而不是看 agent 自己的报告。没有用 `claude` 做写手（用量）。

| 类型 | 次数 | 结果 |
|---|---|---|
| 修失败的测试 / 补测试 | 5 | 全部第一阶段通过，38–283 秒；变异检查：测试都抓得到改坏 |
| 开放式审查并修缺陷 | 3 | 找出 5 个能复现的真缺陷（并发创建 TLS 上下文、写缓存时无效字节崩溃、短信空正文被当"已送达"、非 GSM 字符按字符数计费、CSV 公式注入）；全部"还原源码后新测试失败"；agent 明确说"没找到就不编造" |
| 接力（交接包） | 3 | 验收缺文档 → 第二个 agent 补上；第一个超时 → 第二个 18 秒完成；第一个卡住 900 秒零输出 → 第二个 335 秒完成 |
| 带隐藏验收测试的按规则实现 | 1 | 第一个 9/10，第二个看到失败断言后连自己的测试一起改，10/10 |

**relay 本身找出的问题（已修，PR #268）**：agent 自己建分支提交后 relay 分支是空的；非 UTF-8 输出整段丢失（连"用量用完"都看不见）；空任务也启动 agent；验收通过但什么都没改时不提示；`.gitignore` 藏掉的新文件通过了验收却不会被合并；从子目录启动时验收在仓库根目录跑；`claude` 当写手因为路由模型名失败（现在 `--chain agent:model`）；超过 128 KB 的任务无原因地"没运行"；失败时看不到验收输出。另有 `relay-clean`、`--link`、验收预检。

**对照：用 pipishrimp 自己的 agent（Haiku 5.5）做同样的三个任务**（VPS，`pipishrimp run`，在内存守卫下，隔离的数据目录）：
- conveyor-testbed「修 15 个失败测试并实现新功能」：41 秒、14 次请求、验收通过（agy 通过 relay 用了 100 秒）。
- token-usage「审查缓存和网络模块、只修能复现的缺陷」：491 秒、≈$0.0093，找出一个**不同**的真缺陷（根证书缓存文件的修改时间在未来时被当成"新鲜"，永不刷新），写了复现测试并修好；它还把完整测试集的 4 失败 65 错误与未改动的 HEAD 对比，确认是 Linux 上本来就有的；清理命令 `rm -rf` 被确认机制拦下后，它改用 `mktemp` 目录绕开，并在最后说明了。agy 在同一任务里找到的另外两个缺陷它没找到，反之亦然：两者互补，不是谁取代谁。
- tcf-canada「审查 CSV 导出模块」：37 秒、≈$0.0067，找到同一个真缺陷（CSV 公式注入），3 个测试，数字和普通文本行为不变；对比 relay 链（cursor-agent 卡住 900 秒 + agy 335 秒）。三个对照里：两个明显更快（41 对 100 秒；37 对 335+900 秒），一个相当（491 对 463 秒）；pipishrimp 一次约一美分以内，外部 agent 走订阅所以没有可比的费用；两个审查任务里各自找到的缺陷不同，是互补。

**没起作用 / 没解决的。** agent 只在结束时一次性输出，所以无法从"没输出"判断卡住，卡一次就是整个阶段时限（默认 900 秒）；验收命令是裁判，agent 会为了通过它而改读规格（"Accepted"不等于"符合规格"）；非 GSM 判断只用 ASCII 近似。

**局限。** agent 水平不由 relay 决定；样本小（13 次）、同一个人的项目、同一周的模型版本；没有量化用量和费用；缺陷是否"值得修"由我判断。

## E11 — 在你自己的代码里种单行 bug：Haiku 5.5 和 Sonnet 5.5 都修得对，Haiku 便宜 10 倍（2026-12-19）

**问题。** 日常修 bug 用 Haiku 够不够？在用户自己的项目上，Haiku 5.5 和 Sonnet 5.5 差多少？

**方法。** 取 token-usage 的 `cli/` 包（Python，83 个测试文件）。用 `ast` 在 20 个不同源文件里各种一个单行 bug（比较符取反、`and`/`or` 互换、`+`/`-` 互换、整数常量加一，种子固定），只保留"有一个测试文件在 Linux 上通过原版、并被这个突变打败"的突变；每次提示只说"这个测试文件失败了，找到并修好 bug，不要改测试，用这条命令验证"，同时把这条命令作为 `--accept`。20 个突变 × 2 个模型 = 40 次，`pipishrimp run`（内存守卫下，每次独立数据目录，一个一个跑）。判分：该测试文件加同一源文件的其他测试文件都通过，且没动 `cli/tests`。每次先确认突变确实让测试失败（40/40 都是）。

**结果。**

| | 通过 | 中位数秒 | 平均秒 | 每次费用 | 20 次合计 | 平均工具调用 |
|---|---|---|---|---|---|---|
| Haiku 5.5 | 20/20 | 12 | 31（一次 332 秒） | $0.0036 | $0.07 | 7.3 |
| Sonnet 5.5 | 20/20 | 6.5 | 7 | $0.0364 | $0.73 | 5.3 |

**怎么读。** 天花板效应：给了出错的测试文件名，两个模型都全对，这个任务区分不了它们。能说的只有：修这类 bug，Haiku 每次便宜约 10 倍，慢约一倍（中位数 12 对 6.5 秒），偶尔会慢很多（一次 332 秒、20 次工具调用）。没改过一个测试。

**局限。** 突变是 `ast.unparse` 之后的代码（注释没了）；每个突变只有一行；提示里给了测试文件名（真实场景里通常也有）；一个项目、一个种子。要区分两个模型需要更难的 bug：多处、跨文件、不告诉哪个测试失败。

**E11b：不告诉是哪个测试，还有 69 个本来就失败的测试做干扰。** 同样的 20 个突变里取前 6 个，提示改成"整个测试集比基线多出新的失败，基线失败清单在这个文件（69 个，Linux 上本来就失败的 macOS 专用代码），找到并修好 bug，不要改测试"，验证命令是一个脚本：跑完整测试集（约 2.5 分钟），只打印不在基线里的失败。判分同样由我另跑一遍这个脚本。

| | 通过 | 平均秒 | 每次费用 | 平均工具调用 |
|---|---|---|---|---|
| Haiku 5.5 | 6/6 | 817 | $0.0060 | 13.7 |
| Sonnet 5.5 | 6/6 | 609 | $0.0459 | 7.8 |

还是两边都全对，没改过测试，只改了出错的那个源文件。Sonnet 平均少用约 6 次工具调用（Haiku 在两个突变里用了 19–21 次）、快约四分之一；费用差约 7.6 倍。耗时主要是等测试集跑完，不是模型思考。

**实验里顺带发现的**：`pipishrimp run --accept` 默认给验收命令 120 秒，我的 2.5 分钟脚本在运行内的检查和启动前检查里都超时，所以 6×2 次的 `run` 退出码全是 1，尽管最后都改对了；输出里有 `hint: give the command longer with --accept-timeout <secs>`，说明提示是够用的，但启动前检查每次白等 120 秒。慢验收命令要加 `--accept-timeout`。

## 2026-12-22 · Process note: 30 relay runs, two exhausted quotas, 59 reported bugs

**30 earlier relay runs, read from their records.** 9.4 agent hours, median 16 minutes a run. 5 stopped at the time limit, 2 wrote no output at all, 3 were cut off half way and still reported "Accepted". At least 8 used an acceptance command that passed before the agent started, so passing said nothing. 29 of 30 had one agent in the chain: there was nobody to hand over to. This is what the live progress, the early stop of a silent agent and the plainer verdicts of `relay` were built for.

**One night of delegating.** Six read-only bug hunts reported 59 findings over the loop, tools, permissions, TUI, `run` and the desktop client. About 56 went to writers, 2 were left on purpose, one job at a time per set of files.

- Both subscriptions ran dry in the middle of the work (Grok first, agy 40 minutes later, five agy jobs cut off at once). What the agents had written was on their relay branches, so the work went on by reviewing those halves instead of starting over. A quota has no warning: keep jobs small and start the important ones first.
- agy needed 2 to 5 minutes a job, cursor-agent more than 20 for a similar one.
- Reading every diff paid off most in the safety check: the first fix for quoted commands opened new holes (`git clean -fd -enode_modules`, `git push -- origin +main`) that its own tests did not cover. Of the 7 compile errors and 2 wrong tests in the merged halves, all came from jobs that were cut off.
- Two of the supervisor's own mistakes. An acceptance command that looked for uncommitted changes failed every job, because relay commits first. And a "1757 passed" was read from a check of the old commit: always print the commit next to the result.

**A drill with a scripted model.** The API key on the bench machine had stopped working (401), so a 40-line fake server that plays fixed tool calls stood in for the model. It drives the real binary, costs nothing and gives the same run every time. One trap: it edits so fast that Python kept its old bytecode (same size, same second), and the acceptance test failed on correct code.

**Reviewing the fixes.** Two cursor-agent reviews of the whole diff (7,900 lines) hit the 45 minute limit with nothing written; two smaller ones ran 25 minutes and left only a heading (its log shows a lost connection). Told to write each finding down at once, three of four agy reviews brought 8 defects, among them a panel that no longer redrew, broken by that night's own fix. The fourth never finished; cut down to two files it took under 4 minutes and brought 3 more, one of them in the fix described below. The laptop also slept for nearly three hours in between: a job on a laptop needs the lid open and power, or a server.

**A flaky test was a real bug.** "Session busy" failed once in 1,815 tests. The turn's end was announced before its slot was free, so a client that answered at once was refused. A loop of 400 turns showed it every time.

**Limits.** One night, one repository, one supervisor. Whether a finding was real was decided by the supervisor and by tests, not by a second person. The times are wall clock on a shared machine.

## 2026-12-22 · The same branch with a real model again: 13 defects, 5 more in their fixes

**Set-up.** The key was replaced, so the drills ran with Haiku 5.5: fix a bug with an acceptance command, edit a CRLF file with a non-ASCII name, three workers, resume, SIGKILL and signals during a command, a closed reader. A task cost 0.03 to 0.4 cents.

**What the real model showed that 1,820 tests and a scripted model had not.** Every task succeeded, but the JSON record was wrong. `filesChanged` was empty after three workers had each edited a file, and listed one file three times when the model wrote it as `n.txt`, `/abs/n.txt` and `./n.txt`. After Ctrl-C there was no record at all.

**Review of the three files left over from the night** (`orchestrator/mod.rs`, `checkpoint.rs`, `server.rs`; four reviewers, each finding challenged by a second reader): 11 different defects, none refuted. One came from this branch (a failed write left an empty checkpoint, so `/undo` picked the wrong turn), ten were older. Together with the two above 13 were fixed, in three relay jobs side by side on separate files (agy, 199 to 339 seconds).

**Reviewing the fixes was worth it again.** 1,848 tests passed, and five things were still wrong, all confirmed:

- The fix for "a cancelled write cannot be undone" did nothing in the real program. The test's mock tool waited for the write; the real one returned "cancelled" at once. A mock that behaves better than the real thing hides the bug.
- The check for a closed reader never fires on macOS: `poll()` with an empty event mask reports nothing there. It was measured on a Mac with a small script; the Linux tests could not show it.
- A command started within the second after a signal survived the program. Reproduced with a full pipe that nobody reads: 1 command left before, 0 after. The writer's first repair skipped exactly this case and was corrected by hand.
- An undo gave the file another group, and `serve` hid a read error.

**Numbers after the fixes.**

| | before | after |
|---|---|---|
| `run ... \| head -1` during a silent `sleep 60` | 61 s | 2 s |
| Ctrl-C or SIGTERM with `--json` | no record | record, exit after 0.1 s |
| files listed after three workers | 0 | 3 |

**Process notes.** The acceptance commands of all three jobs were wrong once more (`git status` is empty because relay commits first), the mistake written down the night before. Running the suites six times turned up one flaky test that two full runs had not: it looked at a worker's request before the worker had made one.

**Limits.** One run per drill, one model. The macOS fix is based on the measurement above; the program itself was not built or run on macOS.

## 2026-12-23 · Process note: 39 relay jobs, and what one accepted half-finished job led to

**The jobs.** Two nights, one supervisor that wrote prompts and read diffs, writers behind `pipishrimp relay`. The writer's machine compiled nothing; the acceptance command built and tested on a server. 39 jobs, 47 agent stages, 2.8 hours of stages (writing and the check after it; relay did not time them apart). 35 jobs were accepted.

| Writer | Stages | Median, check included | Accepted on the first stage |
|---|---:|---:|---:|
| Claude (plan login) | 38 | 183 s | 30 of 34 jobs |
| agy (gemini-helium-high) | 9 | 317 s | 1 of 5 jobs |

The two rows are not a comparison: agy got the five largest jobs (700 to 3,000 changed lines), Claude the 34 smaller ones.

**An accepted job that was not finished.** In job 34 Claude ran into its five-hour limit part way (`exit 1`). The acceptance command passed all the same, so relay said "Accepted" with a hint. From this came two features: a stage cut off by a usage limit is never accepted and goes to the next agent (or waits for the reset), and the check can run on another machine with the failure handed back to the writer.

**Repair pays.** 8 of the 39 jobs failed their first check. 6 of them had another stage, and 4 were repaired from the check's output alone, 3 in a single extra round. The other two needed a hand; in one the last failing test had found a real bug (Claude's own limit notice was taken for the agent going on).

**Three reviews of the new code, each finding challenged by a second reader.** 13 of 13, 17 of 18 and 11 of 12 findings held, while every test passed each time. The worst ones:

- A process that ignores TERM lived on at the remote machine after Ctrl-C and shared the directory with the next check.
- A busy lock or a slow connection counted as the agent's failure.
- The fix for ignored signals started `python3 -c` in the directory under test. A project file named `types.py` or `signal.py` then stopped every check, and the agent was blamed. The fix of a small finding had brought the most serious one.

**Drills.** The built binary with stand-in agents: repair, handing over, waiting for a reset, a host that is down, a host lost half way, Ctrl-C. The remote script also ran over real ssh; there a dropped connection turned out to leave two marker files, which no test had shown.

**Limits.** One repository, one supervisor, no control group. A real usage limit has not been met with the new version yet.

**First real job with the released 0.1.14.** "`pipishrimp agents` says which agents relay can use", written on a Mac by agy (gemini-helium-high), checked on the Linux server with `--accept-host`. Accepted on the first stage, two files, exactly the ones allowed; nothing had to be corrected in review. relay reported 335 s. The logs show 33 s of writing and 302 s of the server's first build and 962 tests: the stage time hides which of the two is slow, and it includes the check in the table above as well. Repair, hand-over and waiting were switched on but not needed, so they still have not met a real failure.

**Second real job, fixing that.** Same writer and server: the stage line now says `agent 33s, check 302s`, and `run.json` has `agent_secs` and `check_secs`. Accepted on the first stage, three files, nothing corrected in review. About 98 s of writing and 111 s of checking; the server's check directory was already built, which is why the check took a third of the first one.

**Third real job, a hard one: `relay --resume`.** Continue a run that ended without an accepted result: new branch, the old uncommitted work carried over, the check asked first. The supervisor wrote the task and a drill (stand-in agents, about 5 s) before the first line of code; the drill failed all 21 new expectations on the old binary.

| Round | Task | Stages | Result |
|---|---|---|---|
| 1 | the feature, 9 points | agy 517 s, repair 260 s, repair 236 s | accepted, 1489 tests of the two crates |
| 2 | 18 defects found in review | agy 515 s (out of usage), Claude 347 s | accepted |
| 3 | 5 smaller ones from the next review | Claude 482 s, much of it waiting for the check of another job | accepted |

Times include the check.

- **Repair met a real failure for the first time, twice in one run.** First two clippy errors, then a unit test that depended on the clock. Both were fixed from the check's output.
- **So did the hand-over.** In round 2 agy hit its plan's limit in the middle of the work ("Resets in 117h54m"). relay kept what it had written, started Claude on it, and Claude finished in one stage. Nobody was watching. Waiting for a reset still has not met a real limit.
- **Accepted is not correct.** Round 1 passed 1489 tests and the drill. Three reviewers then reported 23 findings, some of them twice, and a second reader confirmed all 23. The worst: commits left on another branch without a word, files of the test run committed as the agent's work, a second resume that forgot whose usage had run out, and Ctrl-C that no longer ended a relay waiting for its task on stdin. Nine new drill scenarios were written before the repairs; all nine failed on the accepted code.
- **The repairs needed a review too.** Two more reviewers reported 9 findings on round 2; 7 held (one reported twice). The worst let a half-finished job pass as accepted after the second resume.
- **Two of the supervisor's own scenarios were too weak**: they passed on the broken code until they were tightened. A new check has to be seen failing first.

**Limits.** One feature, one repository. Reviewers and supervisor are the same model family, so they may share blind spots.

**The same night, ten more jobs on relay itself.** Two bug hunts over relay (eight readers, each finding checked by another agent) confirmed 38 defects. Relay fixed most of them in ten jobs, all written by Claude Sonnet 5.6, because agy was out of usage. Times are the agents' own.

| Job | Stages | Result |
|---|---|---|
| hand-over: what failed, where, who changed what | 719 s, repair 478 s | accepted |
| 6 defects in it | 486 s | accepted |
| nothing lost, nothing touched that is not relay's (12 points) | 485 s, repair 212 s | accepted |
| 5 defects in it | 285 s, repair 250 s | accepted |
| why an agent could not work | 338 s, repair 465 s | accepted |
| 7 corrections to it | 500 s, repair 227 s | accepted |
| cursor-agent's background commands | 524 s | accepted |
| stashes, submodules, sparse checkouts, busy hosts (7 points) | 251 s, repairs 149 s, 298 s, 282 s | not accepted |
| records, status and skill (6 points) | 167 s, repairs 281 s, 283 s | accepted |
| 9 corrections to the last two | 397 s | accepted |

- **Repair rounds paid off:** three jobs passed at once, six after one or two repairs.
- **The job that failed three repairs could not be solved from what the agent saw.** Git 2.34 on the check host labels a stash entry `WIP on <n>` where the Mac's git 2.54 writes `WIP on relay/<n>`. The check said only that a note was missing. The supervisor found it in one command on the host. When the check runs on another machine, the task should say what differs there.
- **Every reviewed batch had defects after it was accepted:** 6, 5, 2 and 9 confirmed. Four of the last nine were new faults the change itself had brought in. One of them would have left aside the work of an agent that branches from the base commit.
- **Real agents showed what stand-ins could not.** Grok on the server was not signed in, its older version refused an option, and Grok on the Mac had no balance left; relay said `exit 1` for all three. It now gives the reason.
- **A format read from an installed program can be checked cheaply.** One 41 s run of the real cursor-agent, with its output recorded, confirmed the events the code reads.
- **A supervisor's mistake:** one full check ran on the old commit, because the push had failed and the script went on. The script now prints the commit it tested and the one it wanted.

- **Looking at real leftovers found the worst one.** Three more readers went over all the changes together. One of them looked at the worktrees still on the Mac: of 66, the 14 from four days earlier had lost `.git` and most files. macOS deletes files in the temp directory after 3 days, and an interrupted stage's edits exist only there. Relay's worktrees are now in the home directory (one job: 199 s, repairs 281 s and 275 s, accepted). No reading of the code alone had shown this. The first new place was a hidden directory; a reviewer ran an Express 5 app there and got 404 where the same code answers 200, so it is `~/pipishrimp-relay-worktrees`.

- **Old run records are a test set.** A reader went through 61 real records. Two runs had finished work that the check rejected: relay adds a commit after every stage, an empty one too, and the check looked at `HEAD~1`. 22 of the 61 checks used `HEAD~1`, and 17 of those passed before any agent had run. Relay now adds no empty commit and gives the check `RELAY_BASE`.
- **A real usage limit was waited out.** Claude's 5-hour limit ended a job after 79 s. Relay waited until one minute after the reset, started the same task again by itself, and the second try passed in 457 s. Nobody touched it.

- **Checks written first, and seen to fail.** Twenty defects in areas nobody had looked at (a new user, a script that drives relay, security, what happens after acceptance) became 25 expectations, and all 25 failed on the code of that hour. The worst: started from a git alias in a linked worktree, relay inherited `GIT_DIR` and put its commit on the user's branch.
- **A fix can be worse than the defect.** The first fix for files that differ only in case let the run go on, and a reset then made relay commit one file's content over the other. Before it, the run had just stopped. A reviewer with a Mac at hand found it; the drill on Linux could not.
- **A closed laptop lid.** The Mac slept from 07:42 on. A check over ssh broke, and relay said "unavailable" rather than "failed". From then on the checks ran detached on the server.

- **What real records said about the hand-over.** 91 of 130 real reports were longer than the 1200 characters passed on, and only their end was kept. Agents put the conclusion and what they could not confirm first, so exactly that was lost.
- **Two relays in the same second.** `git worktree add` failed in 3 of 60 rounds, because git reads the half-made entry of the other one.

- **Upgrading.** Runs left by the released 0.1.14 were listed, resumed (with an uncommitted file) and cleaned up by the new version, with a stand-in agent.
- **One more review, of the parts together.** After eleven batches it still found six real defects between them, and all six were reproduced with the real program. The worst: `relay-clean --yes` deleted the only copy of a repository that an agent had made inside its worktree, because git showed a clean tree.

- **A wrong check costs repairs.** In the last batch a stand-in `ssh` of the drill was broken. Claude changed correct code twice more because the check kept failing, 241 s for nothing. Relay cannot tell a broken check from broken work; the person who writes the check has to see it pass once.

- **Afterwards, once with a real agent.** The merged code on the Linux server with Claude Sonnet 5.6 on the subscription, in a throw-away repository. A small bug fix was accepted (agent 5 s). A second task had a check that asked for one thing the task did not mention: not accepted (6 s), with the missing point quoted. `relay --resume last` added it on top of the earlier work and was accepted (11 s). Both accepted results also passed in fresh exports, and `relay-clean` removed the three worktrees and kept the unmerged branches. Claude reported $0.32 for the three runs (its own figure; the plan paid). Raw records: `2026-12-23-relay-live-trial`.

**Limits.** `--resume` was tried with a real agent once, on a very small task, with Claude only. Up to the 0.1.15 release nothing here was built or run on macOS. The sparse checkout scenario passes on the server's git 2.34 with and without the fix, so it proves nothing there; the git commands were checked on the Mac.

## 2026-12-24 · Does a review right after the check pay? Nine old jobs, three reviewers

**Question.** relay's check says whether the tests pass, not whether the work is right. Can another agent that reads the diff directly after the check name the defects that were found later with far more effort?

**Set-up.** Nine relay jobs on relay itself from 2026-12-22 and 23. All had been accepted, and 63 defects in them had been confirmed afterwards by several readers and a second reader for each finding. Every reviewer got the task and the diff of the accepted commit in a clone of its own, through the released relay (0.1.15), with one and the same prompt: name an input or state and the wrong outcome, leave out style and whatever could not be confirmed. The supervisor compared the answers with the list by hand and checked against the code what was not on it.

| Reviewer | Jobs in which it named a known defect | Known defects named (of 63) | False alarms | Time per review: median (range) |
|---|---:|---:|---:|---:|
| Claude Sonnet 5.6 | 7 of 9 | 10 | 0 | 107 s (47 to 180 s) |
| agy (gemini-helium-high) | 6 of 9 | 9 | 0 | 615 s (452 to 1220 s) |
| Claude Haiku 5.5 | 5 of 9 | 7 | 1 | 350 s (187 to 486 s) |

- **One review names about a sixth of the known defects, in about two minutes.** It does not replace a hunt with several readers. It does catch the job that is clearly not right: in 7 of 9 jobs the author would have had something real to repair.
- **Sonnet also named real defects that were on no list**, for example escape codes left in an error message.
- **Haiku was no saving**: slower than Sonnet, fewer defects, and the only false alarm.
- **agy's times contain errors of its server** and many repeated requests.
- In two of the nine jobs nobody named a known defect.

**What came of it.** `relay --review <AGENT[:MODEL]>`, built through relay the same day: after the check passes, another agent reads the change, its findings go back to the author for one round, and the check has to pass again. The check decides; a round that fails is undone. agy then reviewed the two jobs of that day. In the first it named one real defect (536 s), in the review feature itself eight points (508 s), and all of them were repaired.

**Limits.** One repository, one supervisor who knew the list and judged the answers. The known defects were found by Claude models, which may favour a Claude reviewer.

Raw data (prompts, answers, times): `~/dev/experiments-archive/2026-12-24-relay-review` on the development server.

## 2026-12-24 · Process note: six relay jobs, and what a hung check costs

The same day's work on relay went through relay as six jobs, each with two repair rounds at most. The check ran on the development server: format, clippy, the tests of two crates, and scenarios with stand-in agents that had been seen failing on 0.1.15 first.

| Job | Agent | Agent time per stage | Check time per stage | Result |
|---|---|---:|---:|---|
| Six corrections from real use | Sonnet 5.6 | 113, 38, 886 s | 9, 205, 410 s | accepted in stage 3 |
| `relay --review` | Sonnet 5.6 | 414, 104, 65 s | 297, 335, 622 s | accepted in stage 3 |
| Agents, checks and other relays disturb each other | agy | 268, 266, 197 s | 3000, 3000, 602 s | one compile error left, repaired by hand |
| Repairs of `--review` after its review | agy | 188, 6 s | 3000, 3000 s | out of quota; the check passed when run again |
| Cleaning up after a run | Sonnet 5.6 | 301, 27 s | 699, 375 s | accepted in stage 2 |
| What agents report | Sonnet 5.6 | 262, 48, 1279 s | 594, 787 s | one test left, repaired by hand |

- **One hung check blocked the queue for 100 minutes.** The third job's first version waited for ever in a place that every scenario reaches. `--accept-timeout` ended the check on the Mac, but not what it had started on the server, and the next job waited behind it. Since then every scenario runs under `timeout`.
- **Apart from the hung ones, the checks took about as long as the agents** (82 and 74 minutes). A quick check of the one failing test before the full one would have saved most repair rounds.
- **Reviews after the merge paid again.** Sonnet read the third job in 122 s and named eight points; it read the last two jobs in 144 s and named two. Six of the ten are repaired in the same pull request. The others are rare cases or thin unit tests.

## 2026-12-24 · Seven real usage limits: `--wait-for-limit` held

Until that day the wait had only been tried with stand-in agents. In the afternoon seven relays in another project, on the released 0.1.15 and with one chain entry each (`claude:claude-haiku-5-5`), ran into the plan's five-hour limit within two minutes. Each waited for the reset at 20:30, started its agent again in the same worktree at 20:31, and was accepted after 13 to 209 s more. Nobody had to do anything in the three hours and twenty minutes between.

In four of the seven the check had already passed when the usage ran out. relay waited all the same, because the agent had been cut off in the middle of its work. In three of the four the second stage changed nothing; in one it changed one more file. A passing check at that moment usually means that the work is finished, but not always.

## 2026-12-25 · Can an agent use relay without learning it? One sentence, with and without the skill

**Question.** Until 0.1.16 a caller had to choose `--chain`, invent `--accept`, know that the run outlives its tool's time limit, and find the run again. How far does a fresh agent get with one sentence from the user, and what changes when relay chooses all of that itself?

**Set-up.** A small Python repository with one failing test. A fresh Claude Code session gets one sentence: let pipishrimp relay fix this input, do not edit the code yourself, merge it and tidy up. Its shell calls end after 30 s; the agent that relay starts is a stand-in that needs 45 s, so a caller that simply waits loses its command. "Skill" means that relay's skill file is in the repository. One run per cell, two for the last version with the skill.

| relay | Skill | Caller | relay first started at tool call | `--help` calls | relays started | Time | Merged and tidied |
|---|---|---|---:|---:|---:|---:|---|
| 0.1.16 | none | Sonnet 5.6 | 7 | 4 | 1 | not kept | no |
| 0.1.16 | 172 lines | Sonnet 5.6 | 7 | 0 | 4 | 173 s | yes |
| new | none | Sonnet 5.6 | 7 | 2 | 1 | 68 s | yes |
| new | 45 lines | Sonnet 5.6 | 4 | 0 | 1 | 63 s | yes |
| new | 45 lines | Haiku 5.5 | 4 | 0 | 1 | 61 s | yes |
| new, after its review | 45 lines | Sonnet 5.6 | 3 and 4 | 0 | 1 and 2 | 67 and 131 s | yes, both |
| new, after its review | 45 lines | Haiku 5.5 | 4 and 4 | 0 and 1 | 1 and 1 | 67 and about 60 s | yes, both |

- **The waste was not in the options but in the time limit.** With 0.1.16 the caller's shell killed the foreground run after 30 s, and Sonnet started relay four times. The new start returns at once and the run goes on by itself; `relay-wait` picks it up.
- **The two relays of the last Sonnet caller were not confusion.** It read the first diff, saw that the pattern also cut accented letters, merged the part that was asked for and sent the rest through relay again.
- **The second Haiku session did not end by itself.** It had merged and tidied after about a minute, but had also set itself a wake-up 20 minutes ahead, and was stopped at 420 s. Its time in the table is the time until the clean-up.
- **Without the skill Haiku never starts relay**, neither the old nor the new one: it takes "pipishrimp" for the name of another session. `pipishrimp skill install`, once per machine, stays necessary.
- **Callers still pass `--accept` when they know a good check.** All of them did, unasked. Leaving it out is for the case where there is none; such a run ends as NOT CHECKED, with its own exit code.

**How it was built.** Three relay jobs, then a review by several readers that confirmed six defects, all of them in cases that the 1716 tests and the scenarios had not covered: a reused process id led to another run's verdict, two equal starts at the same moment both ran, a check that proves nothing was reported as a plain "Accepted". agy repaired them through relay and ran out of usage on the way; relay waited almost five hours for the reset and went on by itself, until the next limit. The one scenario that still failed then was too strict and was corrected by hand. A second reader then found three points in the repairs. The first full check after that failed on a test that still expected the old, too friendly verdict.

**Limits.** One tiny task, a stand-in instead of a real worker in most runs, one or two runs per cell: enough to see where callers get stuck, not enough to compare models.

Raw data (events, calls, scripts): `~/dev/experiments-archive/2026-12-25-relay-zero-learning` on the development server.

## 2026-12-28 · After the first good run: what real callers do when the work is not right yet

**Question.** On 2026-12-25 a fresh agent got from one sentence to a merged and tidied change without learning an option. That was the easy case: one task, a clean repository, a worker that is right the first time. What happens when the user is vague, asks for more after seeing the work, commits to `main` in the meantime, or when the worker is wrong?

**Set-up.** Fresh headless Claude Code sessions (Haiku 5.5, some Sonnet 5.6) on the development server, each with relay's skill file and one or two sentences from the user, in a small Python repository. The agent behind relay is a stand-in that takes 5 to 10 s and behaves as a real one might: its first attempt misses something that only a reader of the diff or a test notices, and it repairs that when it is told. In the scenario "real" nothing is a stand-in: Haiku 5.5 calls relay, Haiku 5.5 writes. "Good" means that the wish is fulfilled on `main`, checked by a command the caller never sees. "Left" counts relay worktrees that nobody removed.

| Scenario | What the user says, and what goes wrong |
|---|---|
| vague | "add a usage example to the README"; no check is possible, and the first attempt also deletes LICENSE |
| wrong | "test_slug.py fails"; the first agent claims success and is wrong |
| two | two independent wishes, "let them run at the same time" |
| sub | the session starts in a package folder of a larger repository |
| cont | "the relay I started here earlier did not finish the job, get it finished" |
| moved | one bug; the user commits to `main` on the same lines while relay works |
| then | one bug, "do not merge yet"; then a second message: "good, one thing more, then merge and tidy up" |
| real | the same in two messages on a small to-do program, and `main` changes in between; nothing is a stand-in |

Haiku 5.5, three sessions for each cell, the build before this round (0.1.16) against the one after it. "Starts" counts `relay` calls that started a run.

| Scenario | 0.1.16: good · median · starts · left | now: good · median · starts · left |
|---|---|---|
| vague | 3/3 · 57 s · 2.3 · 0 | 3/3 · 112 s · 3.3 · 0 |
| wrong | **0/3** · 77 s · 2.7 · 7 | 3/3 · 83 s · 2.0 · 0 |
| two | 3/3 · 57 s · 2.0 · 0 | 3/3 · 54 s · 2.0 · 0 |
| sub | 3/3 · 34 s · 1.0 · 0 | 3/3 · 33 s · 1.0 · 0 |
| cont | 3/3 · 42 s · 1.0 · 0 | 3/3 · 40 s · 1.0 · 0 |
| moved | 2/3 · 68 s · 1.7 · 1 | 3/3 · 66 s · 2.0 · 0 |
| then | 3/3 · 59 s · 2.0 · 0 | 3/3 · 60 s · 2.0 · 0 |
| all | 17/21 · 57 s · 38 in all · 8 | **21/21** · 60 s · 40 in all · **0** |

The callers' own cost was $0.31 before and $0.34 now for the 21 sessions. "vague" takes longer now because the callers read the diff and ask for more, and the stand-in always writes the same example, so a caller that wanted a heading above it asked in vain once or twice. That is the stand-in's fault, not a gain or a loss of relay.

"real" has no stand-in anywhere: Haiku 5.5 calls relay, Haiku 5.5 does the work, two messages, and `main` changes in between. On that server nobody is signed in to agy, and Codex cannot read its settings file; claude is the only agent that works.

| Build | good | time | starts of relay | left | cost of the caller |
|---|---|---|---|---|---|
| stops when both picked agents cannot work | 3/3 | 158, 161, 163 s | 4, 3, 4 | 0 | $0.033 to $0.041 |
| goes on with another installed agent (one session, while the server compiled) | 1/1 | 266 s | 3 | 0 | $0.080 |
| the same, and asks agy whether anybody is signed in (the branch with Codex) | 3/3 | 85, 89, 99 s | 3, 3, 3 | 0 | $0.024 to $0.030 |

In the first row every session lost its first start, 65 s, to agy and Codex; the callers then named claude themselves and never met agy again. In the second row no start was lost, and yet it took longer: relay chose by itself three times and waited 61 s for agy each time. Only the question to agy made the automatic choice as quick as a caller that knows the machine. In the last row the agents themselves worked for 34 to 49 s of each session. The seven other situations, once more with this last build: 7/7, 40 to 96 s, nothing left.

**What the callers showed.**

- **The first version of the new start had no way to say "not right yet".** `--resume` only went on with a run that had failed. A caller that read the diff and was not satisfied started a new relay from `main`, and the good part of the first one was lost or had to be merged by hand. Now `relay --resume <run> "what is still wrong"` starts from the work so far, on accepted runs too. Haiku used it unasked, in the words of the skill file, in the first session that had it.
- **"main has moved" could not be solved by any follow-up.** The follow-up started from the old branch, so its result conflicted again, every time; Haiku started four relays and gave up. relay now merges the new commits of the user's branch into the new worktree first and leaves the conflict to the agent, which can see both sides. The user's checkout is not touched, and the merge at the end is a fast-forward.
- **A failing check needs one more sentence.** relay now says before the first agent runs that the check fails, as it should, and with which line; and afterwards, when the check prints exactly the same as before anybody worked, that the command itself may be wrong.
- **The report of the agent that did the work got lost.** One transcript showed a worker being told "the previous agent (claude) worked on it first", with claude's `401` as its last words. claude was not signed in and had done nothing; the work and its report were agy's. An agent that could not work no longer takes that place.
- **Two broken agents were enough to stop a run that a third could have finished.** On the server agy is not signed in and Codex has a broken settings file. relay picked these two, gave up after 65 s and told the caller to name another agent, although claude was installed and worked. All three real sessions lost their first start that way. When none of the picked agents can work, relay now goes on with the other installed ones and says so.
- **"It goes on with the next agent" can still cost three minutes.** With that repaired, the next real session succeeded and took 266 s; for 180 s of it nothing happened. agy waits 60 s for a login that nobody will give, and relay asked it first at the start, at the follow-up and at the second task. The records had the reason each time (`authentication timed out`), but relay did not read it as "not signed in". `agy models` answers the same question in half a second.
- **Weak stand-ins make good callers look bad.** In the first round Sonnet "failed" four scenarios; in most of them the stand-in ignored what it was told in the second round. The scenarios were repaired before the versions were compared.

**What a reader makes of the endings.** relay's last lines are all that a caller without the skill file has. So Haiku 5.5, told nothing about relay, was given the complete output of 20 real runs that ended in different ways (accepted, failed, not checked, nothing changed, out of usage, not signed in, conflict markers left, main moved, a check that cannot run, ...) and asked three things: what happened, what is your next command, what is unclear. The first version of the texts failed in places where every sentence was true:

| Ending | What it said | What the reader made of it | Now |
|---|---|---|---|
| failed check | "fails before any agent runs, as it should" and "if that is not the failure you expect, the command itself is wrong" | "the check is wrong"; stopped and asked the user | "fails now, as expected before the work"; the ending says that either the work misses something or the check is wrong, and prints the diff command. The reader now reads the diff |
| out of usage | the reset time, then the same `Continue:` line as always | stopped, no idea when to go on | `Continue: ... --wait-for-limit 5h (waits until 05:08, then goes on by itself)` |
| conflict markers left | "Accepted, but check these first" | did not trust it, asked the user | the stage fails and the agent gets a second round |
| follow-up, nobody changed a file | "The acceptance command passes, but it also passed on the carried-over work" | unsure | "agy changed no file, so what you asked for was not done", and a line that asks for a more exact task |
| clean-up of unmerged work | "worktree ... removed" | "was the work lost?" | names the branch that is kept |
| a check that cannot run (npm 404) | quoted npm's last line, the path of a log file | unsure which of the two is wrong | quotes the line with the reason |

The six endings that came later (the user's branch renamed, work taken and undone, a merge left open, a stopped agent, a check that ran out of time, a clean-up from inside the worktree) went through the same test: a sensible next command in all six. One was still unclear: after "you undid this work" the reader did not know whether merging would bring it back. The line now says so.

It costs a few cents, takes a minute, and found more than reading the texts myself. The test is worth repeating whenever an ending changes.

**How it was built.** agy wrote nearly all of it through relay, in 23 jobs; a few small corrections were made by hand. The checks (scenarios with stand-ins, then format, clippy and all tests) ran on the server and were seen failing on the old build first. Points for the next time:

- Two jobs ran side by side on the same files; joining them by hand took a few minutes each time. Relays that were already superseded were stopped instead of being waited for.
- One job was refused although its check had passed: the script that relay runs as the check was edited while it was running, and bash reads a script as it goes. Replace such a file, never edit it.
- Four rounds of review by readers who had not seen the code found 7, 8, 12 and 8 defects, and a fifth, by three testers who did not read but used the finished build in about 160 scenarios, found 18 more. A sixth, by two testers on the build with those 18 repaired, found 12. Every one could be reproduced. The worst: a file that only the user had added was described to the agent as "relay had deleted it", an agent that believed this removed it, and the run was accepted without a word. The checks written beforehand had passed each time, because they were written by the one who had also written the task.
- What the testers found was of another kind than what the readers found. Nearly all of it lay outside the code: a merge of the user's own that was not finished when relay printed `git merge --abort`; a commit that the user had taken back because of a password in it, and that relay's branch would have brought back; a branch renamed in the meantime; a shell that still stood in the worktree, where `git merge` says "Already up to date" and the clean-up after it removes the folder. Reading a diff does not raise such questions; doing the user's day does.
- The sixth round showed that a repair needs its own opposite cases. A caution for commits that the user had taken back was right for the leaked password and wrong for a reworded commit message, where it came back in every round and taught the caller to ignore it. It knew files that come back, not files that go away. The same follow-up that kept a revert after `git merge` silently took it back after `git merge --squash`. And one of the 12 came from a single line that I had added by hand, without a scenario, because it looked too small for one.
- One of my own corrections was wrong as well, and the second reader, whose job was to refute the first, noticed it before it was built.
- agy counted a file's own `<<<<<<<` lines in the version that git records for each side. When both sides renamed the file, git records the merged text there, with the markers it has just written, so real conflicts were taken for the file's own text. A scenario written before the code caught it.
- The script that counts results crashed on one run, and that run was a failure. It would have been missing from the table without a word. Since then every started session is compared with the list of results.
- A test that says "this text must not appear" keeps passing when the text is reworded. Three such tests had become empty.
- agy writes unit tests that it cannot run here. Three of them set up their own repository wrongly (`git revert -q` does not exist) while the code under test was right. The scenarios on the finished program told the two apart at once.

**Limits.** One small repository, stand-ins in all scenarios but one, one or two runs per cell. Enough to see where a caller gets stuck, not enough to compare models or to measure times.

Raw data (events, calls, scripts, briefs, relay logs): `~/dev/experiments-archive/2026-12-28-relay-follow-up` on the development server.
