# `pipishrimp research`: improve until it plateaus

An autonomous loop for things you can measure: tuning a training run, fine-tuning a model, speeding up a
benchmark. You decide the goal and the metric (usually by chatting), then the loop tries approach after approach
until nothing helps any more. It is small on purpose: the CLI only keeps the state; the agent does the thinking.

## 1. Plan it (chat)

```bash
cd my-repo        # a git repository
pipishrimp        # then type /research
```

`/research` makes the agent read the project (README, code, the papers or notes you point it to), ask what it
cannot infer (goal, how to measure, what is out of bounds, when to stop) and, once you both agree there is
enough, write `.pipishrimp/research/brief.json`. You can also write it yourself (`pipishrimp research init`
creates a template):

```json
{
  "goal": "raise validation accuracy of the classifier",
  "evalCmd": "python eval.py",
  "metricPrefix": "METRIC",
  "direction": "max",
  "minDelta": 0.001,
  "patience": 5,
  "maxExperiments": 50,
  "evalTimeoutSecs": 1800,
  "agentTimeoutSecs": 3600,
  "notes": "only touch train.py and config/*.yaml; the paper suggests label smoothing and cosine decay",
  "model": null
}
```

`evalCmd` runs one evaluation and must print a line `METRIC: <number>` (the last one wins).
`notes` is the only context the experiment agents get, so put everything they need there.

## 2. Run it

In the chat: `/research run` (runs in the background while you keep chatting; its output streams into the
transcript), `/research status` for the log, `/research stop` to stop (the experiment in progress is discarded, nothing is left behind). Quitting the chat stops it too.

Or from a shell:

```bash
pipishrimp research run            # Ctrl-C stops; the experiment in progress is discarded
pipishrimp research status         # the log
pipishrimp research run --model claude-haiku-5-5   # cheaper experiment agents for long runs
```

1. The baseline is measured once on `HEAD`.
2. Each experiment gets a **fresh git worktree** (branch `research/exp-N`) off the best version so far. The agent
   makes one focused change; it is told what was already tried and how that went. It never sees its own result:
   the CLI runs `evalCmd` itself, and the next experiment is shown the tail of that eval's output (losses,
   warnings, errors), not just the number.
3. Better than the best by more than `minDelta` -> the branch is kept and becomes the new base. Otherwise the
   worktree and branch are deleted and the next experiment starts again from the best version.
4. Stops at `patience` experiments in a row without improvement (the plateau), at `maxExperiments`, or on Ctrl-C. `maxExperiments` counts the experiments in the current log, so those run for another metric do not use it up. An interrupted experiment is not logged and does not count toward patience. An agent step or eval that exceeds `agentTimeoutSecs` / `evalTimeoutSecs` is killed (with everything it started) and counts as a failed experiment. A stopped agent first gets SIGTERM and about 2 seconds to end the commands it is running, then SIGKILL. What an eval leaves running in the background (a server under test) is stopped when the eval ends, so it cannot be measured by the next one.

Your checkout is never touched (experiments branch from the last commit; uncommitted changes are not included,
and you get a note if there are any, untracked files included: commit what the eval needs). State is in `.pipishrimp/research/` (kept out of `git status` through
`.git/info/exclude`) and runs are resumable: run it again and it continues from the log, keeping the best so far.
When it stops, review the best branch and merge it: `git merge research/exp-N`.

If you change `evalCmd`, `metricPrefix` or `direction`, old metrics no longer compare: the next run renames the log to
`log-<time>.jsonl` once the new baseline has given a number (until then the log stays). Going back to an earlier
combination restores its log. A new `goal` keeps the best and restarts the patience count.

Experiments run as `pipishrimp run --permission-mode allow-all` inside the worktree, so the usual rules apply:
destructive calls (`rm`, force pushes...) are refused there because nobody can confirm them.
