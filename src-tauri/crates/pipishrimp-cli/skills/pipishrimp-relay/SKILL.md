---
name: pipishrimp-relay
description: >-
  Hand a coding task to other coding agents (agy, cursor-agent, claude, grok) through `pipishrimp relay`, which runs
  them one after another in a throwaway git worktree, checks the result with a command you give it after every stage,
  and hands a failure to the next agent. Use when the user asks to "let agy / cursor-agent / grok write it", to
  delegate implementation, to run a task unattended, or to try a task on several agents. You write the prompt and the
  acceptance command, then review the diff and run the real tests yourself.
---

<!-- pipishrimp-managed: this file is installed and replaced by `pipishrimp skill install` -->

# pipishrimp relay

`pipishrimp relay` needs no API key of its own: the agents it starts use their own logins and plans.

## Before you start
1. `pipishrimp --version` (this skill matches 0.1.16 and later) and `pipishrimp agents` (which agents are installed
   here).
2. The agents must be installed and signed in on this machine. relay only drives agents with checked unattended
   flags: `agy`, `cursor-agent`, `claude`, and `grok` (SuperGrok / xAI login). relay does not pass
   `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` or `CLAUDE_CODE_OAUTH_TOKEN` on: `claude` needs its own saved login.
3. Work from a git checkout. relay starts from the **last commit**: uncommitted changes are not carried over.

