# What recent research says to build next (survey, 2026-12-07)

A synthesis made while maturing the CLI (PR #252): five readers went through 2025-2026 papers and write-ups on coding-agent harnesses, then the findings were ranked against what pipishrimp already does. Done since: edit near-miss hints and the elision check (#4), the finish check (#5), five-minute cache for tool-loop rounds (part of #1). Numbers are the sources', not ours.

# pipishrimp: what to build next, ranked by (evidence × gain) / effort

I checked a few points against the code on origin/main:
- `compaction.rs` still uses the generic `TOOL_PLACEHOLDER = "[tool output omitted to save context]"`, and its recent window is a token ratio (`keep_recent_ratio: 0.25`), not a turn count.
- `cache.rs` has one `ephemeral_for(ttl)` helper that `use_chat_cache_ttl()` sets to 1h for every breakpoint.
- `builtin_edit.rs::locate()` answers 0 matches with "Re-read the file and copy the text exactly".
- `pipishrimp-runtime/src/llm.rs:191` sets `no_tools = allowed.is_empty()`.

The candidate list had duplicates, which I merged:
- SWE-Pruner appeared twice, and SWE-Edit's viewer is the same idea.
- The two cache items are one change.
- Near-miss diagnosis, "errors that name the next call" and the lenient tiers are all the `locate()` failure path.
- Hybrid masking, restorable stubs and the CAT summary schema are all part of masking.

Scores are rough: E = evidence 1-3, G = expected gain 1-3, X = effort 1-3. Score = E×G/X.

| # | Item | E | G | X | Score |
|---|---|---|---|---|---|
| 1 | Cache lifetimes split, miss detector, no cache break for control changes | 3 | 2 | 1 | 6.0 |
| 2 | Syntax check before an edit is written | 3 | 2.5 | 1.5 | 5.0 |
| 3 | Harness-owned verification and stop on green | 2.5 | 3 | 1.5 | 5.0 |
| 4 | `locate()` failure path: strip gutters, guarded lenient tiers, near-miss diff, reject elided code | 2 | 2 | 1 | 4.0 |
| 5 | Deterministic completion gate (rubric flags and open plan items) | 2 | 2 | 1 | 4.0 |
| 6 | Orchestrator fan-out gate and typed worker brief | 2.5 | 1.5 | 1 | 3.75 |
| 7 | Plan shown as a fresh block each round, plus per-model `plan_mode` | 2.5 | 2 | 1.5 | 3.3 |
| 8 | Masking v2: turn window, restorable stubs, spill files, rare large summary | 3 | 2 | 2 | 3.0 |

---

## 1. Cache lifetimes split, miss detector, and no cache breaks for control changes

**What to build**
- **Two lifetimes.**
  - Keep `cached_system` (tools plus static rules) at 1h.
  - Add a second 1h breakpoint on the latest real user message.
  - Mark the last message of the tool loop with plain `ephemeral` (5m). The API requires 1h breakpoints to come before 5m ones, and this stays within the 4-breakpoint limit.
  - Today every in-turn request writes its new tokens at 2x. With this change they are written at 1.25x and read at 0.05x.
- **Miss detector.** Log `cache_creation_input_tokens` and `cache_read_input_tokens` for every request. When a request with a prefix over 20k tokens gets `read == 0`, print a debug warning and count it in `cost.rs`. A cache break returns no error, so this is the only way to see it.
- **Round-limit summary keeps the same tools.** If the round-limit summary request goes through `no_tools` and drops `body["tools"]`, it re-writes the whole conversation at write price. Send the identical tools and `tool_choice` instead, add the user-side line "Round limit reached: answer now, no tool calls", and answer any tool call it still makes with a stub result.
- **Per-session data out of the cached prefix.** Move cwd, git branch and date from the environment block into a second system block placed after the `cached_system` breakpoint. Then the tools plus the static rules are byte-identical across sessions and workers.
- **One owner for cache breaks.** One module decides every change that invalidates the cache: effort changes, new MCP tools, adding or removing images. Each change waits for the next masking pass and goes out with it, instead of breaking the cache on its own.

**Where it lives**
- `pipishrimp-engine/src/claude/http/request_builder/cache.rs`: the breakpoint placement.
- `request_builder.rs`: `build_anthropic_body` and the `no_tools` branch.
- `pipishrimp-runtime/src/llm.rs`: the round-limit call.
- `pipishrimp-cli/src/cost.rs`: miss counter and the per-request log.
- The system-prompt builder: the env-block split.

**How to measure**
- Run the same task set twice, old against new cache policy, at temperature 0 with a fixed model.
- Metrics: input dollars per task, the share of cache writes in input cost, cache-miss events per 100 requests, and time to first token.
- The solve rate should not change. Assert that it stays the same within noise.

**Expected effect**
- About 15-17% lower input cost on long tool loops. This is arithmetic from FlowPlan's 96-98% cache-read ratio and the published prices.
- The round-limit summary and new worker sessions stop paying full write cost.
- Zero accuracy risk.

**Sources**
- Anthropic prompt-caching docs (pricing, invalidation table, how 1h writes are billed): https://platform.claude.com/docs/en/build-with-claude/prompt-caching
- "Don't Break the Cache", arXiv 2601.06007
- FlowPlan, arXiv 2611.13241

## 2. Syntax check before an edit is written, with revert

**What to build**
- In `edit_file_for_tool`, after `apply_edits` succeeds and before writing, parse both the original and the updated text with tree-sitter: rust, ts/tsx, js, python, go, json, toml, yaml.
- If the count of ERROR and MISSING nodes inside or next to the edited spans goes up, do not write the file. Return:
  - "edit N NOT applied: introduces syntax error at line L (<node kind>)"
  - about 5 lines of the proposed result around L, next to the original lines
  - "fix the edit; do not resend it unchanged"
- Apply the same check to `write_file` when it overwrites a file whose grammar is known.
- Count only new errors, so files that already fail to parse can still be edited.
- Leave files with unknown extensions alone.

**Where it lives**
- `pipishrimp-engine/src/tools/registry/builtin_edit.rs`.
- A new `syntax_guard.rs` next to it, with the grammars behind a cargo feature to control binary size.
- Tests in `builtin_edit/tests.rs`.

**How to measure**
- Run the acceptance-command harness with the guard on and off.
- Metrics:
  - solve rate
  - number of repair turns per task
  - share of runs with at least one failed edit
  - "cascading edit failure" runs, meaning two or more consecutive failed edits on the same file
  - how often the guard fires and how often it rejects falsely (the next accepted edit is the same text)

**Expected effect**
- SWE-agent's ablation went from 15.0% to 18.0% resolved, about 20% relative. Cascading failed edits caused 23.4% of its unresolved runs.
- The gain should be largest on cheaper worker models.
- Syntax breaks are caught at the edit instead of in the much more expensive acceptance and repair loop.

**Sources**
- SWE-agent ACI ablation: https://arxiv.org/html/2405.15793v3
- DARS, arXiv 2503.14269

## 3. Harness-owned verification and stop on green

**What to build**
- **(a) Env-block line.** When the task has acceptance commands, add: "The harness runs `<cmd>` after you finish and reports failures; do not run the full suite yourself; at most one targeted test near the end." Keep "reproduce bugs" only for tasks without acceptance commands.
- **(b) Runtime stop.** Each time the acceptance command (or the narrowest matching test) exits 0, tag the checkpoint `last_green` with a hash of the diff.
  - If the same diff hash passes again ("twice passed"), or if verification passed and two more rounds have gone by, end the tool loop and go to the final summary.
  - Before ending, inject: "Verification passed. Finish now: summarise; do not re-read or re-diff."
  - This is a runtime stop, not a prompt nudge. Prompt-only nudges saved only 6-8%.
- **(c) Regression after green.** At turn end, if the tree fails checks that passed at `last_green`, offer "/undo to last green" and show the diff between the two states.
- **(d) Cost reporting.** Report post-edit tokens (counted from the first successful edit) as a share of the session in the cost summary.

**Where it lives**
- `pipishrimp-core/src/completion/acceptance.rs`: the green tag and the twice-passed rule.
- The checkpoint store: the `last_green` tag.
- The query loop's round controller: forced finish.
- Cost summary in `pipishrimp-cli`.

**How to measure**
- Run an A/B on the acceptance harness.
- Metrics:
  - tokens and dollars per task
  - wall-clock time
  - solve rate
  - post-edit token share
  - how often the stop fires
  - share of runs whose patch changed after the first green
  - share of runs where a later edit broke a green state

**Expected effect**
- 17-54% lower cost for a solve-rate change of -1 to -3 points. For some weaker models the solve rate goes up, because later edits did more harm than good.
- Claude Code told not to run tests used 56-62% fewer tokens for a 1-3 point loss.
- The 1-8% of runs that undo a correct patch become recoverable through "/undo to last green".
- Tune it per model.

**Sources**
- "To Run or Not to Run", arXiv 2606.26978
- Termination Lag, arXiv 2611.14960
- Anytime evaluation, arXiv 2611.22901
- FlowPlan, arXiv 2611.13241

## 4. `locate()` failure path: strip gutters, guarded lenient tiers, near-miss diagnosis, reject elided code

**What to build**, in order, inside the existing atomic multi-edit batch and per edit:
1. **Tier 0: exact unique match** (as today).
2. **Gutter strip.** If every line of `old_text` matches the read_file gutter pattern `^\s*\d+[\t:|→]`, strip the gutter and retry. On success, the result says the prefixes were stripped.
3. **Lenient tiers**, tried in order:
   - trailing-whitespace-insensitive
   - uniform leading-indent shift, with `new_text` re-indented by the same delta
   - blank-line-insensitive

   Accept a tier only if it gives exactly one match and the next candidate is clearly worse. Name the tier in the success message, e.g. "edit 2 matched after normalising indentation". When refusing, return the runner-up's line numbers.
4. **Near-miss diagnosis on a full miss.** Find the most similar window of lines on whitespace-normalised text and return:
   - "closest region lines A-B (similarity 0.93); line 3: tabs vs 4 spaces; line 5 text differs"
   - the real text of that region
   - a `next:` line naming a concrete call

   Similarity matching is used only to build this hint, never to apply an edit.
5. **Elision check.** Reject `new_text` or `write_file` content that contains placeholder comments absent from `old_text` or the original file, for example `// ... existing code`, `rest of the file`, `... unchanged ...`. Also reject an overwrite that shrinks a file by more than 50% while containing such a marker. The message explains that the text is replaced literally.

**Where it lives**
- `builtin_edit.rs::locate()` and the 0-match branch at line ~125.
- A small `near_miss.rs` module.

**How to measure**
- Run the acceptance harness on Claude and on the cheap worker models.
- Metrics:
  - edit success rate
  - read_file calls made right after a failed edit (should fall)
  - silent misapplications, found by diffing the applied change against intent on a planted stress set where the model's `old_text` has a one-line shift or an indent change
  - solve rate

**Expected effect**
- Fewer read-then-retry rounds after edit failures.
- Most replace-mode failures came from line-number gutters and hallucinated content, which this targets directly.
- Structured fix hints gave +36-40 pp task completion on API-error tasks, but that is a different setting, so expect less here.
- Silent misapplication stays near 0 because of the uniqueness guard. Unguarded fuzzy matching misapplied up to 39% of multi-hunk edits.

**Sources**
- Aider unified diffs: https://aider.chat/docs/unified-diffs.html
- "Look Before You Leap", arXiv 2609.11957
- Self-Reflective APIs, arXiv 2606.05037
- "Errors that name the next call": MCP error audit, arXiv 2609.35381

## 5. Deterministic completion gate: trace-rubric flags and open plan items

**What to build.** When the model tries to finish, compute these flags in Rust from the session trace, with no model call:
- **`insufficient_testing`:** the final message claims passing or done, but no test or acceptance command ran after the last edit.
- **`insufficient_debugging`:** the last tool result had an error or non-zero exit, and nothing after it investigated or fixed it.
- **`incomplete_implementation`:** the diff adds `todo!()`, `unimplemented!()`, `TODO` or an empty stub body.
- **`insufficient_analysis`:** an edited file was never read or searched.
- **`open_plan_items`:** `update_plan` items are still pending or in_progress.

If any flag fires:
- Spend exactly one repair turn that names the flag(s). For plan items, ask the model to finish each one or mark it skipped with a reason.
- Do not retry a second time.
- Optionally require an `evidence` field (a tool-call id or the command run) when an item moves to completed, and check that the id exists and exited 0.

**Where it lives**
- `pipishrimp-core/src/completion/`: a new `rubric.rs` next to `acceptance.rs` and `stall.rs`.
- The finish path of the query loop.
- `update_plan` tool validation.

**How to measure**
- Run with the gate on and off.
- Metrics:
  - solve rate
  - share of "done" claims that the acceptance harness later finds false (the overconfidence rate)
  - how often each flag fires
  - share of runs ending with open plan items
  - extra tokens per task

**Expected effect**
- Each of these flags marks runs that succeed about 15-21 pp less often (p<0.001).
- Executors that enforced the plan structure raised SWE-bench Verified from 0.36 to 0.44.
- Moves the "never claim unrun passes" rule from the prompt into code.
- Low cost: one bounded repair turn.

**Sources**
- OpenHands Critic Rubrics, arXiv 2603.03800
- "Do LLM Agents Execute the Plans They Declare?", arXiv 2609.38108
- Anthropic, effective harnesses for long-running agents

## 6. Orchestrator fan-out gate and typed worker brief

**What to build**
- **Fan-out gate.** Before fanning out, allow parallel workers only if the plan has at least 3 items with disjoint write-sets, or the task is classified as building or porting rather than bug-fixing. Otherwise run a single agent and log why.
- **Typed brief.** The spawn tool takes required fields:
  - `objective`
  - `owned_paths` (the write-set)
  - `interfaces`
  - `acceptance_cmd`
  - `return_format`, e.g. `{files_changed, findings[], evidence_paths[], open_questions}`
  - `max_rounds`
- **The harness checks:**
  - **(a)** reject a spawn whose `owned_paths` overlap a running worker's (reuse `orchestrator/locks.rs`)
  - **(b)** block edits outside `owned_paths`
  - **(c)** cap the brief at about 4K tokens
  - **(d)** on a re-spawn after failure, attach the previous worker's final report and diff stat
  - **(e)** workers write full notes to `.pipishrimp/runs/<id>/` and return only the schema JSON
- **Effort table in the prompt.** Put Anthropic's effort-scaling table in the orchestrator prompt.

**Where it lives**
- `pipishrimp-core/src/orchestrator/{mod.rs, tools.rs, prompts.rs, locks.rs}`.
- `pipishrimp-cli/src/orchestrator.rs`.

**How to measure**
- Compare cost per solved task and the solve rate: orchestrator with the gate, orchestrator without it, and a single agent, on a mix of bounded bug-fixes and multi-module build tasks.
- Also count overlapping-write incidents and re-spawns that repeat the same probes.

**Expected effect**
- On bounded tasks, no more 1.4-3.3x token spend that came with equal or lower resolve. Claude Code on SWE-bench Verified with concurrency took 27.8 min instead of 17.5 min and resolved fewer tasks.
- Concurrent writes, overwrites and missing-owner failures (over 40% of concurrency failures) are prevented structurally.

**Sources**
- Li et al. 2026, arXiv 2610.10263
- Lyu et al., arXiv 2611.33893
- Anthropic multi-agent research system: https://www.anthropic.com/engineering/multi-agent-research-system

## 7. Plan state shown as a fresh block each round, plus per-model `plan_mode`

**What to build**
1. **Short tool results.** `update_plan` returns just `ok`, so plan copies do not pile up in history.
2. **Fresh plan block.** Render the current checklist with statuses as a small block after the last cache breakpoint, rebuilt every round. Every 5 rounds, highlight the current in_progress item.
3. **No-plan nudge.** While no plan exists and the round is 2 or later, add one line: "create a plan before further edits". Skip it for trivial requests (3 or fewer rounds so far and no edits).
4. **Per-model setting.** Add `plan_mode` to the model table: `required`, `advisory` or `off`.
   - `required` is the default for cheap and worker models. It seeds exactly Navigate / Reproduce / Patch / Validate, which the model refines, and adds no other mandatory phases.
   - `advisory` keeps today's behaviour for frontier models.

**Where it lives**
- The `update_plan` tool handler.
- The prompt and message assembler next to the cache breakpoint logic. The block must come after the breakpoint so the cache stays valid.
- The model/provider config table.

**How to measure**
- Per model, compare `plan_mode` on and off.
- Metrics:
  - solve rate
  - cost
  - median rounds
  - share of runs ending with no edit
  - rounds with no in_progress item
- The sign of the effect is expected to flip with model strength, so report each model separately.

**Expected effect**
- Weak models: +11.6 pp on SWE-bench. Without a plan, 68.6% of runs ended with no edit, versus 27.8% with one.
- Strong models: about 30% lower cost for -0.4 to -2.0 pp.
- Plans that drop a phase hurt, and so do extra mandatory phases, so do not add any.

**Sources**
- Fan et al. 2026, arXiv 2609.20804
- Plan-compliance study, arXiv 2604.12147

## 8. Masking v2: turn-count window, restorable stubs with spill files, and a rare large summary

**What to build**
- **(a) Turn-count window.** Switch the recent window from `keep_recent_ratio` to "last M=10 tool observations kept in full". Never mask assistant reasoning or tool-call arguments. Make M a per-model config value.
- **(b) Structured stubs.** Replace `TOOL_PLACEHOLDER` with stubs generated deterministically when masking happens, and never rewrite them later, so the cache stays valid. Examples:
  - `[masked: run_command \`cargo test -p core\` exit=101, 4312 lines -> .pipishrimp/spill/<turn>.txt; last error: <last 3 non-empty stderr lines>]`
  - `[masked: read_file src/x.rs L120-260]`
- **(c) Spill files.** Write every full tool output, including the part the 6000-char head+tail cut removes, to a session spill file that the agent can open with read_file using offset/limit.
- **(d) Rare, large summary.** Summarise only after about 40 or more turns have built up beyond the 10-turn tail. Feed the summariser the unmasked originals from the session store. Use a fixed schema:
  - user intent (quoted verbatim)
  - completed subtasks
  - approaches tried and their outcomes, including failed commands and why
  - files touched and their state
  - constraints
  - next step

  Always keep verbatim: the system prompt, every user message including steering, the current plan, and the last 10 steps. Do not add a critic pass.

**Where it lives**
- `pipishrimp-core/src/compaction.rs`: masking range, stub builder, summary trigger and schema in `SUMMARY_SYSTEM_PROMPT`.
- The command-execution tool: the spill writer.
- The session store: access to unmasked originals.

**How to measure**
- Run long-task A/B on the acceptance harness: current compaction against v2.
- Metrics:
  - solve rate
  - dollars per task
  - turns per task before and after a summary (summaries lengthened runs by 13-15% in the paper)
  - how often the model re-runs a command whose failure was masked
  - how often it reads spill files

**Expected effect**
- Masking at the published settings cut cost about 50% against the raw agent at an equal or slightly higher solve rate.
- The hybrid gave +2.6 pp solve and -7% cost against masking alone.
- Because pipishrimp already masks, expect an incremental gain of a few points of cost and fewer repeated failed commands.

**Sources**
- The Complexity Trap: https://arxiv.org/html/2508.21433v3
- Manus context engineering: https://manus.im/blog/Context-Engineering-for-AI-Agents-Lessons-from-Building-Manus
- CAT / SWE-Compressor (summary schema), ACL 2026 Findings

---

## Next tier (worth doing after the top 8)

- **9. Fail-before/pass-after repro gate** (Agentless +5 pp; BRT Agent). Effort is medium.
  - `register_repro` must fail on the pre-edit checkpoint, then becomes an automatic acceptance command.
  - Flag deletion of the repro in the final diff.
  - Chen et al. 2602.07900 support doing this only as a runtime-run oracle, not as "write more tests" prompting.
- **10. Focus-based line pruning** for read, search and command output (SWE-Pruner: -23 to -38% tokens, solve about flat; SWE-Edit viewer).
  - An optional `focus` argument. A cheap model returns line ranges only, and the harness emits the lines verbatim.
  - Needs the spill files from item 8.
- **11. Stale-read detection.** Keep a path -> hash map shared across workers.
  - Warn when an edit lands on a file that changed since the model read it.
  - Refuse a `write_file` overwrite of a file that was never read or has gone stale.
  - Cheap. The evidence is indirect, but it matters more given parallel workers, mid-turn steering and user edits.
- **12. Strong-planner/cheap-executor briefs** (DCAS: +15 pp for a 30B executor with a Sonnet 4.5 plan).
  - Orchestrator briefs become numbered plans that each name the command proving the step.
  - Optional `planner_model` for single-agent runs on cheap models.
- **13. Context folding** branch/return tools (+5.6 pp over ReAct-32K without RL, but only +0.4 over a summary agent).
  - Higher effort.
  - Revisit after item 8.

## Dropped or deferred

- **Deferred, needs other items first:**
  - ACE learnings and MemDev process memory: memory hurt 4.8-9.9% of tasks; needs a rescue/harm harness first.
  - Calibration: needs local outcome labels first.
  - Trace-critic weighting for best-of-N: depends on best-of-N.
- **Headless only, high cost; build after items 3 and 9:** Best-of-N with a staged selector, adaptive N, and `--cascade` cheap-to-strong.
- **Worker extras:** worktree per writing worker and deadline supervision. The plain worktree change is a good follow-up to item 6.
- **Evidence mixed:** hashline and per-model edit formats; the independent replication ranged from -25 to +10 pp.
- **Only matters above about 20 MCP tools:** lazy MCP schema loading.
- **Smaller or less certain gains:**
  - per-role effort
  - EET confidence stops (about neutral under FlowPlan's Claude Code reproduction)
  - adversarial fresh-context reviewer
  - fresh restart on plateau
  - probe-the-oracle
  - AgentDiet-style dedup of re-reads and identical outputs (a cheap add-on to item 8)

## What our own traces showed (2026-12-07, afternoon)

Reading the bench transcripts (190 runs from earlier A/B sets) found three harness bugs that cost more than any
paper idea would have saved. Each fix was then checked on the 15 real bug-fix tasks, Haiku 5.5, 2 runs each.

| Finding | Evidence | Fix |
|---|---|---|
| `edit_file` calls with a nested `edits` list often arrived as a broken, cut-off string | 170 of 374 calls; 0 of 45 flat `old_text`/`new_text` calls | Advertise the flat form only (lists still accepted): 36 schema errors -> 0 |
| The grep fallback (no ripgrep) used basic regex: `a\|b` searched as text, `\(` opened a group | 24 "parentheses not balanced" errors, plus wrong "no matches" | `grep -E`, `\d \w \s` translated, invalid regex searched as plain text with a note (rg too) |
| The diff `edit_file` returns marked every line of `old_text` as removed and re-added | 8 of 30 runs spent 1-3 requests hunting for line-ending damage | Line-level diff of each changed region |

| Run set | requests/run | output tokens | $/run | seconds | passed |
|---|---|---|---|---|---|
| Baseline (morning HEAD) | 8.0 | 4866 | 0.0046 | 36.0 | 30/30 |
| + flat edit_file | 8.3 | 4282 | 0.0042 | 23.8 | 30/30 |
| + grep fixes | 6.2 | 3680 | 0.0036 | 21.7 | 30/30 |
| + line-level diff | 5.7 | 3576 | 0.0035 | 18.4 | 30/30 |

- **Stop-on-green dropped.** After the fixes, all 28 runs that ended on a passing test answered in the very next
  request: there is nothing left to cut. The extra requests seen before were the diff bug, not over-verification.
- **Method worth keeping:** count tool errors and "requests after the last green test" per run before building
  anything; `tools/bench/` runs leave each run's database for this.
