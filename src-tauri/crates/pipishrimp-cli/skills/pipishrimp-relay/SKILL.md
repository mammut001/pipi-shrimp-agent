---
name: pipishrimp-relay
description: >-
  Hand a coding task to other coding agents (agy, cursor-agent, grok, codex, claude) with one command, `pipishrimp relay`.
  Use when the user says "let relay do it" or "let agy / cursor-agent / grok / codex write it", or wants a coding task
  delegated or run unattended. Only the task text is needed; there are no flags to learn.
---
<!-- pipishrimp-managed: this file is installed and replaced by `pipishrimp skill install` -->

# pipishrimp relay

Run this in the user's git checkout (in a monorepo, in the package's folder):
```bash
pipishrimp relay - <<'TASK'
What to change and where, what must stay as it is, and how to tell that it is done.
TASK
```
That is enough. relay picks the agents, works in its own worktree and branch, and returns within seconds while the
work goes on. The agents see only the last commit and your text, not this conversation. Do not start it twice.

1. **Read what it printed.** If a `note:` shows the run is pointless (your edits are not committed, packages are
   missing), run the `Stop:` line, fix that and start again.
2. **Wait:** `pipishrimp relay-wait <id>`. Exit 4 means still running: run it again. A task often takes 15 minutes
   or more. If you can run commands in the background, use `--max 0` there instead.
3. **Act on the result:**
   - `Finished, NOT CHECKED` (exit 3): read the diff and run the project's tests in the worktree it names.
   - `Accepted` (exit 0): your check passed. Still read the diff.
   - `Accepted, but check these first`: look into every line listed.
   - Not right yet, or more to change before the merge: `pipishrimp relay --resume <id> "what is still wrong"`.
   - Your merge printed `CONFLICT` because main has moved: git merge --abort, then --resume <id> "keep both changes". relay brings main in, the agent resolves it.
   - Anything else: read the reason, fix it, then run the `Continue:` or `Ask again` line.
4. **Merge** only when the work is right and the user wants it: run the printed `git merge` line, then
   `pipishrimp relay-clean <id> --yes`. What it keeps would be lost with `git worktree remove --force`: look at it.

Tell the user what relay reported and what you tested yourself. After merging, start a new relay for more changes.

## Better: give it a check
Add `--accept '<command that passes only when the task is done>'`, for example
`--accept 'npm test && grep -q newName src/api.ts'`. relay runs it after each agent and hands a failure on. relay
commits before the check, so compare with `$RELAY_BASE`, not with HEAD.

## Only when needed
- The user names an agent or model: `--chain agy` or `--chain agy:<model>,cursor-agent`. With both `--chain` and
  `--accept`, also add `--detach`.
- `codex` works in its sandbox, without network: give it installed packages with `--link`; a task that needs the network
  goes to another agent. Do not change the user's Codex settings.
- The check needs installed packages: `--link node_modules` (this links the user's real folder).
- To stop one: `pipishrimp relay-stop <id>`, then `pipishrimp relay-clean <id> --yes`.
- Your sandbox ends background processes: `--foreground`.
- Everything else: `pipishrimp relay --help`. If `relay-wait` is unknown, pipishrimp is too old: update it.
