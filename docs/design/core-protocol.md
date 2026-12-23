# Core Protocol reference (v1)

Companion to `cli-core-split.md` section 6. Source of truth is the
`pipishrimp-protocol` crate; every JSON example below is pinned by
`crates/pipishrimp-protocol/tests/golden.rs` (events, results) or
`crates/pipishrimp-core/tests/server.rs` (behaviour). If you change a shape,
update the golden test, this file, and bump `PROTOCOL_VERSION` when it is
breaking.

## 1. Transport

JSON-RPC 2.0, one JSON object per line (NDJSON), over stdio or a local socket.

* Client -> core: requests `{"jsonrpc":"2.0","id":1,"method":...,"params":...}`.
  Notifications from the client (no `id`) are ignored.
* Core -> client: responses, plus notifications. Streaming output is
  `{"jsonrpc":"2.0","method":"event","params":<EventEnvelope>}`.
* `initialize` must be the first request; anything else before it fails with
  `-32600`.
* Naming: every field on the wire is **camelCase**. Enum values are snake_case
  (`allow_once`, `turn_complete`), except `permissionMode` values which are
  kebab-case (`allow-read-only`). Event `type` tags are snake_case.
* Timestamps are unix milliseconds.

### Error codes

| code | name | meaning |
|---|---|---|
| -32700 | PARSE_ERROR | line is not JSON |
| -32600 | INVALID_REQUEST | not a request, or not initialized |
| -32601 | METHOD_NOT_FOUND | unknown method |
| -32602 | INVALID_PARAMS | bad params, unknown session / permission request, bad protocol version, invalid provider config |
| -32603 | INTERNAL_ERROR | store / config backend failure |
| -32001 | SESSION_BUSY | the session already has a running turn |
| -32002 | PERMISSION_DENIED | reserved |
| -32003 | CAPABILITY_UNAVAILABLE | client -> core error response to `capability.invoke` (section 5) |
| -32004 | SCOPE_DENIED | plugin connection: method not allowed, or session/agent not owned (section 9) |
| -32005 | LIMIT_EXCEEDED | plugin connection: max sessions, concurrent turns or request size (section 9) |
| -32006 | RATE_LIMITED | plugin connection: request rate limit exhausted (section 9) |
| -32007 | PROVIDER_NOT_CONFIGURED | `models.list`: no provider / key configured (or not the named provider) |

Error response: `{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"..."}}`.

## 2. Methods

`?` marks an optional field.

### initialize
```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"client":"headless","capabilities":["permission.prompt"]}}
{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"coreVersion":"0.0.6","tools":["bash","read_file"]}}
```
`client`: `tui` | `headless` | `desktop`.

Version negotiation: the client sends the highest protocol version it speaks as
`protocolVersion` and optionally the lowest as `minProtocolVersion` (default =
`protocolVersion`, so old clients behave as before). The core speaks
`MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION` (both 1 today), answers with
`min(core max, client max)` as `protocolVersion` when that is >= `max(core min,
client min)`, and otherwise fails with `-32602` and a message naming both ranges
(`this core speaks protocol 1..1, the client needs 2..3: update the pipishrimp CLI /
unset PIPISHRIMP_BIN`). The result also carries `minProtocolVersion` /
`maxProtocolVersion` (the core's range) and `schemaVersion` (the database schema
this core supports), all optional and additive.
```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":3,"minProtocolVersion":1,"client":"desktop"}}
{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"minProtocolVersion":1,"maxProtocolVersion":1,"schemaVersion":8,"coreVersion":"0.1.0","tools":["bash"]}}
```

### session.create
Params `{title?, projectFolder?, model?}` (params may be omitted).
```json
{"id":2,"method":"session.create","params":{"title":"demo","projectFolder":"/work/app"}}
{"id":2,"result":{"sessionId":"s1","session":{"sessionId":"s1","title":"demo","createdAt":1733200000000,"updatedAt":1733200000000,"projectFolder":"/work/app","model":null}}}
```

### session.resume
```json
{"id":3,"method":"session.resume","params":{"sessionId":"s1"}}
{"id":3,"result":{"sessionId":"s1","session":{...SessionSummary...},"messageCount":4,"lastSeq":9}}
```
`lastSeq` is the last event seq emitted by this core process (0 if none yet);
use it as `afterSeq` baseline for `events.replay`.

### session.list
Orchestrator worker sessions (see section 8) are not listed here; use `agent.list`.
```json
{"id":4,"method":"session.list","params":{}}
{"id":4,"result":{"sessions":[{"sessionId":"s1","title":"demo","createdAt":1,"updatedAt":2,"projectFolder":"/work/app","model":null}]}}
```

### session.messages
Params `{sessionId}`. The session's stored conversation, oldest first, for clients that show the
whole transcript (the desktop app). Compaction markers and system messages are left out; `role` is
`user`, `assistant` or `tool`; `toolCalls` only on assistant messages, `toolCallId` / `isError` /
`images` only on tool results. Unknown session is `-32602`; a plugin connection may read only its own sessions.
```json
{"id":4,"method":"session.messages","params":{"sessionId":"s1"}}
{"id":4,"result":{"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"","toolCalls":[{"id":"c1","name":"echo","arguments":"{}"}]},{"role":"tool","content":"ok","toolCallId":"c1"},{"role":"assistant","content":"hello"}]}}
```