## Run one task
```bash
cd <git checkout>
pipishrimp relay - --chain agy,grok:grok-4.7 --repair 2 --stage-timeout 2400 \
  --accept '<shell command that exits 0 when the work is right>' < prompt.md > relay.log 2>&1
```
Run it in the background. When this machine cannot build the project, add `--accept-host` (**Remote checks**). `claude`,
`agy`, `cursor-agent` and `grok` print one JSON event per line while they work, so a live run shows what the agent is
doing. `pipishrimp relay-status` (a run id, or none for every current relay; `--json`) shows what each agent is doing,
how long it has been quiet, and files changed so far (`--here`: only this repository's runs). After the agent stops,
status says "checking the result" while relay commits and runs `--accept`. relay makes its own worktree and branch
`relay/<n>` (the run id is `relay-<n>`, the branch `relay/<n>`), runs each agent in turn, runs `--accept` after every
stage, and commits what the agent left. Your own branch is never touched. Worktrees are in
`~/pipishrimp-relay-worktrees/` (`$PIPI_SHRIMP_DATA_DIR/relay-worktrees/` when that is set) and take disk space until
removed (`relay-clean`, or `git worktree remove`). The log ends with
`Accepted. Review: git diff <base>..<branch>` and `Keep it: git merge <branch>`, or `Accepted, but check these first:`
when the pass needs a look (below).

- **Prompt:** say what to change and where, what must not change, and "do not commit, work only in the current
  directory" (relay commits). Tell the agent that nobody can approve commands: avoid `rm -rf`, temp directories
  and anything outside the worktree. Tasks over 100,000 bytes are refused.
- **`--accept` is the authority.** Make it follow the task text exactly (a build, a test command, a `grep`). A check
  that is stricter than the task makes the next agent bend the spec to pass it. Started from a subdirectory, `--accept`
  runs in the same subdirectory of the worktree (or at the top, with a note, if missing there). `--accept` runs once
  before any agent: if it already passes, or cannot run, relay only prints a `note:` and starts the agents anyway (when
  it already passed, a pass by an agent that did not finish normally is not accepted: the next agent takes over), so
  read the output right after the start and stop the run (SIGINT or SIGTERM) when that note is there. In 30 real runs, 8
  checks passed before any work. Include something only the finished task makes true (a new name with `grep`, a new
  test) next to the build. It runs with `sh` (dash on Debian and Ubuntu), also on `--accept-host`: use `bash -c '...'`
  for `pipefail`, `source` or `[[ ]]`. relay commits the work before the check, so compare with
  `git diff --name-only $RELAY_BASE -- <paths>` (`RELAY_BASE`: the run's base commit), not with HEAD or HEAD~1. A stage
  that changed nothing adds no commit. Do not use `git stash` in `--accept`: relay has already committed the work, so
  there is nothing to stash; to run something without the change use `git worktree add --detach <dir> $RELAY_BASE`.
- **Time limits.** `--accept-timeout` (default 600 s) limits each run of `--accept`; raise it for a long test suite.
  `--stage-timeout` (default 900 s) is still the hard limit. `--idle-timeout` (default 600 s, `0`
  turns it off) stops an agent that prints events when no event arrives for that long and no command it started is
  still running. A long build the agent started keeps the stage alive. Stderr does not count as activity. An agent
  that ends without a final answer (for example it asked for a command nobody can approve) is treated like a silent
  one. On that stop, the next agent takes over, or the last agent is tried once more, only when the check does not
  already pass. A stage marked as a usage limit is not retried. When nothing could be taken from the worktree,
  there is no hand-over and the chain stops. Of those 30 runs, 29 used a chain of one agent, so a hang had nobody
  to take over: name a second agent when one is installed. Set `--stage-timeout` for the size of the task.
  The median real task took 16 minutes, so the default 900 s is too short for a medium feature: 2400 is a sensible
  value now that a hang is caught earlier.
- **Usage limits.** A stage stopped by a trustworthy usage-limit signal (the stream's own limit event, an error
  result's error field, a retry/error event, or stderr / plain non-event output of an agent that did not finish
  cleanly — never ordinary assistant text) is marked
  `out of usage` and is not accepted even when `--accept` passes. The next agent in `--chain` receives a hand-off
  packet noting that the previous agent ran out of usage and whether `--accept` already passes, so it can verify
  and finish what is missing (or finish without changes when nothing is). Later entries with the same agent binary
  share its plan and are skipped until the limit resets; Claude's per-model weekly limits (`seven_day_opus`,
  `seven_day_sonnet`) skip only entries that name that model; cursor-agent's limit that says to switch to a
  different model skips only entries with exactly that model; agy's third-party models have a usage limit of their
  own, which skips only `agy` entries that do not name a `gemini` model. With nobody left and a passing check, relay prints
  `Not finished: <agent> ran out of usage (<message>). The acceptance command passes, but the task may be incomplete.`,
  records `out_of_usage` in `run.json` (`accepted: false`), and exits 1.
- **Waiting for a reset.** `--wait-for-limit <DURATION>` (off by default; e.g. `90m`, `6h`, or seconds) applies when
  the chain ends without an accepted result and at least one agent ran out of usage with a known reset time: relay
  waits until the earliest reset (plus 1 minute) and resumes that agent, up to the given total duration and at most
  two waits per run. While waiting, `relay-status` shows `waiting for <agent> usage until HH:MM` (with the date when
  not today); Ctrl-C / SIGTERM stops at once.
- **Models:** `--chain agy:gemini-helium-high,claude:claude-sonnet-5-5,grok:grok-4.7` picks a model per agent.
  relay runs `grok` with `--permission-mode auto --sandbox workspace`. A bare `claude` stage can fail with
  "issue with the selected model": name one. `agy models` lists agy models.
- **Dependencies:** a worktree is a fresh checkout. `--link node_modules,.venv` links your real untracked copies in
  (the local worktree only; it does not affect `--accept-host`).
- **Remote checks:** `--accept-host <HOST:PATH>` runs `--accept` over ssh (with `BatchMode=yes`,
  `ConnectTimeout=15`, `ServerAliveInterval=15`, `ServerAliveCountMax=4`) in a reusable detached worktree
  `<PATH>-relay-check` next to the root of an existing git checkout or bare repository on `HOST` (`PATH` absolute or
  relative to the remote home; IPv6 `[::1]:/path` and `user@[::1]:/path` are supported), so ignored build caches
  survive between checks while tracked/untracked leftovers are cleaned (`git reset --hard`, `git clean -ffd`, never
  `-x`). Missing worktrees are created with `git worktree add --force --detach`. The checkout at `PATH` itself is
  never touched, and a non-worktree directory at `<PATH>-relay-check` stops with an error instead of being removed.
  The command runs in a non-interactive shell on the host, so tools such as `cargo` may need `. ~/.cargo/env &&` in
  `--accept`. Before the first agent starts, relay probes the host and runs the `--accept` preflight there. Each
  check holds a lock (`flock`, or a `mkdir` lock directory with owner pid when `flock` is absent), sends the script
  over stdin, and kills the remote process group when stdin closes on timeout or Ctrl-C/SIGTERM. Waiting for the lock
  (up to 6 hours) and checkout does not count against `--accept-timeout`; a busy lock or timing out before the
  command starts is not retried and ends the run with that reason and exit code 1. Another unavailable check (ssh 255,
  failed push, missing `PATH`) is retried once after a short pause, then ends the run with exit code 1 without
  blaming an agent or using up the chain. A private
  exit-code marker separates a command exiting 255 from an ssh failure. After the run,
  `refs/heads/relay-check/<run id>` is deleted (best effort); the worktree stays on the host. Remove it with:
  `ssh <HOST> 'git -C <PATH> worktree remove --force <PATH>-relay-check'`. Git LFS objects are not sent to the check
  host.
- **Self-repair:** `--repair <N>` (default 0, at most 5) gives the same agent up to `N` more stages with the
  hand-off packet and check output when it ended normally, changed files, and `--accept` failed. Each round gets
  its own `--stage-timeout`, and logs/status show `repair 1/2`. No repair runs after a timeout, stall, interrupt,
  usage limit, or no-change round. Works with both local checks and `--accept-host`.
- **Review:** `--review <agent[:model]>` has a second agent read the change after `--accept` passes and sends its
  findings back (`--review-rounds`, default 1; one more agent run per review). Use it for work that no test covers
  fully; another vendor's agent or model sees other things. `claude:claude-sonnet-5-6` did best in a test on nine
  finished jobs. The check still decides. Findings are in `relay-log`.
- **Stopping:** the first Ctrl-C (`SIGINT`) or `SIGTERM` kills the running agent or acceptance command group, keeps
  the worktree and branch, marks the run interrupted, and exits 130 or 143; a second signal quits immediately.
  Stop relay with `SIGTERM` or Ctrl-C, not `SIGKILL` (Python's `subprocess` timeout sends `SIGKILL`).
- **Resuming:** when a run ends without an accepted result and has a record, relay prints
  `Continue:  pipishrimp relay --resume <id>`. `--resume <RUN>` (id, unique prefix, or `last` for this repo)
  starts a new run from the old branch tip plus any uncommitted changes in the old worktree (committed via a
  temporary index without touching the old worktree or running hooks), keeping the original `base`, task,
  subdirectory, and option values unless overridden (`PROMPT` is rejected). If a killed relay left its agent or check
  running, `--resume` refuses and `relay-status` prints the `kill -- -<pgid>` that stops it. A clean last stage whose check went
  unanswered (host unavailable or interrupted during the check) with nothing carried over and no `preflight`
  value accepts immediately if the check passes; otherwise the chain restarts with a hand-off packet (skipping
  agents still out of usage with a future reset time).
- **Order:** put the agent with the most free quota first; later agents only run if the earlier ones fail.

## After the run
1. `pipishrimp relay-log <id>` (relay prints this line with the run's own id; `last` may be another relay's run) shows
   each stage, how long it took, how many files changed, and the end of failed logs. With no id, `relay-log` lists a run
   as running, interrupted, unfinished, accepted, accepted (!), out of usage, or not accepted. A stage cut off by a
   trustworthy usage-limit signal says `out of usage`; a heuristic match on a failed stage says
   `looks like a usage limit`.
`Not finished: <agent> <how>` with a passing check means the check also passed before any agent ran, so nothing
   shows the task was done: read the diff, or resume with a stricter `--accept`.
2. Act on every line of `Accepted, but check these first:`. The check already passed before any agent ran: verify
   by hand. The agent was cut off while still working: read the diff for missing parts and run a follow-up round.
   An accepted stage that exited non-zero without a usage limit or by a signal is listed too; a failed stage with
   changed files still checks stderr for a usage limit and is not retried.
   No file changed: the check proved nothing; tighten it. The same reasons are `cautions` in `run.json`.
3. Read the diff: `git diff <base>..relay/<n>`. "Accepted" only means the acceptance command passed. Look for edits
   whose only purpose is to satisfy the check, and for notes relay printed: files hidden by `.gitignore` (not on the
   branch), a symlink leaving the repo, a file over 10 MB, a git repository inside the project.
4. Run the project's real tests yourself. Then `git merge relay/<n>`. relay's commits are unsigned: when the
   repository has `commit.gpgsign`, use `git diff --cached --quiet && git merge --squash relay/<n> && git commit` (it stops when something is staged) for one commit of your own, and
   delete the branch with `git branch -D relay/<n>` in the next step.
5. Clean up the run you just merged: `pipishrimp relay-clean <id> --yes` (relay prints this line when it accepts),
   then, after a squash merge, `git branch -D relay/<n>`. Without `--yes` it previews. It takes a run id, a branch
   name or `last`, whatever the run's age. What it keeps would be lost with `git worktree remove --force`: look at it.
   `pipishrimp relay-clean` with no run does the same for the runs older than 3 days (`--days N`), in all
   repositories. A worktree with uncommitted changes, a nested repository or a submodule with unpushed commits is
   kept with its branch, as is a run whose agent or check is still running. A branch goes only when it holds nothing
   new or another branch (not `relay/*`) contains it.
   Logs are kept for the newest 30 runs, and for 2 days after any run ended. Older runs keep
   only `run.json` while their worktree is there (at most 500 records; a run that may still be going is kept).
   `stageN.events.jsonl` keeps the first 8 MiB.

## Follow-up round
`git merge relay/<n>` into your branch first, then run relay again with a prompt describing only the
remaining fixes.

## When something fails
- `note: <agent> said: ...` under a stage is why that agent could not work (sign in, update it); fix that, then resume.
- `No stage passed`: relay prints the last lines of the acceptance output; `relay-log <id>` has the agent's own log.
- Stopped for silence: `--idle-timeout` (see **Time limits**). Stopped "at the <n>s limit": raise `--stage-timeout`
  or split the task.
- An agent that made its own branch or commit is adopted onto the relay branch; one that switched to your branch or
  deleted its worktree is reported and nothing is taken from it. Nothing is handed to the next agent in that case.
