---
name: pipishrimp-relay
description: >-
  Hand a coding task to other coding agents (agy, cursor-agent, claude) through `pipishrimp relay`, which runs them
  one after another in a throwaway git worktree, checks the result with a command you give it after every stage,
  and hands a failure to the next agent. Use when the user asks to "let agy / cursor-agent write it", to delegate
  implementation, to run a task unattended, or to try a task on several agents. You write the prompt and the
  acceptance command, then review the diff and run the real tests yourself.
<!-- pipishrimp-managed: installed by `pipishrimp skill install`; `pipishrimp skill install` replaces this file -->
---

# pipishrimp relay

`pipishrimp relay` needs no API key of its own: the agents it starts use their own logins and plans.

## Before you start
1. `pipishrimp --version` (this skill matches 0.1.11 and later) and `pipishrimp agents` (which agents are installed here).
2. The agents must be installed and signed in on this machine. relay only drives agents with checked unattended
   flags: `agy`, `cursor-agent`, `claude`.
3. Work from a git checkout. relay starts from the **last commit**: uncommitted changes are not carried over.

## Run one task
```bash
cd <git checkout>
pipishrimp relay - --chain agy,cursor-agent --stage-timeout 600 \
  --accept '<shell command that exits 0 when the work is right>' < prompt.md > relay.log 2>&1
```
Run it in the background: an agent prints nothing until it finishes. relay makes its own worktree and branch
`relay/<id>`, runs each agent in turn, runs `--accept` after every stage, and commits what the agent left. Your own
branch is never touched. The log ends with `Accepted. Review: git diff <base>..<branch>` and `Keep it: git merge <branch>`.

- **Prompt:** say what to change and where, what must not change, and "do not commit, work only in the current
  directory" (relay commits). Tasks over 100,000 bytes are refused.
- **`--accept` is the authority.** Make it follow the task text exactly (a build, a test command, a `grep`). A check
  that is stricter than the task makes the next agent bend the spec to pass it. `--accept` runs once before any agent:
  if relay says it already passes, or cannot run, fix the command first.
- **Time limit:** `--stage-timeout` defaults to 900 s. A hung agent costs all of it, so set about 3x the expected time.
- **Models:** `--chain agy:gemini-helium-high,claude:claude-sonnet-5-5` picks a model per agent (`agy models` lists
  them). A bare `claude` stage can fail with "issue with the selected model": name one.
- **Dependencies:** a worktree is a fresh checkout. `--link node_modules,.venv` links your real untracked copies in.
- **Order:** put the agent with the most free quota first; later agents only run if the earlier ones fail.

## After the run
1. `pipishrimp relay-log last` shows each stage, how long it took, how many files changed, and the end of failed logs.
   A stage that failed in seconds with no files may be an agent out of usage; the stage line says so when it can tell.
2. Read the diff: `git diff <base>..relay/<id>`. "Accepted" only means the acceptance command passed. Look for edits
   whose only purpose is to satisfy the check, and for notes relay printed: files hidden by `.gitignore` (not on the
   branch), a symlink leaving the repo, a file over 10 MB, a git repository inside the project.
3. Run the project's real tests yourself. Then `git merge relay/<id>`.
4. Clean up when done: `pipishrimp relay-clean` previews, `--yes` removes old worktrees and empty branches.

## Follow-up round
`git merge --ff-only relay/<id>` into your branch first, then run relay again with a prompt describing only the
remaining fixes.

## When something fails
- `No stage passed`: relay prints the last lines of the acceptance output; `relay-log last` has the agent's own log.
- `0 file(s) changed` with acceptance PASSED: the check proves nothing. Tighten it.
- A stage stopped "at the time limit": raise `--stage-timeout` or split the task.
- An agent that made its own branch or commit is adopted onto the relay branch; one that switched to your branch or
  deleted its worktree is reported and nothing is taken from it.