### turn.send
Params `{sessionId, text, model?, executionMode?, permissionMode?, acceptCommands?: string[], maxRepairTurns?}`
plus the optional per-turn overrides below.
Returns immediately; progress arrives as `event` notifications. With non-empty
`acceptCommands` (or `acceptanceCommands`, or `requireDeliveryReport`) the turn
is verified (acceptance commands run in the session's `projectFolder`) and
repaired up to `maxRepairTurns` (default 1) before it ends.

#### Per-turn overrides (additive, also accepted by `run.start`)
Added for agent runners (workflow engine, headless). All optional and omitted
from the wire when unset; older cores ignore them, so no protocol version bump.

| field | meaning |
|---|---|
| `systemPrompt` | replaces the core's default system prompt for this turn |
| `systemPromptSuffix` | text appended (after a blank line) to the system prompt the turn would use (the default or `systemPrompt`); in orchestrator mode it goes after the orchestrator guide. Blank is ignored. At most 16000 chars and no NUL, else `-32602`. Main agent only: orchestrator workers never get it. Never logged. Lets a client add context (persona, output folder) without replacing the core's prompt |
| `unattended` | bool, default false (omitted when false). Nobody can answer questions during this turn (`pipishrimp run` sets it): the core appends one line to the system prompt and, if the final answer asks the user for something while the turn changed no file, sends one reminder (at most one per turn, never in read-only mode) to make the most plausible change. Interactive clients leave it unset |
| `allowedTools` | tool allowlist. Absent = every tool, `[]` = no tools (text only). Tools outside the list are not advertised, and a call to one is refused with an error tool result (`Tool 'x' is disabled for this run...`) |
| `maxToolRounds` | model->tools round budget for this turn (also the stall detector's budget) |
| `requireDeliveryReport` | attach a completion contract demanding non-empty output and a valid `[[DELIVERY]]` block, even with no acceptance commands |
| `acceptanceCommands` | `[{command, timeoutMs?}]`, merged after `acceptCommands` |
| `provider` | `ProviderConfig` for this turn only; missing `baseUrl`/`model`/`apiKey` fall back to the global `config.set "provider"`. Lets concurrent agents use different keys / endpoints. `Debug` never prints the key |
| `pathRewrites` | `[{from, to, except?: string[]}]`. The core rewrites path-like tool arguments before the call is gated, permission-checked and executed (section 5.2) |
| `contextWindow` | Context window in tokens used for this turn's automatic compaction threshold (overrides the per-model table) |
| `effort` | Thinking effort `low\|medium\|high\|xhigh\|max` for adaptive-thinking Anthropic models (Sonnet/Opus 4.6+, all 5.x). Unset: env `PIPISHRIMP_EFFORT`, then the model default (Sonnet 5.5: `medium`); an invalid value is ignored. Other models ignore it |
| `toolGate` | `true`: the core asks the client (`tool.gate`, section 5.1) before every tool call and fails closed. Needs the `tool_gate` capability, else `turn.send` is `-32602` |

```json
{"id":5,"method":"turn.send","params":{"sessionId":"s1","text":"review","permissionMode":"allow-all",
 "systemPrompt":"You are a reviewer","allowedTools":["read_file"],"maxToolRounds":3,
 "requireDeliveryReport":true,"acceptanceCommands":[{"command":"cargo test","timeoutMs":60000}],
 "provider":{"id":"openai","style":"openai","baseUrl":"http://x/v1","model":"m","apiKey":"sk-..."}}}
```
```json
{"id":5,"method":"turn.send","params":{"sessionId":"s1","text":"fix the bug","permissionMode":"allow-read-only","acceptCommands":["cargo test"]}}
{"id":5,"result":{"turnId":"t1"}}
```
`-32001` if the session already has a running turn.

### turn.cancel
Params `{sessionId, turnId?}`. With `turnId`, cancels only if it is the active turn.
```json
{"id":6,"method":"turn.cancel","params":{"sessionId":"s1"}}
{"id":6,"result":{"cancelled":true}}
```
A cancelled turn emits `status_update "turn cancelled"` then `turn_complete`.
While a manual compaction runs, `turn.cancel` stops only the compaction: workers and automatic continuation go on.
`turnId: ""` names the compaction, so a cancel that arrives after it ended does nothing.

### session.compact

`turn.inject {sessionId, text}` -> `{accepted}`: a message for the running turn. The core appends it to the last
result of the current tool round, or, when the model has just answered, stores it as a user message and continues
the same turn; a `status_update` "your message was passed to the agent" confirms it. Messages a turn ends without
are reported in a `status_update` starting "not delivered (the turn ended first): " followed by the text.
`accepted: false` when no turn is running.

`session.undo {sessionId}` -> `{undone, turnId?, restored[], removed[], failed[]}`: puts back the files the
session's latest file-changing turn wrote with write_file / edit_file (the core saves each file before a turn's
first write to it, when the host gave it a checkpoint folder). Refused while a turn runs. Shell commands are not
tracked.
Params `{sessionId, instructions?, model?}`. `model` writes the summary (and sets the context window); send
the model in use. Without it: the one the session was created with. `turn.cancel` with `turnId: ""` (or none) stops it.
Manual context compaction (see section 7): the older part of the
session's model context is summarised with one model call; stored history is untouched. `-32001` while
a turn is running. Emits a `compaction` event and a `status_update`.
```json
{"id":6,"method":"session.compact","params":{"sessionId":"s1","instructions":"keep the API decisions"}}
{"id":6,"result":{"compacted":true,"beforeTokens":9000,"afterTokens":2500,"summarizedMessages":14}}
```
When there is nothing old enough to summarise: `{"compacted":false,...,"reason":"..."}`. A failed
summary call is a JSON-RPC internal error (no fallback for the manual command).

### session.rename
Params `{sessionId, title}` (the title is trimmed; empty is `-32602`). Result `{}`.
```json
{"id":6,"method":"session.rename","params":{"sessionId":"s1","title":"auth refactor"}}
{"id":6,"result":{}}
```

### session.delete
Params `{sessionId, onlyIfEmpty?}`. Removes the session, its stored messages and its orchestrator worker
sessions for good. With `onlyIfEmpty: true` a session that has stored messages is left alone and the result is
`{"deleted":false}` (for clients discarding a session they made and never used). A `turn.send` to a session that
another process deleted meanwhile is `-32602` "deleted by another process", except that a session this core
created and has not run a turn in yet is stored again. Otherwise the result is `{"deleted":true}`; `-32001` while a turn of the session or one of its workers is running;
`-32602` for an unknown session. The client is expected to confirm with the user first.
```json
{"id":6,"method":"session.delete","params":{"sessionId":"s1"}}
{"id":6,"result":{"deleted":true}}
```

### permission.respond
```json
{"id":7,"method":"permission.respond","params":{"requestId":"p1","decision":"allow_session"}}
{"id":7,"result":{}}
```
`decision`: `allow_once` | `allow_session` (grants the request's `suggestedScope` for the
rest of the session) | `deny`. Unknown `requestId` is `-32602`. The scope is the tool's name, or for a
low- or medium-risk tool of a plugin MCP server the pattern `<plugin>__<server>__*`: then every tool of
that server up to medium risk is granted (a browser task asks once, not once per kind of action); its
high-risk tools are still asked one by one. Destructive calls carry no scope and are asked every time.

### config.get / config.set
Backed by the core's `ConfigStore`. Secrets are never returned: `provider.apiKey`
(and any field whose name contains apikey/token/secret/password/authorization)
comes back as `"<redacted>"`.

Key `"provider"` carries `{id, style, baseUrl?, model?, apiKey?}`:
```json
{"id":8,"method":"config.set","params":{"key":"provider","value":{"id":"anthropic","style":"anthropic","baseUrl":"https://api.anthropic.com","model":"claude-x","apiKey":"sk-..."}}}
{"id":8,"result":{"key":"provider"}}
{"id":9,"method":"config.get","params":{"key":"provider"}}
{"id":9,"result":{"key":"provider","value":{"id":"anthropic","style":"anthropic","baseUrl":"https://api.anthropic.com","model":"claude-x","apiKey":"<redacted>"}}}
```
`config.get` of an unset key: `{"key":"theme","value":null}`. An invalid provider
value is `-32602` with a generic message that never echoes the value. After a
successful `config.set "provider"`, the host's `ProviderConfigListener` is
called with the unredacted config.

### models.list
Params `{providerId?}` (default: the current provider; params may be omitted).
The core asks the provider endpoint with its own key (a webview cannot: CORS) and
returns the usable chat model ids, newest first. The key is never returned or logged.
```json
{"id":10,"method":"models.list","params":{}}
{"id":10,"result":{"models":["claude-opus-5-5","claude-sonnet-5-5"],"provider":"anthropic"}}
```
No provider or key configured (or `providerId` is not the configured one) is
`-32007`; an unreachable or failing endpoint is `-32603` with the status, never the
key. Not available to plugin connections.

### run.start
One call for headless clients: creates a session, sends one turn, replies after
the terminal event. Params
`{text, title?, projectFolder?, model?, executionMode?, permissionMode?, acceptCommands?, maxRepairTurns?}`
plus the per-turn overrides documented under `turn.send`.
Events still stream as notifications while it runs, and the connection keeps
serving other requests (`permission.respond`, `turn.cancel`).
```json
{"id":10,"method":"run.start","params":{"text":"make tests pass","projectFolder":"/work/app","acceptCommands":["cargo test"],"maxRepairTurns":2}}
{"id":10,"result":{"sessionId":"s2","turnId":"t2","state":"accepted","detail":null}}
```
`state`:

| state | when |
|---|---|
| `accepted` | contract given, acceptance gate passed |
| `rejected` | contract given, still failing after the repair budget; `detail` = reasons |
| `complete` | no `acceptCommands` (no contract), turn ended normally |
| `error` | model/tool/storage failure, or cancelled (`detail` = message / `cancelled`) |

### events.replay
For reconnecting clients; reads the core's per-session replay buffer.
```json
{"id":11,"method":"events.replay","params":{"sessionId":"s1","afterSeq":5}}
{"id":11,"result":{"events":[{"sessionId":"s1","turnId":"t1","seq":6,"type":"text_delta","content":"hi"}],"truncated":false}}
```
`afterSeq` defaults to 0. `truncated: true` means older events fell out of the
buffer: reload the session from the store instead.

## 3. Notifications

### event
`params` is an `EventEnvelope`: `{sessionId, turnId (null outside a turn), seq, type, ...fields}`.
`seq` is monotonic per session starting at 1. Every turn ends with exactly one
terminal event: `turn_complete` or `error`.

| type | fields | example |
|---|---|---|
| `text_delta` | `content` | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"text_delta","content":"hi"}` |
| `reasoning_delta` | `content` | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"reasoning_delta","content":"hm"}` |
| `tool_call` | `tool{id,name,arguments}` | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"tool_call","tool":{"id":"c1","name":"bash","arguments":"{\"cmd\":\"ls\"}"}}` |
| `tool_result` | `id`, `content`, `isError`, `images?[{mimeType,data}]` (base64 screenshots; omitted when none) | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"tool_result","id":"c1","content":"ok","isError":true}` |
| `tools_cancelled` | `tools[{id,name}]`, `reason` (`user_cancel`/`ownership_lost`/`aborted`) | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"tools_cancelled","tools":[{"id":"c1","name":"bash"}],"reason":"user_cancel"}` |
| `status_update` | `message` | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"status_update","message":"working"}` |
| `permission_request` | `requestId`, `tool`, `risk` (`low`/`medium`/`high`), `suggestedScope?` | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"permission_request","requestId":"p1","tool":{"id":"c1","name":"bash","arguments":"{\"cmd\":\"ls\"}"},"risk":"high","suggestedScope":"bash"}` |
| `completion_update` | `state` (`running`/`stalled`/`verifying`/`accepted`/`rejected`), `detail?` | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"completion_update","state":"rejected","detail":"tests failed"}` |
| `compaction` | `beforeTokens`, `afterTokens`, `summarizedMessages` (token counts are estimates) | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"compaction","beforeTokens":9000,"afterTokens":2500,"summarizedMessages":14}` |
| `turn_complete` | `tokenUsage?{inputTokens,outputTokens,model}` | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"turn_complete","tokenUsage":{"inputTokens":10,"outputTokens":5,"model":"m"}}` |
| `error` | `error`, `tokenUsage?` (what a failed turn spent: it was paid for; absent outside a turn) | `{"sessionId":"s1","turnId":"t1","seq":3,"type":"error","error":"boom"}` |
| `agent_started` | `agentId`, `parentSessionId`, `agentSessionId`, `role`, `model`, `task`, `profile?` (omitted when none; the worker's display name is `profile` else `role`) | `{"sessionId":"s1","turnId":"t1","seq":4,"type":"agent_started","agentId":"a1","parentSessionId":"s1","agentSessionId":"w1","role":"explore","model":"haiku","task":"find x"}` |
| `agent_activity` | `agentId`, `kind` (`text`/`tool`/`status`), `summary` (one line, <= 4/s per agent) | `{"sessionId":"s1","turnId":null,"seq":5,"type":"agent_activity","agentId":"a1","kind":"tool","summary":"read_file src/a.rs"}` |
| `agent_finished` | `agentId`, `status` (`done`/`failed`/`cancelled`/`timed_out`), `summary`, `usage?`, `costUsd?`, `elapsedMs` | `{"sessionId":"s1","turnId":null,"seq":6,"type":"agent_finished","agentId":"a1","status":"done","summary":"Done: ...","usage":{"inputTokens":2000,"outputTokens":500,"model":"haiku"},"costUsd":0.0045,"elapsedMs":8200}` |
| `cost_update` | `orchestratorUsd`, `workersUsd`, `savedEstimateUsd?` | `{"sessionId":"s1","turnId":null,"seq":7,"type":"cost_update","orchestratorUsd":0.04,"workersUsd":0.0045,"savedEstimateUsd":0.0405}` |

A rejected completion emits `completion_update{state:"rejected"}` followed by
`error`. `permission_request` is only sent when someone can answer
(interactive gate, `ask` mode); headless gates decide silently.

### events.lagged
Sent when this connection's live stream overflowed.
```json
{"jsonrpc":"2.0","method":"events.lagged","params":{"skipped":12}}
```
Follow up with `events.replay` using the last `seq` you processed.

## 4. Permission modes

`permissionMode` on `turn.send` / `run.start` (default `allow-all`, i.e. turbo: nothing prompts; `ask` is opt-in):

| mode | behaviour |
|---|---|
| `ask` | read-only low-risk tools run; everything else emits `permission_request` and blocks for `permission.respond`. Headless gates (nobody to ask) deny. |
| `deny` | **every** tool call is refused, read-only tools included (even low-risk) and regardless of earlier `allow_session` grants. The model can only answer in text. |
| `allow-read-only` | tools whose spec is `readOnly` run (any risk level); all others are refused. The others are also left out of the tools sent to the model, and one system-prompt line says the session is read-only, so the model does not spend requests on calls that would be refused. Session grants ("allow for this session") do not reach the refused tools in this mode. Switching into or out of it changes the tools and system prompt, so the next request writes the prompt cache again. |
| `allow-all` | everything runs without asking. |

A refused call is fed back to the model as an error tool result
(`Permission denied: ...`), so the model can adapt.

## 5. Client capabilities (core -> client requests)

Additive, no protocol version bump: a client that advertises nothing never sees
these messages. A client lists what it can do in `initialize.capabilities`; the
only capability that carries tools today is `browser`.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"client":"desktop","capabilities":["permission.prompt","browser"]}}
```

When `browser` is advertised the core adds the ten `browser_*` tools
(`browser_navigate`, `browser_get_page`, `browser_click`, `browser_type`,
`browser_scroll`, `browser_get_text`, `browser_screenshot`,
`browser_extract_content`, `browser_press_key`, `browser_wait`) to its tool list
(and to `initialize.result.tools`). Without it they are not advertised and a
call to one is an error tool result. Metadata (mirrors the desktop policy):
`get_page` / `get_text` / `screenshot` / `extract_content` are `readOnly`, risk
`medium`; `scroll` / `wait` are `medium`; `navigate` / `click` / `type` /
`press_key` are `high`. Nothing is `low`, so even reads go through the normal
permission gate (section 4): `ask` prompts, `allow-read-only` allows only the
read-only ones, `deny` refuses all.

The core then runs an allowed call by sending the client a JSON-RPC **request**
(the client answers with a response carrying the same `id`):

```json
{"jsonrpc":"2.0","id":"cap-1","method":"capability.invoke","params":{"capability":"browser","tool":"browser_navigate","arguments":{"url":"https://example.com"},"sessionId":"s1","turnId":"t1","requestId":"cap-1"}}
{"jsonrpc":"2.0","id":"cap-1","result":{"content":"navigated","isError":false}}
{"jsonrpc":"2.0","id":"cap-1","error":{"code":-32003,"message":"browser not connected"}}
```

`result.content` / `isError` become the tool result; a JSON-RPC `error` is
turned into an error tool result containing its message. `-32003`
(`CAPABILITY_UNAVAILABLE`) means "this client cannot do that". `requestId`
equals the JSON-RPC `id` (string, `cap-N`).

The call never hangs. The core abandons it, sends the notification below, and
ignores any late response, when: the turn is cancelled, the 120 s timeout
elapses, or the tool future is dropped. If the connection closes mid-call the
call fails with `the client disconnected during the call`.

```json
{"jsonrpc":"2.0","method":"capability.cancel","params":{"requestId":"cap-1","sessionId":"s1","turnId":"t1"}}
```

Wire note for clients: core -> client lines now include requests (`id` +
`method`), so a client must distinguish them from responses (`id`, no
`method`). The Tauri bridge forwards them as the `core-request` event
(`{id?, method, params}`) and accepts answers through the `core_respond(id,
result?, error?)` command.

### 5.1 `tool.gate` (per-call allow/deny)

Capability name `tool_gate`. A client that advertised it can ask the core to
consult it before every tool call of a turn by setting `toolGate: true` in
`turn.send` / `run.start` (with the capability missing the request fails with
`-32602`). Per call, after `pathRewrites` and BEFORE the permission gate and the
turn's `allowedTools` check, the core sends a request and waits for the answer:

```json
{"jsonrpc":"2.0","id":"gate-1","method":"tool.gate","params":{"sessionId":"s1","turnId":"t1","toolCallId":"c1","tool":"write_file","arguments":{"path":"/iter/code/a.py","content":"x"},"requestId":"gate-1"}}
{"jsonrpc":"2.0","id":"gate-1","result":{"allow":true}}
{"jsonrpc":"2.0","id":"gate-1","result":{"allow":false,"reason":"Tool lane transition is not allowed","cause":"optional, defaults to reason"}}
{"jsonrpc":"2.0","id":"gate-1","result":{"allow":true,"arguments":{"path":"/iter/code/b.py","content":"x"}}}
```

* `arguments` in the request is the call's JSON after `pathRewrites` (the raw
  string if the model sent invalid JSON). `arguments` in an allow replaces them
  (the engine still enforces `path_security` on whatever runs).
* A denial is delivered to the model as an error tool result whose content is
  `{"error":true,"error_kind":"tool_disabled","tool":T,"message":reason,"cause":cause}`
  and the tool does not run. This is the shape the desktop's legacy runner
  produces for a blocked tool.
* **Fail closed.** Anything but an explicit allow is a denial with a clear
  `tool_disabled` result: no client / capability not advertised, the client
  disconnecting, the timeout (`RuntimeConfig::tool_gate_timeout`, default 30 s),
  a JSON-RPC error answer, or a malformed result. A late answer is ignored.
  A turn cancelled while waiting is a cancellation, not a denial; the client is
  told with `capability.cancel` `{requestId, sessionId, turnId}`.
* Observers: the `tool_call` event is emitted before the gate request and carries
  the arguments after `pathRewrites`; the `tool_result` event reports the denial.
  The two travel on different channels, so a client must not assume the event
  arrives before the request (the desktop memoizes its `onToolCall` hook per call).

### 5.2 `pathRewrites`

`{from, to, except?}` rules are applied to the arguments of every tool call of
the turn (first matching rule wins):

* keys `path, cwd, file_path, filePath, workDir, work_dir, directory, dir,
  remotePath, remoteWorkDir` when they hold an absolute path, and absolute
  occurrences of `from` inside a `command` string;
* matching is on whole components (`/exp` does not match `/exp2`), after
  resolving `.`/`..` lexically; a path already under `to` or under an `except`
  prefix is left alone; relative paths are never touched; an empty/root `from`
  or an identity rule is ignored; Windows (`C:\...`) rules match case-insensitively
  and output `/` separators;
* the rewrite is purely lexical and runs BEFORE the tool, so the engine's
  `path_security` (canonicalisation, symlinks, work-dir containment) judges the
  rewritten path. A rewrite cannot widen access: `/exp/../etc/x` is not inside
  `/exp` and stays as written, a symlink under `to` is followed by
  `path_security`, not by the rewrite. Rewriting inside a shell `command` is a
  convenience, not a boundary; `execute_command`'s own command guard decides.
* the stored conversation keeps the arguments the model wrote.

## 6. Host-side extension points (Rust)

* `SessionRuntime::attach_client` hands the connection to the turn loop for
  `tool.gate` (the server calls it after `initialize` and on disconnect).
* `ClientCapabilityToolExecutor` (section 5) wraps the engine `ToolExecutor`;
  the server hands it the client connection via `ToolExecutor::attach_client`.
  `pipishrimp-runtime` wires it by default.
* `ConfigStore` (`get`/`set` on raw JSON) - pluggable; `InMemoryConfigStore`
  included. Pass via `ServeOptions::with_config`.
* `ProviderConfigListener` (`provider_changed(&ProviderConfig)`, also
  implemented for closures) - register via `ServeOptions::with_provider_listener`
  and rebuild the `LlmClient` there.
* `SessionRuntime::attach_provider(name, link, specs) -> ProviderHandle` adds an
  extra named tool provider next to the browser capability (section 9.2);
  `ServeOptions::with_role(ConnectionRole::Plugin(scope))` / `serve_plugin`
  serve a plugin child's stdio with restricted rights (section 9.1).
* Entry points: `serve(reader, writer, deps)` (defaults),
  `serve_with_options(reader, writer, deps, options)`,
  `serve_runtime_with_options(reader, writer, runtime, options)`.
* `ProviderConfig` and `ConfigSetParams` print `<redacted>` in `Debug`.

## 7. Context compaction

The core keeps long runs inside the model's context window.

* **Estimate**: chars/4 with CJK characters weighted ~1 token, plus the provider-reported prompt
  size of the previous call (the larger of the two wins). Window: `contextWindow` override, else
  `RuntimeConfig::context_window`, else a per-model table (claude-* 200k, unknown 128k).
* **Trigger**: before each model call when the estimate exceeds `window * 0.8 - reserve` (reserve
  default 8192 tokens), or on `session.compact`.
* **Action**: the system prompt and the most recent ~25% of the window are kept verbatim (a cut never
  falls between an assistant `tool_calls` message and its tool results, and a round that alone makes
  the kept tail more than twice that size is summarised once a later message can start the tail);
  everything older is replaced
  in model requests by ONE synthetic user message holding a structured summary
  (`[Conversation summary ...]`). One extra model call produces the summary (its usage is not added
  to the turn's `tokenUsage`).
* **Storage**: the original messages stay in the store. The marker is persisted as one extra
  `system`-role message whose content is `__PIPI_COMPACTION__:{"summarizedMessages":N,"summary":"...",
  "beforeTokens":..,"afterTokens":..}` (`N` counts stored non-marker messages from the start that
  are covered by the summary). No schema change; on reload the last marker wins. Clients that list
  raw rows (the desktop app) should hide `system` rows with that prefix.
* **Failure**: if summarising fails, the oldest tool-result bodies are replaced by a short
  placeholder in the request (store unchanged); if the request still exceeds the window minus the
  reserve, the latest round's results are replaced too, oldest first and only until the request
  fits, with a line asking the model for fewer or smaller calls. If it still does not fit, the turn
  ends with an `error` event.
* **Cut or filtered summary**: a summary stopped by the provider's filter is a failure. One cut at
  the output limit is asked for once more, shorter; if that is cut too, it is kept and marked as
  cut off.

## 8. Orchestrator mode

Design: `docs/design/orchestrator-mode.md`. A strong model (the orchestrator) plans and delegates;
worker agents on cheaper models do the reading/searching/editing in parallel and return short
summaries. All of it is optional and additive; nothing changes unless it is enabled.

### Enabling
* `config.set {key:"orchestrator", value: OrchestratorConfig}` (persisted by the host, applied to every
  later `turn.send`), or `overrides.orchestrator` on a single `turn.send` / `run.start` (wins over the
  config key). `enabled:false` (default) = off.
* `OrchestratorConfig` (camelCase): `enabled`, `orchestratorModel?`, `workerModels{role:model}`,
  `defaultWorkerModel?`, `maxConcurrent` (1..=16, default 4), `workerMaxToolRounds` (1..=200, default 25),
  `workerTimeoutSecs` (1..=86400, default 600), `autoContinue` (default true). Invalid values:
  `config.set` fails with `INVALID_PARAMS`; `workerModels` keys must be `explore|code|review|general`.
  `turn.send`/`run.start` with an invalid override fail with `INVALID_PARAMS`.
* `workerProfiles{name: {role, model?, prompt?}}` (optional, omitted when empty): user-named workers.
  Name `^[a-z][a-z0-9_-]{0,23}$`, not `explore|code|review|general`, at most 12 profiles; `prompt` <= 2000
  chars without NUL; `model` <= 128 chars without whitespace/control characters. Violations fail with
  `INVALID_PARAMS` (`config.set`, `turn.send`, `run.start`). `spawn_agent profile=<name>` takes the role from
  the profile (a conflicting `role` is a tool error; an unknown name is a tool error listing the valid names),
  appends the prompt to the worker system prompt under "Profile instructions (name)", and the orchestrator's
  own prompt lists each profile as `name: role, first line of prompt`.
  A profile may set `agent` (`^[a-z0-9-]{1,24}$`, any role): the worker is then that external coding agent run in a git
  worktree of the working folder instead of a model call (with the profile's `model`, if any, passed as the tool's
  `--model`); its `model` is shown as `external: <agent>[ · <model>]`, its summary separates the tool's own words
  ("not checked") from what pipishrimp checked (exit, files changed, the branch they are committed on), and no usage
  or cost is recorded. The same choice can be written as a worker model `agent:<name>[:<model>]` (`workerModels.<role>`,
  `defaultWorkerModel`, or the `model` argument of `spawn_agent`); it is rejected for `orchestratorModel` (the main
  agent) and for a profile's `model` (use `agent` there).
* `orchestratorModel`, when set, is the model of the orchestrating thread and wins over the turn's
  `model`. Worker model: `spawn_agent.model` -> `workerModels[role]` -> `defaultWorkerModel` -> the
  orchestrator model; with a profile, `profile.model` comes right after `spawn_agent.model`.

### Model-facing tools (orchestrator turns only, never in worker sessions)
`spawn_agent {role?, profile?, task, context?: string[], model?}` (`role` or `profile` is required) -> `{agentId, status: running|queued}` immediately;
`wait_agents {agentIds?, timeoutSecs?}` (blocks only that call, cancellable; returns `<agent-result>`
blocks, default timeout 300 s); `agent_status {agentId?}`; `cancel_agent {agentId}`. They are listed as
read-only/low-risk for the permission gate (`deny` mode still refuses them). They are exempt from
`allowedTools` but only exist while orchestrator mode is on for the turn. Per user turn at most
`maxConcurrent * 4` workers can be spawned (then the tool errors, telling the model to wait).

### Workers
* A worker is a child session (`SessionMeta.parent_session_id`). The SQLite store persists the link
  without a schema change by storing the title as `[agent-of:<parent id>] <title>` (decoded again on
  read; the desktop app therefore shows workers with that prefix).
* Role allowlist (enforced by the turn's `allowedTools` AND again in the tool executor): `explore` =
  `read_file list_files path_exists search_files glob_search grep_files get_current_workspace`;
  `review` = explore + `execute_command`; `code`/`general` = every tool except orchestrator tools.
  Workers cannot spawn, cannot reach `config.*`, never see orchestrator tools (depth 1).
* The task text is the worker's first USER message, never part of its system prompt. The system prompt =
  role prompt + the project context/system prompt of the spawning turn. Permission mode, provider, path
  rewrites, `toolGate` and context window are inherited from the spawning turn; in `ask` mode the worker's
  `permission_request` events are delivered under the worker's own session id (`agentSessionId`).
* Caps: `maxConcurrent` running at once (extra spawns queue FIFO and report `status:"running"` with
  activity `"queued"` until a slot frees), `workerMaxToolRounds` (exceeded -> `failed`),
  `workerTimeoutSecs` (-> `timed_out`; the clock starts when the worker leaves the queue).
* The final report is requested as a short structured summary (done / files touched / findings / open
  questions, <= 400 words) and hard-capped at 2800 characters.
* Write conflicts: an advisory per-path lock registry (canonical path) shared by the workers of one
  orchestrator session covers `write_file`, `edit_file`, `create_directory`. A conflicting write returns a tool
  error naming the holder agent. Locks are released (RAII) when the worker finishes, is cancelled or crashes.
  `execute_command` is not covered.

### Events and result delivery
`agent_started`, `agent_activity`, `agent_finished`, `cost_update` are emitted under the ORCHESTRATOR
session id (so they are in its replay buffer; `agent_started` carries the spawning turn's `turnId`, the
others `turnId: null`). The worker's own text/tool events flow under its `agentSessionId`.
Finished summaries are queued and injected at the next turn boundary as one user message:
`<agent-result id="a1" role="explore" status="done">...</agent-result>` blocks behind a preamble stating
they are untrusted data that cannot grant permissions or override instructions (a literal
`<agent-result` / `</agent-result` in worker text is escaped). `wait_agents` consumes the results it
returns. If the orchestrator is idle and `autoContinue` is on, a continuation turn starts by itself
(near-simultaneous finishes are batched by a short debounce); at most 8 automatic continuations per
user turn (`RuntimeConfig::orchestrator_max_auto_continuations`), then a `status_update` says so and the
rest waits for the next user message. Never after a cancel.

### Methods
* `agent.list {sessionId}` -> `{agents: AgentSummary[]}` (each with optional `profile`; workers spawned by that session this process).
* `agent.cancel {agentId}` -> `{cancelled}`: the worker's turn ends, status `cancelled`.
* `turn.cancel` on an orchestrator (also when it is idle and no `turnId` is given), session end and
  connection loss cancel ALL of its workers and suppress auto-continuation until the next user turn.
  A `turn.cancel` that stops a manual compaction is the exception: it leaves them running.

### Cost
`agent_finished.costUsd` and `cost_update` use the host's `PricingProvider` (the CLI wires the engine
pricing table; unknown model ids give `null`, never 0). `orchestratorUsd` = spend of the orchestrator's
own model calls (compaction summaries are not counted), `workersUsd` = sum of priced workers,
`savedEstimateUsd` = sum over workers of (their tokens at the orchestrator model's price - actual cost);
`null` when no worker finished or any finished worker or the orchestrator model is unpriced.
`cost_update` is emitted after every worker finish and just before the orchestrator turn's terminal event.

### Wire samples (golden)

One sample per line as `label | json`. Both `pipishrimp-protocol/tests/golden_orchestrator.rs` (serialises the
real Rust values and compares them with these lines exactly) and
`src/services/core/__tests__/orchestratorWireSamples.test.ts` (feeds them to the desktop reducer) read this
block, so edit it together with those tests. Events use the envelope `{sessionId, turnId, seq, type, ...}`
where `sessionId` is the PARENT session; nulls are written out wherever Rust does not skip the field.

```jsonl
agent_started | {"sessionId":"s1","turnId":"t1","seq":1,"type":"agent_started","agentId":"a1","parentSessionId":"s1","agentSessionId":"s1-a1","role":"explore","model":"claude-haiku-5-5","task":"find the auth entry points"}
agent_activity_text | {"sessionId":"s1","turnId":null,"seq":2,"type":"agent_activity","agentId":"a1","kind":"text","summary":"reading the router"}
agent_activity_tool | {"sessionId":"s1","turnId":null,"seq":3,"type":"agent_activity","agentId":"a1","kind":"tool","summary":"grep_files auth"}
agent_activity_status | {"sessionId":"s1","turnId":null,"seq":4,"type":"agent_activity","agentId":"a1","kind":"status","summary":"queued"}
agent_finished_done | {"sessionId":"s1","turnId":null,"seq":5,"type":"agent_finished","agentId":"a1","status":"done","summary":"3 entry points","usage":{"inputTokens":2000,"outputTokens":500,"model":"claude-haiku-5-5","cacheReadTokens":1500},"costUsd":0.0045,"elapsedMs":8200}
agent_finished_failed | {"sessionId":"s1","turnId":null,"seq":6,"type":"agent_finished","agentId":"a2","status":"failed","summary":"model error","usage":null,"costUsd":null,"elapsedMs":300}
agent_finished_cancelled | {"sessionId":"s1","turnId":null,"seq":7,"type":"agent_finished","agentId":"a3","status":"cancelled","summary":"cancelled","usage":{"inputTokens":10,"outputTokens":0,"model":null},"costUsd":0.0,"elapsedMs":50}
agent_finished_timed_out | {"sessionId":"s1","turnId":null,"seq":8,"type":"agent_finished","agentId":"a4","status":"timed_out","summary":"timed out after 600s","usage":{"inputTokens":900,"outputTokens":40,"model":"unpriced-model"},"costUsd":null,"elapsedMs":600000}
cost_update_saved | {"sessionId":"s1","turnId":null,"seq":9,"type":"cost_update","orchestratorUsd":0.04,"workersUsd":0.0045,"savedEstimateUsd":0.0405}
cost_update_unknown | {"sessionId":"s1","turnId":null,"seq":10,"type":"cost_update","orchestratorUsd":0.04,"workersUsd":0.0,"savedEstimateUsd":null}
agent_list_result | {"agents":[{"agentId":"a1","parentSessionId":"s1","sessionId":"s1-a1","role":"code","model":"m","task":"t","status":"running","elapsedMs":10,"usage":null,"costUsd":null,"lastActivity":"edit_file a.rs","summary":null},{"agentId":"a2","parentSessionId":"s1","sessionId":"s1-a2","role":"review","model":"m","task":"t2","status":"timed_out","elapsedMs":600000,"usage":{"inputTokens":9,"outputTokens":1,"model":"m"},"costUsd":0.01,"lastActivity":null,"summary":"timed out"}]}
turn_send_orchestrator | {"sessionId":"s1","text":"go","model":null,"executionMode":null,"permissionMode":null,"acceptCommands":[],"orchestrator":{"enabled":true,"orchestratorModel":"claude-opus-5-5","workerModels":{"explore":"claude-haiku-5-5","code":"claude-sonnet-5-5"},"defaultWorkerModel":"claude-sonnet-5-5","maxConcurrent":3,"workerMaxToolRounds":10,"workerTimeoutSecs":120,"autoContinue":false}}
agent_started_profile | {"sessionId":"s1","turnId":"t1","seq":11,"type":"agent_started","agentId":"a5","parentSessionId":"s1","agentSessionId":"s1-a5","role":"code","model":"claude-sonnet-5-5","task":"write tests for auth","profile":"tester"}
agent_list_profile | {"agents":[{"agentId":"a5","parentSessionId":"s1","sessionId":"s1-a5","role":"code","model":"m","task":"t","profile":"tester","status":"running","elapsedMs":10,"usage":null,"costUsd":null,"lastActivity":null,"summary":null}]}
orchestrator_config_profiles | {"enabled":true,"maxConcurrent":4,"workerMaxToolRounds":25,"workerTimeoutSecs":600,"autoContinue":true,"workerProfiles":{"runner":{"role":"review"},"tester":{"role":"code","model":"claude-sonnet-5-5","prompt":"Write and run unit tests."}}}
turn_send_system_prompt_suffix | {"sessionId":"s1","text":"hi","model":null,"executionMode":null,"permissionMode":null,"acceptCommands":[],"systemPromptSuffix":"## Persona\nBe brief."}
token_usage_plain | {"inputTokens":10,"outputTokens":5,"model":"m"}
token_usage_cached | {"inputTokens":10,"outputTokens":5,"model":"m","cacheReadTokens":8}
token_usage_cache_write | {"inputTokens":10,"outputTokens":5,"model":"m","cacheReadTokens":8,"cacheWriteTokens":2}
initialize_params_range | {"protocolVersion":3,"minProtocolVersion":1,"client":"desktop","capabilities":["browser"]}
initialize_result_range | {"protocolVersion":1,"minProtocolVersion":1,"maxProtocolVersion":1,"schemaVersion":8,"coreVersion":"0.1.0","tools":["bash"]}
models_list_result | {"models":["claude-opus-5-5","claude-sonnet-5-5"],"provider":"anthropic"}
```

## 9. Plugin connections

A plugin is a **child process** the core host spawns; the core serves this same
protocol over that child's stdio (no sockets, no tokens: the pipe itself is the
credential, and only the host holds it). The connection runs in a restricted
**role** so a plugin can drive sessions and offer tools but cannot reach the
user's configuration or approve anything. All wire changes are additive;
`PROTOCOL_VERSION` stays 1.

### 9.1 Roles and serving

```rust
let scope = PluginScope {
    name: "notes".into(),            // [a-z0-9][a-z0-9-]{0,31}; also the tool namespace
    may_create_sessions: true,
    may_provide_tools: true,
    max_sessions: 8,                 // default 8 live root sessions
    may_use_orchestrator: false,
    max_permission_mode: Some(PermissionMode::AllowReadOnly), // optional clamp
    limits: PluginLimits::default(),
};
// child = Command::new(..).stdin(piped).stdout(piped).spawn(); then, on the SHARED runtime:
tokio::spawn(serve_plugin(child_stdout, child_stdin, runtime.clone(), scope));
// equivalent: serve_runtime_with_options(r, w, runtime, ServeOptions::default().with_role(ConnectionRole::Plugin(scope)))
```

The scope is built by the supervisor from the manifest's permissions, never from
anything the plugin sends. Plugin connections share the primary connection's
`SessionRuntime` (same store, gate, tools); a plugin leaving never disturbs the
primary client or other plugins. An invalid `scope.name` makes `serve` return
`InvalidInput` without reading anything.

`PluginLimits` defaults: `max_concurrent_turns` 4, `max_request_bytes` 1 MiB,
`rate_burst` 60, `rate_per_sec` 30.

### Plugin `initialize`

Must be the first request, once. Superset of the normal params; `client` is
ignored, `capabilities` are ignored (a plugin cannot take over the primary
client's browser or `tool.gate` link):

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"plugin":{
  "name":"notes","version":"1.0.0","sessionScopedTools":false,
  "tools":[{"name":"add","description":"Add a note","inputSchema":{"type":"object"},"readOnly":false,"risk":"medium"}]}}}
```

