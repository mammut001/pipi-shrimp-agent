# Backlog

Problems found while using pipishrimp on itself, plus open work that is not being done yet. One list, newest at the
top of each section. Keep entries short and factual: what was seen, how to see it again, what is still unknown.

## The rule: sub-agents are pipishrimp running Haiku 5.5

Work that a session hands to a sub-agent (writing code, taking screenshots, checking docs, running a bench) is run
with the `pipishrimp` CLI on `claude-haiku-5-5`, not with the session's own agent tooling. That is how the CLI gets
exercised on real tasks, so its problems show up here instead of in front of a user.

```bash
# in a git worktree of the repo (never the shared checkout), with the SIGNED binary on PATH
PIPISHRIMP_CONFIG_DIR=<tmp>/cfg PIPI_SHRIMP_DATA_DIR=<tmp>/data \
  pipishrimp run "<the task, with the files and the definition of done>" \
    --model claude-haiku-5-5 --accept "<command that must pass>" --json > <tmp>/run.jsonl
```

- Copy your `config.toml` into `<tmp>/cfg`. Do not override `HOME` (the macOS keychain lookup needs it) and never run an
  unsigned dev build (`tools/dev-install-cli.sh --no-link` builds a signed one).
- `PIPI_SHRIMP_DATA_DIR` must be a temp dir, otherwise the run writes sessions into the owner's real database.
- The session that dispatched the task reads the result and the diff itself before reporting it as done; the run's own
  "accepted" is a command exit code, not a review.
- If Haiku cannot do a task, that is a finding: log it here, then do the task another way and say so.

### What to log

Anything that made the run worse than it should have been, even if the task finally passed:

- **Idle:** no output or events for more than 60 s while the run is not waiting on a tool (the `--json` stream makes the
  gaps measurable: look at the time between events). A run that never ends, or ends without a final message.
- **Wrong result:** accepted but wrong; not accepted although the work is right; a wrong exit code.
- **Loops and waste:** the same tool call repeated, a long way round to a one-step job, tokens or cost far above the
  size of the task, a low prompt-cache share on a long run.
- **Environment:** edits or commands in the wrong folder, a stray process left behind, a prompt for permission that should
  not have appeared (or one that should have and did not), a keychain prompt.
- **Messages:** an error that does not say what to do, a notice that is wrong or missing.

### Entry template

```text
### BL-NNN  short title                                   [open | investigating | fixed in #PR | wontfix]
Found: 2026-12-06 by <session or person>, pipishrimp <version>, model <id>
Task: what the sub-agent was asked to do (one line) and the command used
Saw:  what happened, with numbers (seconds idle, tokens, exit code)
Evidence: path or session id of the --json log, a copied terminal line
Expected: what should have happened
Notes: what is still unknown
```

## Problems found (dogfooding log)

_Nothing logged yet from sub-agent runs. Add entries here._

## Known issues and open work (collected 2026-12-06)

### BL-001  Startup "context:" notices disappear  [open]
Found: while testing `/cd`, pipishrimp 0.1.3. Starting the TUI in a folder with `AGENTS.md` shows no "context:" line
because `connect()` resets the transcript after the notice is pushed. After `/cd` the lines do show.
Expected: the notice stays on screen at startup too.

### BL-002  Cost estimate may ignore the prompt-cache discount  [open, unverified]
Found: `pipishrimp run` on the same tiny prompt printed `orch $0.0084` both with 0% and with 97% cached input; the
bench showed `$0.06` at 77% cached and `$0.06` at 94%. The numbers do not match a by-hand calculation either.
Unknown: whether the price table, the cached-token accounting or the per-turn sum is wrong. Start by printing the usage
(input, cache read, cache write, output) next to the price used.

### BL-003  `/cd` is untested with a remote core and with `/resume` across folders  [open]
`PIPISHRIMP_CORE_CMD` (child or ssh core) gets a local path in `projectFolder`; on a remote core it may not exist.

### BL-004  Nothing of the desktop app is verified in the real app  [open, needs the owner]
Orchestrator card in the right panel, the model picker against the real core, persona / memory / `core.md` reaching the
core as `systemPromptSuffix`, and whether a desktop chat shows up twice in the sidebar (chat row plus core session row).
Covered today by the demo page, unit tests and a real core, not by the app.

### BL-005  Desktop screenshots in the README are a scripted demo  [open]
`docs/images/desktop-*.png` come from a fake provider with canned replies (stated in the README). Retake them from a real
run once BL-004 has been looked at.

### BL-006  `pipishrimp pricing update` has never run against the real catalog  [open]
Tested against a local fake catalog only (success, 503 keeps the old table).

### BL-007  Provider catalog details that were not confirmed in the providers' docs  [open]
Checked 2026-12-06 (`crates/pipishrimp-cli/src/onboarding/providers.rs`):
- DeepSeek docs show `https://api.deepseek.com` (no `/v1`); the catalog keeps `/v1`, which answers 401 like the other.
- MiniMax China: docs name `api.minimax.cn/v1`; the catalog has `api.minimaxi.com/v1` (both answer 401).
- Doubao: the base URL `ark.cn-beijing.volces.com/api/v3` was not on a fetched docs page; the host answers 401.
- Key-prefix hints for Anthropic, OpenAI, Gemini, Groq, DeepSeek, Kimi and SiliconFlow are well-known formats, not read
  from the docs pages that were fetched. Model ids were checked and will go stale; re-check when a provider retires one.

### BL-008  Docs for code that no longer exists  [open]
`docs/manual-d-product-harness.md`, `docs/soak-*.md` and parts of `docs/audits/` describe the TypeScript harness, soak
runner and browser benchmark that #230 removed. Delete or mark them as history.

### BL-009  No agent bench in the repo  [open]
A 6-task bench (fix a bug, implement, rename across files, CSV to JSON, shell script, refactor; hard `--accept` checks)
passed 6/6 on 2026-12-06 with 90%+ prompt-cache share after the first task, but it lives in a scratch directory, ran
once per task and has no before/after comparison. Decide whether to keep it as `tools/bench/` and grow it (long tasks,
orchestrated tasks).

### BL-010  The engine crate is outside the CI clippy set  [open]
`pipishrimp-engine` still has older clippy warnings, so `ci-cli.yml` lints the other five crates only.

### BL-011  Leftover demo folders  [open, housekeeping]
Screenshot runs created `/Users/Shared/projects/` (empty demo folders and `demo-app` with a small Python project and a
git repo). Delete with `rm -rf /Users/Shared/projects` when the screenshots are no longer needed.
