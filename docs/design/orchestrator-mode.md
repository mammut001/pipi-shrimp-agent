# Orchestrator mode

Status: contract agreed, implementation in progress.

## Idea

The main thread (the **orchestrator**) runs on a strong, expensive model and only thinks, plans and
decides. The grunt work (reading code, searching, writing a file, running tests) is delegated to
**worker agents** that run on cheaper models, **asynchronously and in parallel**. A worker returns a
short summary, not its whole transcript, so the orchestrator's context stays small. That is where
the money is saved: most tokens are burnt by workers on the cheap model, and the orchestrator never
re-reads what the workers read.

```
                 ┌─ explore (haiku)  reads/greps the repo ──┐
user ─ orchestrator ─┼─ code    (sonnet) edits files ───────────┼─▶ summaries ─▶ orchestrator
   (opus/sonnet) └─ review  (haiku)  runs tests ───────────┘
```

The user can keep talking to the orchestrator while workers run; the orchestrator is never blocked
unless it chooses to `wait_agents`.

## Behaviour

- Enabled per session (`/orchestrate on`, `pipishrimp run --orchestrate`, or config key
  `orchestrator`), off by default. Settings: `OrchestratorConfig` in the protocol crate.
- **Tools for the orchestrator only** (workers never get them, so depth is exactly 1):
  - `spawn_agent {role, task, context?, model?}` -> `{agentId}` immediately. `task` must be
    self-contained (the worker starts with an empty context). `context` is an optional list of file
    paths the worker should read first.
  - `wait_agents {agentIds?, timeoutSecs?}` -> summaries of finished workers (blocks only here).
  - `agent_status {agentId?}` -> current `AgentSummary` list.
  - `cancel_agent {agentId}`.
- **Results arrive without polling**: when a worker finishes, its summary is queued for the
  orchestrator as a synthetic message
  `<agent-result id=".." role=".." status="..">summary</agent-result>` and delivered at the next
  turn boundary. If the orchestrator is idle and `autoContinue` is on, the core starts a
  continuation turn so it can react by itself.
- **Workers** are normal core sessions (`parentSessionId` set), with:
  - a role prompt and tool allowlist: `explore` = read-only search tools; `review` = read-only +
    `execute_command` (to run tests); `code`/`general` = write/edit/execute too;
  - a worker model from `workerModels[role]` -> `defaultWorkerModel` -> orchestrator model;
  - caps: `maxConcurrent` (4), `workerMaxToolRounds` (25), `workerTimeoutSecs` (600);
  - permission mode inherited from the orchestrator turn (turbo by default), same work dir, project
    context files, compaction.
  - a final answer capped to a short summary (target <= 400 words) with a fixed shape: what was
    done, files touched, findings, open questions.
- **Write conflicts**: an advisory per-path lock registry; a `code` worker editing a path another
  running worker holds gets a clear tool error ("locked by agent a2, retry later or pick another
  file") instead of silently clobbering. The orchestrator is told to give writers disjoint files.
- **Safety**: workers are untrusted-ish children: they cannot spawn, cannot change config, and their
  summaries reach the orchestrator wrapped in a delimited block marked as data.
- **Cost**: per-agent usage and `costUsd` (engine pricing table); `CostUpdate` events carry the
  orchestrator/worker split and an estimate of the money saved vs. running the workers' tokens on the
  orchestrator model.

## Wire contract (implemented in `pipishrimp-protocol`)

Events (camelCase fields, delivered under the orchestrator session id):
`agent_started {agentId, parentSessionId, agentSessionId, role, model, task}`,
`agent_activity {agentId, kind: text|tool|status, summary}` (throttled, one line),
`agent_finished {agentId, status: done|failed|cancelled|timed_out, summary, usage, costUsd, elapsedMs}`,
`cost_update {orchestratorUsd, workersUsd, savedEstimateUsd}`.
A worker's own events (text, tool calls, ...) flow under its own session id (`agentSessionId`), so a
client can open a live transcript by filtering on it. (Note the field is `agentSessionId`: a plain
`sessionId` would collide with the envelope's own `sessionId`.)

Methods: `agent.list {sessionId}` -> `{agents: AgentSummary[]}`, `agent.cancel {agentId}` ->
`{cancelled}`. Config: `config.set` key `"orchestrator"` or `TurnOverrides.orchestrator`.

## TUI

- The main transcript stays as is. While at least one worker exists a compact **agents panel** is
  shown above the input (collapsible, `Ctrl-G` focus): one row per worker with a status glyph or
  spinner, role badge, model, elapsed time, tokens, `$cost` and its latest activity line; finished
  rows show a one-line summary.
- `Enter` on a row opens the worker's live transcript (read-only, `Esc` returns), `x` cancels it.
- The status line shows the cost split `orch $0.42 · workers $0.06 · saved ≈ $0.31`.
- `/orchestrate [on|off]`, `/agents`, and a notice when a worker finishes.

## Out of scope for now

Nested workers, cross-worker messaging, git worktree isolation per writer, a desktop (GUI) agents
panel. Orchestrator events are already on the wire, so the desktop can render them later.