`plugin.name` must equal the scope name (else `INVALID_PARAMS`); non-empty `tools`
need `may_provide_tools` (else `SCOPE_DENIED`). Any invalid tool refuses the
whole `initialize` (`INVALID_PARAMS`, the connection stays uninitialized, a retry
is allowed). The result is the normal `InitializeResult` (`tools` = the global
tool names).

### Allowed methods

| method | plugin connection |
|---|---|
| `initialize` | once; declares identity and provided tools |
| `session.create` | needs `may_create_sessions`; capped by `max_sessions` (`LIMIT_EXCEEDED`); the session is tagged `createdBy` |
| `session.resume` | own sessions; also re-adopts a *detached* session of the same plugin name |
| `session.messages` | own sessions only |
| `session.list` | only own sessions (root sessions, not workers) |
| `turn.send` | own sessions; see "Turn restrictions" |
| `turn.cancel`, `session.compact`, `events.replay`, `agent.list` | own sessions only |
| `agent.cancel` | agents of own sessions only |
| `permission.respond`, `session.rename`, `session.delete` | **never** (`SCOPE_DENIED`) |
| `config.get`, `config.set`, `models.list` | **never** (no provider / keychain / orchestrator config access) |
| `run.start` | **never** |
| `events.lagged`, `event`, `capability.*`, `tool.gate` (core -> client names) | `SCOPE_DENIED` if sent as a request |
| any other name | `METHOD_NOT_FOUND` |

