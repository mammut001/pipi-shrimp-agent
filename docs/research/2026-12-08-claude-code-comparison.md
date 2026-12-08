# pipishrimp vs Claude Code on hard real-bug tasks (2026-12-08)

`tools/bench/bench.py --real hard.jsonl --hidden-tests --agents pipishrimp,claude`: 21 bug-fix commits mined from
boltons, more-itertools, sqlparse, click, jinja, marshmallow and attrs (`mine.py --max-files 3 --min-lines 8
--max-lines 150`). The agent sees only the commit message as the issue and a command for the whole tests directory;
the commit's own tests are put back afterwards and graded. No acceptance command for either agent. Claude Code 2.1.325
ran `claude -p` on the owner's login with user settings, MCP, slash commands and Chrome off; its requests and cost are
its own report (`num_turns`, `total_cost_usd`).

| run set | passed | requests | $/run | mean s | thinking tokens |
|---|---|---|---|---|---|
| Haiku 5.5, pipishrimp (2 reps) | 27/42 | 11.6 | 0.0115 | 97 | |
| Haiku 5.5, Claude Code (2 reps) | 27/42 | 15.5 | 0.0222 | 81 | |
| Sonnet 5.5, pipishrimp, default effort (high) | 13/21 | 9.1 | 0.105 | 73 | 4,098 |
| Sonnet 5.5, pipishrimp, `PIPISHRIMP_EFFORT=medium` | 13/21 | 7.1 | 0.054 | 29 | 1,093 |
| Sonnet 5.5, Claude Code | 12/21 | 7.6 | 0.107 | 32 | 540 |

The Haiku round and the default-effort Sonnet round overlapped (up to 6 runs at once), so their times are inflated
for both agents alike. One rep on Sonnet: differences of one task are noise.

## Task validity

Of the 9 tasks pipishrimp failed at least once, a per-task diagnosis (reviewer per task, every claim checked against
the run files) found three not solvable from the issue text as graded (boltons-6270b5e, boltons-f387b64,
click-f67c2bb: hidden tests pin unstated APIs or reverse a visible test), three only partly (click-fc518e4,
boltons-1e6c795, marshmallow-f07eadc) and attrs-6fda0a4 noisy (its two passes were accidental). Pass rate on this set
therefore understates both agents; per-test scoring or rewritten issue text is the next bench improvement.

## Where each agent wins

- Claude Code always ships an edit in a headless run; pipishrimp-Haiku twice ended with an empty diff and a question
  to a user who cannot answer (marshmallow-f07eadc, click-f67c2bb). That decided the Haiku tie on these tasks.
- pipishrimp-Haiku reproduces before editing and corrects itself from its probes; it had the best run on three tasks
  nobody passed (boltons-1e6c795, boltons-f387b64, click-fc518e4 6/8 vs Claude Code's best 4/8).
- pipishrimp-Sonnet at default effort thought 7.6x as much and ground on tasks it could not reproduce (click-f67c2bb:
  35 requests, 545 s, a `find /` and `pip download` among them). Effort medium removes most of that at no measured
  cost in passes.
- Most failures were early stops at "visible suite green" with budget left, often while the answer itself admitted a
  gap, not grinding.

## Ranked harness fixes (evidence in the diagnosis run)

1. Sonnet 5.5 default effort medium (measured above).
2. Headless runs ship a change: no empty diff or question to nobody; one continuation turn asking for the most
   plausible fix consistent with repo precedent.
3. Bug-fix rules: change only the behaviour the issue names; when replacing code, diff old vs new outputs on edge
   inputs (sqlparse: every run that did passed, every run that did not failed).
4. After changing a contract, sweep its callers and readers (attrs: all four failing runs never opened the caller).
5. Final-answer gate on self-admitted gaps ("the hidden test may...", "did not run"): one targeted extra turn.
6. Confine searches to the workspace (`find /`, `grep -r /`, `pip download` of the project), per-session TMPDIR.
7. Reproduce before editing, keep every repro, rerun them before finishing; a suite that was green before the edit
   does not verify the fix.
8. Multi-item issues get a keyword-grounded checklist.
9. cwd and shell-made edits visible in results; the final summary must match the real diff.
10. Refusals name the refused segment; `git stash` / `checkout -- .` / `reset --hard` / `clean` count as destructive.
11. edit_file and lint hygiene; 12. environment facts (BSD sed, no GNU timeout) and a test baseline before editing.

## What happened when the fixes were built (same day)

Fixes 1, 2, 3, 4, 5, 6 and 10 (above) were built and reviewed, then measured before/after on the same 21 tasks,
both binaries running side by side (Haiku 105 runs per side, Sonnet 42), paired by task:

| | before | after | after - before |
|---|---|---|---|
| Haiku pass rate | 64.8% | 62.9% | -1.9 pp (95% CI -4.8 to 0) |
| Haiku $/run, median time | 0.0114, 32 s | 0.0130, 50 s | +14%, +58% |
| Sonnet pass rate | 61.9% | 61.9% | 0 (95% CI +-9.5) |
| Sonnet $/run | 0.058 | 0.067 | +16% |

The targeted behaviours did change (Haiku: final answers asking the user 3 -> 0, runs with no edit 4 -> 1, all
`find /` refused instead of running up to 300 s), but the remaining failures are on tasks where the change it now
makes is still the wrong one. The added working rules (fixes 3, 4, 7, 8) and the admitted-gap reminder (5) add
steps without moving the pass rate, so they were taken out again. Kept: effort as a setting with Sonnet 5.5 at
medium (measured), the unattended line and nudge (rarely fires, removes questions nobody can answer), confinement of
whole-disk searches, `git stash` as destructive and refusals that name the refused segment.

Lesson: on this task set, harness prompt rules derived from failure transcripts did not transfer into passes; a
change needs a before/after run of this size (one rep per task cannot tell 2 pp apart) before it ships.