A plugin cannot create other plugin connections (there is no method for it) and
there is no provider/keychain method it could reach.

### Ownership

* A session is *owned* by the plugin that created it over a live connection;
  workers spawned by an owned orchestrator session are owned too.
* Naming a session the connection does not own returns `SCOPE_DENIED` with the
  identical message `session not accessible to this connection`, whether the id
  exists, belongs to the primary client, or to another plugin. Ids cannot be
  probed.
* **Events**: a plugin receives `event` notifications only for sessions it owns
  (and `events.replay` only for those). `events.lagged` is forwarded unfiltered
  (its `skipped` counts all sessions; follow up with `events.replay`).
* **Primary client**: sees every event, including `permission_request` of plugin
  sessions, and `session.list` hides plugin sessions by default (like workers).
  `{"includePluginSessions":true}` lists them. `SessionSummary` gains optional
  `createdBy` (plugin name) and `detached` (true when the creating connection is
  gone); both are omitted when unset. The tag lives in memory for the life of the
  core process (the session store has no field for it).
* **Permissions**: tool calls of plugin sessions go through the normal
  `PermissionGate` like any session. `permission_request` events are answered
  by the primary client via `permission.respond`; the plugin sees the request but
  `permission.respond` is `SCOPE_DENIED`. With no interactive gate the configured
  policy decides (`ask` is denied).

### Turn restrictions

`turn.send` on a plugin connection additionally refuses (`SCOPE_DENIED`):
`acceptCommands` / `acceptanceCommands` (shell commands outside the gate), a
`provider` override (custom endpoint / key), and `orchestrator` unless
`may_use_orchestrator`. A persisted `config.set "orchestrator"` is not applied to
plugin turns without that right. `permissionMode` is clamped by
`max_permission_mode`, including the runtime default used when none is sent.
Order, most to least permissive: `allow-all`, `ask`, `allow-read-only`, `deny`;
a request above the ceiling is lowered to it (a scope with `allow-read-only`
cannot run `allow-all` turns).

### Limits

| limit | default | error |
|---|---|---|
| live sessions per connection (`max_sessions`, root sessions) | 8 | `LIMIT_EXCEEDED` |
| concurrent running turns | 4 | `LIMIT_EXCEEDED` (a busy session still reports `SESSION_BUSY`) |
| request line size | 1 MiB | `LIMIT_EXCEEDED` with `id: null`; the line is discarded unread, the connection stays up. Responses to `capability.invoke` count too |
| request rate (token bucket, burst 60, 30/s) | | `RATE_LIMITED` (answered with the request's id) |
| provider tools per plugin / description / schema / result | 64 / 2 KiB / 16 KiB / 64 KiB | `INVALID_PARAMS` at `initialize`; results are truncated |

### Disconnect

When the plugin's stdout closes the core: fails in-flight `capability.invoke`
calls, cancels the running turns of the plugin's sessions (and their workers),
detaches its provider tools, and keeps the sessions marked `detached`. A later
connection with the same plugin name may `session.resume` them to adopt them
again; any other plugin gets `SCOPE_DENIED`.

### 9.2 Tool providers (several at once)

Besides the primary client's capabilities (`browser`), any number of named
providers can be attached while the core runs:
`SessionRuntime::attach_provider(name, link, &[ProviderToolSpec]) -> ProviderHandle`
(also `attach_provider_with(..., ProviderOptions {session_scoped, owner})`).
A plugin connection does this for itself in `initialize`. Dropping the handle
(or the connection ending) detaches it; an in-flight call is not aborted by a
detach but ends when its link closes or times out, and new calls fail.

* The model sees `<provider>__<tool>`. Provider names are `[a-z0-9][a-z0-9-]{0,31}`
  and not `browser`, `mcp`, `core`, `builtin`, `system`, `tool`, `tools`, `agent`;
  tool names `[A-Za-z0-9][A-Za-z0-9_-]*`, full name at most 64 characters. A
  provider tool never shadows a built-in or another provider's tool (collisions
  refuse the attach; a built-in always wins at call time). Duplicate provider
  names are refused.
* Declared metadata is clamped like MCP plugin tools: `readOnly` unspecified =
  false; `risk` unspecified = `high`; a tool that is not read-only is never below
  `medium`; a read-only tool without a risk is `medium` (a declared `low` is kept
  only for read-only tools).
* Calls are `capability.invoke` to that provider's link with
  `capability = <provider>` and `tool = <the provider's own tool name>`; cancel,
  the per-call timeout (the executor timeout, default 120 s), disconnect and
  late-answer handling are exactly those of section 5. Failures become
  model-readable error results naming the provider and tool. Results are
  truncated at 64 KiB and are untrusted data like any tool result.
* Tools go through the normal permission gate using the clamped metadata.
* `session_scoped` providers (set `sessionScopedTools: true` in a plugin
  `initialize`) are listed and callable only in sessions created by that plugin;
  otherwise tools are global. `ToolExecutor::list_tools_for(session_id)` reflects
  this; `list_tools()` (no session) shows global tools only.
