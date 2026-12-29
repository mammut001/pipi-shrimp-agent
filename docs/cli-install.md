# Installing and using the `pipishrimp` CLI

`pipishrimp` is the terminal front end to the pipi-shrimp-agent core. It is a
single Rust binary with no Tauri/desktop dependencies. The desktop app runs on
top of it (it spawns the bundled `pipishrimp serve`), and both use the same
database (see [Files, data and uninstall](#files-data-and-uninstall)).

## Install

### Manual download (macOS and Linux)

1. Download `pipishrimp-<version>-<target>.tar.gz` and its `.sha256` from the
   [releases page](https://github.com/mammut001/pipi-shrimp-agent/releases)
   (tags starting with `cli-v`; the newest `cli-v*` release is the one marked "Latest").
   Targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`,
   `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`.
2. Verify, extract and put the binary on your `PATH`. The archive is flat: the
   `pipishrimp` binary sits at its root.

```sh
shasum -a 256 -c pipishrimp-<version>-<target>.tar.gz.sha256   # sha256sum -c on Linux
tar -xzf pipishrimp-<version>-<target>.tar.gz
install -m 755 pipishrimp ~/.local/bin/    # or any directory on your PATH
pipishrimp --version
```

**macOS:** the binary is unsigned (ad-hoc signed only). A file downloaded with a
browser carries the quarantine attribute and Gatekeeper will refuse it; clear it
with `xattr -d com.apple.quarantine pipishrimp`. Downloads made with `curl` or
`gh release download` are not quarantined.

**Linux:** needs `libdbus-1-3` at runtime (`sudo apt install libdbus-1-3`). The
API key is kept in the OS keychain (secret service). Without a secret-service
daemon (typical on servers and containers) pipishrimp falls back to a `0600` file
`secrets.toml` in the config dir. To avoid storing a key at all, set the
provider's environment variable instead (for example `ANTHROPIC_API_KEY` or
`OPENAI_API_KEY`; `pipishrimp doctor` names the right one). Setup offers a key it
finds in the variable and does not save it. A desktop app started from Finder or
the Dock may not see a shell variable and needs a saved key (run
`pipishrimp login` and type or paste it).

**Which key is used.** For a provider with a built-in endpoint, a set environment
variable wins over the saved key. The two custom endpoints (`openai-compatible`,
`anthropic-compatible`) share `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` with the
official providers, so there the saved key wins and the variable is used only
when no key is saved. If the keychain cannot be read (access denied, locked) and `secrets.toml`
has no key either, the error says so, and a custom endpoint then does not use the
variable: run `pipishrimp login` to save its key. A Linux host without a secret
service has no keychain to fail: there the key in `secrets.toml` is used, and
without one the variable is (also for a custom endpoint). With neither, the setup
screens open. A `secrets.toml` that cannot be read or parsed is reported as such.

**Windows:** the release workflow does not build Windows binaries. Build from
source.

### From source

```sh
cd src-tauri && cargo install --path crates/pipishrimp-cli
```

On Linux install `libdbus-1-dev` and `pkg-config` first.

### Homebrew

```sh
brew tap mammut001/tap
brew trust mammut001/tap     # recent Homebrew refuses formulae from taps you have not trusted
brew install pipishrimp
```

The formula lives in `mammut001/homebrew-tap` (macOS arm64 / x86_64, Linux arm64 / x86_64). If you also keep a
`pipishrimp` built from source on your `PATH`, check which one comes first: a Homebrew-installed binary has a
different code signature, so macOS asks again for permission to read the saved API key.

Maintainer note, per release: every `cli-v*` release carries the rendered formula as the asset `pipishrimp.rb`
(rendered from the template in `packaging/homebrew/`). To publish it:

```sh
gh release download cli-vX.Y.Z -R mammut001/pipi-shrimp-agent -p pipishrimp.rb
cp pipishrimp.rb path/to/homebrew-tap/Formula/pipishrimp.rb
cd path/to/homebrew-tap && git add -A && git commit -m "pipishrimp X.Y.Z" && git push
```

The released asset is rendered by the workflow that was current at the tag; re-render with
`packaging/scripts/render-formula.sh` when the template changed since. See `packaging/homebrew/README.md`.

## Usage

```sh
pipishrimp                 # interactive session in the current directory (needs a terminal)
pipishrimp -c              # continue this folder's latest chat
pipishrimp run "<prompt>"  # run one task non-interactively and exit
pipishrimp research run    # improve-until-plateau loop (plan it with /research in the chat; docs/cli-research.md)
pipishrimp doctor          # check config, keychain, provider reachability and database location
pipishrimp serve           # serve the core protocol over stdio for other front ends
pipishrimp --help          # authoritative list of commands and flags
```

`serve` stops the commands it is running when its input ends or it gets `SIGINT` / `SIGTERM` / `SIGHUP`.

Other commands: `login`, `logout`, `config` (`show`, `export`, `set`), `models`,
`context`, `plugin`, `completions`, `relay`, `relay-wait`, `relay-stop`, `relay-log`, `relay-status`, `relay-clean`, `agents`, `skill`.

### Tab completion

Homebrew installs completion for bash, zsh and fish by itself. Otherwise generate it once:

```sh
pipishrimp completions zsh  > "${fpath[1]}/_pipishrimp"            # zsh (then restart the shell)
pipishrimp completions bash > ~/.local/share/bash-completion/completions/pipishrimp
pipishrimp completions fish > ~/.config/fish/completions/pipishrimp.fish
```

`elvish` and `powershell` work the same way.

Homebrew also installs the man page (`man pipishrimp`); elsewhere `pipishrimp man > /usr/local/share/man/man1/pipishrimp.1`.
`pipishrimp --version` prints the commit and target the binary was built from (`-V` only the version). `pipishrimp <command> --help` is the source of truth for
the options of each command; this document may lag behind it.

## Scripting `run`

- **Piped input** is attached to the task as context: `git diff | pipishrimp run "review this change"`,
  `cat build.log | pipishrimp run "why does this fail?"`. It is read only from a pipe or a file, up
  to 1 MB; a pipe that sends nothing for 3 seconds is skipped (`PIPISHRIMP_STDIN_WAIT=600` waits longer, for
  `cargo test 2>&1 | pipishrimp run "why does it fail?"`). In a shell loop that feeds tasks
  through stdin (`while read t; do pipishrimp run "$t"; done < tasks.txt`) pass `--no-stdin` (or set
  `PIPISHRIMP_NO_STDIN=1`, or redirect `< /dev/null`), otherwise the first run takes the remaining
  lines as its context. `pipishrimp run -` reads the task itself from stdin instead. Commands the
  agent runs never see pipishrimp's own stdin (they read end-of-file).
- **`--json`** prints every event as one JSON line (with `ts`, the Unix time in milliseconds it was
  received, so gaps between events can be read from the log), and as the last line one record of the run:

  ```json
  {"type":"result","sessionId":"...","exitCode":0,"isError":false,"status":"complete",
   "result":"<the final answer>","filesChanged":["src/a.rs"],"toolCalls":3,
   "usage":{"inputTokens":1234,"outputTokens":56,...},"costUsd":0.0042,"durationMs":8100}
  ```

  `status` is `complete`, `accepted`, `rejected`, `goal met`, `goal blocked: ...`, `interrupted`,
  `failed`, ...; `result` is the text after the last tool call; `filesChanged` lists deduplicated
  paths written with `write_file` / `edit_file` (including orchestrator workers; relative to the
  run's working folder when inside it, absolute otherwise; changes made by shell commands are not
  tracked); `costUsd` is an estimate from the price table (`null` when the model is not in it).
  `pipishrimp run "..." --json | tail -1 | jq -r .result` gets the answer alone. A run that cannot
  start (no provider, no core) still prints the record, with `status` `failed` and the reason in
  `error`. On `SIGINT` / `SIGTERM` / `SIGHUP`, the final record has `status` `interrupted`,
  `exitCode` `130` / `143` / `129`, `isError` `true`, `error` `interrupted (<SIGNAL>)`, and the
  usage, cost, `filesChanged` and `toolCalls` known so far (`sessionId` is `null` if interrupted
  before a session existed).
- **`-c` / `--continue`** continues this folder's most recent session that has been used, **`--session <id>`** a given one (the id is
  in the `--json` record and in `/sessions`): `pipishrimp run "add a parser"` then `pipishrimp run -c "now add
  tests for it"`.
- **`-C <dir>`** runs in another folder (its AGENTS.md, tools and session), like `git -C`;
  **`--append-system-prompt "<text>"`** adds instructions for this run (the main agent's, not orchestrator workers').
- **`--model <id>`** picks the model for this run (also over a main-agent model saved with `/orchestrate`, without
  changing what is saved); **`--effort low|medium|high|xhigh|max`** its thinking
  effort (Claude models with adaptive thinking; others ignore it). Without it: `PIPISHRIMP_EFFORT`, then
  `effort = "..."` in `config.toml`, then pipishrimp's default for the model (`medium` for Sonnet 5.5, which costs about
  half of `high` for the same results). In the chat, `/effort` shows it, `/effort <level>` sets and saves it,
  `/effort default` clears it (`/effort` also says where the level in effect comes from); `pipishrimp config
  show` prints it.
- **`PIPISHRIMP_TASK_BUDGET=<tokens>`** (experimental, default off) sends an Anthropic task budget with every request (beta `task-budgets-2026-03-13`, minimum 20000). It is meant for single tasks (`pipishrimp run`): the API counts the history a request carries against the budget, so in a chat or a continued session later turns start with part of it already spent. Claude Opus 5.x, Fable and Mythos 5 to 5.2, Sonnet 5.5, Haiku 5.5, Opus 4.7/4.8 only; other models and providers ignore it. Measured on 21 hard bug-fix tasks with hidden tests (2 runs each, 2026-12-09): Haiku 5.5 with 60000 kept the pass rate (26/42 both) and cost 22% less per run ($0.0094 vs $0.0119, paired 95% CI excludes 0) without more requests; Sonnet 5.5 at the 20000 minimum saved nothing measurable and passed slightly fewer tasks (24/42 vs 25/42), so leave it off there.
- **`--max-rounds N`** (default 50) caps tool-using rounds. Near the end the agent is told how many
  rounds are left; at the limit it writes a summary of what is done and what is left, and the run
  exits 1.
- A call that failed twice with the same arguments is not run a third time until something has
  changed (a file was written, a command succeeded); the agent is told to try something else.

## First run: the setup screens

`pipishrimp` (first run), `pipishrimp login` and `/provider` open the same five steps; the title bar says which one
you are on ("step 3 of 5"):

1. **Provider**: type to filter. Besides Anthropic, OpenAI, DeepSeek, Gemini, OpenRouter and the two "compatible"
   entries there are Moonshot / Kimi, Zhipu GLM, MiniMax, **StepFun**, **Alibaba Qwen** (DashScope), **Doubao**
   (Volcengine Ark) and **SiliconFlow**, plus **xAI Grok** (xAI's models) and **Groq** (groq.com's fast inference of
   open models, a different company; typing "grok" finds both).
2. **Endpoint**: the base URL the key will be sent to. Several providers run a mainland platform and a global one
   with separate accounts, and a key from one is rejected by the other, so the endpoint comes before the key:
   Moonshot (`api.moonshot.cn` / `api.moonshot.ai`), MiniMax (`api.minimaxi.com` / `api.minimax.io`), Zhipu
   (`open.bigmodel.cn` / `api.z.ai`), StepFun (`api.stepfun.com` / `api.stepfun.ai`), Qwen (`dashscope.aliyuncs.com` /
   `dashscope-intl.aliyuncs.com`) and SiliconFlow (`api.siliconflow.cn` / `api.siliconflow.com`) offer **Up/Down** to pick the region; any URL can also be typed. Choosing the
   provider you already use keeps the endpoint saved in `config.toml`.
3. **API key**: the endpoint is shown right above the key field.
4. **Model**: the provider's live model list (built-in suggestions if it cannot be fetched).
5. **Check**: an optional test request. If it fails on a two-region provider the screen reminds you to try the other
   endpoint.

You can edit `config.toml` by hand. When pipishrimp saves a setting it changes that line and keeps your comments
and any keys it does not know.

A `config.toml` that cannot be read (a typo from a hand edit) does not open these screens: the chat shows the
error; fix the file and type `/retry`. `pipishrimp logout` reports it too.

## Provider differences

- **Output limit.** Requests ask for up to 32768 output tokens (less for providers with a known lower limit, and no
  limit for `gpt-3` / `gpt-4` ids). If an OpenAI-style server refuses that as too large for the model or its context,
  the request is sent once more without a limit, so the server's default applies.
- **Moonshot / Kimi** require the reasoning of earlier tool calls. It is saved with the session and sent back only to
  Moonshot / Kimi endpoints and models (never to Groq); older history gets a short placeholder.
- A `<think>` block counts as reasoning only before the answer's text starts; later mentions stay in the answer.

## Permission modes

pipishrimp runs in **turbo mode by default**: every tool call (file writes,
shell commands) is auto-approved and nothing prompts. Use it in a project
folder you trust, or in a disposable sandbox or container.

There is no sandbox around the agent: the old blocklists for system directories, the
"dangerous command" refusals and the allowed-roots check are deleted from the
engine, so commands and file paths run as written (the shell is yours). (The
desktop app keeps path checks only for the commands its webview can call, such as
the terminal folder and database export.) The
main guard is that **destructive calls are confirmed every single time**, in
every mode including turbo: `rm`/`rmdir`/`unlink`/`shred`, `find -delete`,
`git clean`, `git reset --hard`, force pushes and remote branch deletion (`git push -d`), `git branch -D`,
discarding checkouts, `dd`, `rsync --delete` / `--remove-source-files`, container and cluster deletes
(including `docker compose down -v` / `--rmi` and `docker compose rm`), these deletions run through
`ssh`, `docker exec` or `kubectl exec`, a download piped into a shell (also through filters such as
`tee` or `gunzip`), scripting one-liners that call a deletion API
(`shutil.rmtree`, `os.remove`, `fs.rmSync`, `FileUtils.rm_rf`, ...), and tools whose name says
delete/remove/drop. The check is a best-effort scan of the command text (a false alarm costs one
confirmation; deliberately obfuscated commands are not caught). The prompt is
preceded by a `⚠ destructive` notice, offers no "allow for the session" option,
and a session grant never covers these calls. Where nobody can answer
(`pipishrimp run`, orchestrator workers without a client) they are refused.
A bound project folder still confines file tools to that folder (the
orchestrator relies on it to scope workers).

Commands the agent runs are also **stopped automatically when they threaten to exhaust the
machine's memory** (a script reading an infinite iterator once grew to 284 GB and froze a 24 GB
Mac). There is no limit to set: twice a second the watchdog measures the private memory of the
command's processes (macOS: their physical footprint, compressed pages included; Linux: PSS, so
shared pages count once) and what the machine can still hand out without squeezing anyone's private
memory. It stops the command only when the machine itself is short and the command is the cause:
it holds over three quarters of memory with under a quarter left; or under a tenth is left while it
holds a fifth and keeps growing; or it holds a tenth, has kept growing for two seconds while free
memory fell, and at that rate the rest lasts under five seconds (one big allocation that then stays
flat is never stopped). Processes a command leaves running in the background (`... &`) stay watched
after the call returns. The call then fails and the model reads the reason in the command's stderr,
for example `pipishrimp stopped this command: it was using 18.2 GB of this machine's 24.0 GB and
growing 2.1 GB/s with 1.3 GB left. If it builds a huge structure or reads an infinite iterator,
bound it (islice, a limit, a smaller input).`

On Linux, a command that would **kill pipishrimp itself** is not run. `pkill -f <text>` matches whole
command lines, and pipishrimp's own often contains that text (the prompt, `--accept`); unlike macOS,
`pkill` there does not leave its ancestors out. The agent's `pkill`, and `pgrep -f` feeding `kill`, are
checked against the command lines of pipishrimp and the processes above it, and the model is told to
use the process id or the port instead. This is a best-effort reading of the command text: patterns
held in variables, and scripts in files, are not checked.

In the chat, **Shift-Tab** cycles the mode for the next messages (also `/mode <name>`); the status
line shows a tag for anything but turbo:

| Chat mode | What runs without asking |
| --- | --- |
| `turbo` (default) | Everything (deleting calls are still confirmed). |
| `plan` (`PLAN`) | Read-only tools only, and the agent is told to answer with a plan (files, steps, how to check) instead of changing anything. Switch to turbo and say "go" to carry it out. |
| `ask` (`ASK`) | File writes and commands ask first: `y` once, `a` for the rest of the session, `n` deny. |
| `read-only` (`READ-ONLY`) | Read-only tools only; writes and commands are refused. |

The chat mode is not saved: every chat starts in turbo.

`pipishrimp run --permission-mode <mode>` (and the `permissionMode` protocol
field) can still restrict a run:

| Mode | Behavior |
| --- | --- |
| `allow-all` (default) | Everything runs without asking. |
| `allow-read-only` | Only read-only tools run; writes and commands are refused. |
| `deny` | Every tool call is refused; the model can only answer in text. |
| `ask` | Risky tools need an approval; `run` has nobody to ask, so they are refused. |

## In the chat

- `!command` runs a shell command in the working folder right away (your command, not the agent's: no
  confirmation). Its output is shown and goes with your next message as context, so
  `!cargo test` then "fix what fails" works.
- `@shot.png` (png, jpg, gif, webp, up to 2.6 MB) sends the image itself to models that read images;
  `pipishrimp run "what is wrong on this page?" --image shot.png` does the same headless. A larger one is
  refused (scale it down); in the chat the message still goes, saying the image was not attached.
- `@path` in a message attaches that file (up to 40,000 characters) or a folder listing: "explain
  @src/main.rs". Only words that start with `@` and name an existing path count, so `me@example.com` stays text.
- `/init` has the agent look at the project and write an `AGENTS.md` (build and test commands, layout,
  conventions, gotchas) that pipishrimp and other agents load; it improves an existing one instead of replacing it.
  `pipishrimp run "/init"` does the same headless.
- `/undo` puts back the files the last turn changed with `write_file` / `edit_file` (files it created are deleted);
  `/undo` again goes one more turn back. A file changed again since that turn (by you, a command or a later turn)
  is left alone and named. A file that something else (you, a formatter) changed between two of the turn's writes is
  put back too, after its last version is copied to the `checkpoints/` folder; `/undo` names the copy. Edits by orchestrator workers count as the main session's. The agent is told what was
  undone (the note is kept in the session). Changes made by shell commands are not tracked: use git for those
  (`/diff` shows them). Checkpoints live in the data folder under
  `checkpoints/` and are deleted after 14 days or with the session.
- `/diff` lists the files changed since the last commit with their line counts; `/diff <path>` or `/diff all`
  shows the diff. The path may contain spaces or start with `~/`.
- Prose in the chat (answers, thinking, notices, errors, plan steps) wraps between words; tool output, diffs,
  code and your own messages are cut at the edge of the pane, never reflowed. A Markdown table in an answer is
  drawn in aligned columns, wrapping inside the cells when the pane is narrow, or as `header: value` lines when
  it is too narrow for columns.
- `/export [file]` saves the conversation as Markdown (default `pipishrimp-<session>.md` in the working folder).
  The name may contain spaces or start with `~/`.
- When a turn that took 15 seconds or more ends, or a permission prompt appears, the terminal bell rings
  (`PIPISHRIMP_BELL=0` turns it off).
- Enter while the agent is working hands the message to it at its next step (after the current tool round, or
  as a follow-up right after its answer), so you can steer without cancelling. If the turn has already ended the
  message is queued and sent next; Up takes a queued message back.
- Ctrl-C cancels a running turn; when idle it clears the input, and twice on an empty input quits. Esc on an
  empty input also cancels.
- Up/Down recall earlier messages and keep what you had typed: Down brings it back. If you edit a recalled
  message instead, your draft becomes the newest entry (slash commands and secret-looking text are not kept).

## Sessions

Every chat is saved (the same database the desktop app uses). `pipishrimp -c` (`--continue`) picks up the
most recent session of the folder you start it in (sessions nothing was ever written to are passed over) and
shows where the conversation stopped. In the chat:
`/sessions` lists this folder's sessions (newest first, with their age), `/sessions all` lists every folder,
`/resume <id>` switches to one (Tab completes ids), `/new` starts a fresh one. A new session is named after
its first message; `/rename <title>` changes the name. `/delete <id>` removes a saved session and its messages
for good: it describes what it will delete and only does so when you repeat the same command (the current
session and running ones cannot be deleted).
Opening and closing the chat leaves nothing behind: the session a chat created on its own is deleted again when
nothing was sent, and the next chat in the same folder removes untouched `CLI session` leftovers of killed chats
(older than an hour). Neither ever deletes a session that has messages, for example one that `pipishrimp run -c`
in another terminal has used meanwhile.

`/compact` summarises the older conversation with the model in use. You can keep typing while it runs (the
message is sent when it is done); Esc or Ctrl-C stops it and puts such a message back in the input.
Orchestrator workers that are still running are not affected.

## Working folder

The status line at the bottom ends with the folder the chat works in (`~/projects/app`; the home folder is
written `~`). On a narrow terminal the path is cut from the left first (`…/projects/app`). A chat started in
your home folder says so once. To work somewhere else without leaving the chat:
`/cd <folder>` (`~`, relative and absolute paths; the folder must exist) or `/cd --new <name-or-path>`, which
creates the folder (like `mkdir -p`) and starts a project there. It does what starting `pipishrimp` in that
folder does: tools run there, `AGENTS.md` / `CLAUDE.md` are read from there, and you get a new session bound
to that folder (`/sessions` lists it, `/resume` brings older ones back). The model, permission mode and
orchestrator settings stay as they are. `/cd` is refused while a turn is running.

## Goals

`/goal <condition>` keeps the agent working until a condition holds. The agent checks the condition itself
(it can run the tests or read a file) and ends every turn with `GOAL MET`, `GOAL NOT MET: <what remains>` or
`GOAL BLOCKED: <what it needs from you>`; the CLI sends the next turn until it is met, blocked or 20 turns
have passed. `/goal` shows the current goal, `/goal clear` drops it (Ctrl-C and errors drop it too; `clear`,
`off`, `stop` and `cancel` mean this only on their own, so `/goal stop the flaky test` is a goal). Headless:
`pipishrimp run "<task>" --goal "<condition>"` exits 0 only when the goal was met. For unattended runs also
pass `--accept "<command>"`: a failing acceptance command rejects the run, which a goal alone cannot do.
When an `--accept` command ends, however it ends, what it left running in the background (`server & ...`) is
stopped, so the next run of the check starts clean; start and use a server within the same command.

## Usage and cost

`/usage` (alias `/cost`) shows this session's tokens, the share served from the provider's prompt cache and an
estimated cost. The estimate prices each class of token at its own price: plain input, cache reads (about a tenth
of the input price), cache writes (above the input price) and output. The status line shows the same in colour:
input cyan, output green, cached magenta, cost yellow. `run` prints `(N% cached)` and, when the model is in the
price table, `≈$0.0123` in its summary line (checked against the provider's own usage numbers on 24 real runs).
The prompt cache lives five minutes by default, so a pause longer than that rewrites the whole conversation at
the cache-write price on the next message (checked on the real API: the same request cost 23 times more after a
5.5-minute pause). The interactive chat therefore asks for the one-hour cache, whose writes cost twice the input
price instead of 1.25 times but survive pauses; `pipishrimp run` keeps the five-minute default. Set
`PIPISHRIMP_CACHE_TTL=5m` or `1h` to choose for either. (The desktop app's own core is not changed by this.)
`PIPISHRIMP_USAGE_LOG=<file>` appends the usage object of every request exactly as the provider sent it
(plain input, cache writes and reads, output, thinking tokens), to check what a run really cost.

Cost estimates use a price table. A fresh CLI uses the table built into the release; `pipishrimp pricing status`
shows which one is in use and how old it is, and `pipishrimp pricing update` fetches the current public model
prices (no API key needed) and saves them in the data directory (the desktop app refreshes the same file). A
failed update keeps the previous table; `PIPISHRIMP_PRICING_URL` points the update at a mirror.

A command's output is cut to about 6,000 characters (stdout and stderr each) before the model sees it, keeping the
start and the end and saying how much was cut from the middle, so one `grep -r` over a code base cannot put thousands
of tokens into the context. `PIPISHRIMP_OUTPUT_CAP_CHARS=<n>` changes the limit.

## Other coding agents on this machine

`pipishrimp agents` lists the other coding-agent command lines it finds on PATH (Claude Code, Codex, Antigravity,
Grok, opencode, Cursor Agent, Qwen Code, GitHub Copilot CLI) and, for each, how it takes one
prompt non-interactively, whether it can run as an ACP server and how it lists its models. The commands come
from each tool's own `--help`. By default nothing is run, only PATH is searched. `--probe` also runs
`<tool> --version` (without the `ANTHROPIC_*`, `CLAUDE*`, `AI_AGENT*` and `OPENAI_*` variables and git's repository
variables such as `GIT_DIR`; all others, such as `GITHUB_TOKEN` or `AWS_*`, reach the tool; some tools update themselves when
started), and `--json` prints the list for scripts. This does not start any of them. Each entry also says
whether `pipishrimp relay --chain` can start it (`"relay"` in `--json`). Being listed does not mean the tool
is signed in; relay uses each tool's own login.

### Handing a task to those tools: `pipishrimp relay`

No API key or provider setup is needed: the agents use their own logins. Both `--chain` and `--accept` are optional:
without `--chain`, relay picks up to two agents (from your last qualifying run here, another repository, or installed
agents in order `agy`, `cursor-agent`, `grok`, `codex`, `claude`). An `agy` that nobody is signed in to (relay asks it
with `agy models`, unless it worked within the last day) goes behind the agents that can work, also on `--resume`. If
none of them could work (no file changed and no normal finish), relay goes on by itself with the remaining installed
agents in that same order (leaving out any known to be out of usage, and trying any recorded as not signed in last)
until one works or none is left; without `--accept`, no check runs and a normal finish with changes exits 3
(`Finished, NOT CHECKED`).

```bash
pipishrimp relay "fix the failing test in calc.py"
pipishrimp relay-wait <id>
pipishrimp relay-stop <id>
pipishrimp relay "fix the failing test in calc.py" --chain agy,grok:grok-4.7 --accept "python3 check.py"
```

Calls missing `--chain` or `--accept` (or with `--detach`) start in the background so the run survives when the caller
exits; exit 0 of a detached start means "started", not finished. Pass `--foreground` to stay attached (`--detach`
and `--foreground` conflict). Calls with `--resume` (without a follow-up text) or both `--chain` and `--accept` stay in the foreground unless
`--detach` is given. A follow-up (`--resume <id> "<text>"`) detaches like a bare start. On Windows or without a data directory, relay runs in the foreground with a note. Starting the
same bare task or follow-up twice while one is still running in the same repository exits 2.

`pipishrimp relay-wait [RUN] [--max SECS]` waits up to `--max` seconds (default 100; `0` means no limit), prints the
last 8 KB of `output.log` (or the `relay-log` view if absent) once the relay process has exited, and returns 0
accepted, 1 not accepted, 2 usage, 3 not checked, 4 still running, or 129/130/143 interrupted. Without `RUN`, it
takes the only running relay of this repository; if none is running and the newest ended (finished or interrupted)
less than 24 hours ago, it prints `no relay is running here now; this is the newest one, <id>:` followed by the same
output and exit code as `relay-wait <id>`. Older runs, runs whose state is unknown, or several running relays exit 2.
Ending `relay-wait`
never affects the run. `pipishrimp relay-stop [RUN]` sends `SIGTERM` to a verified live relay process and waits up to
15 s for it to exit, keeping its work, and says whether that is on the branch or still uncommitted in the worktree. For an orphaned agent, it prints what `relay-status` prints and
signals nothing itself.

The worktree has only tracked files: `node_modules`, `.venv` and other untracked files are not there. Add
`--link node_modules` to link yours in.

The first agent works in a new git worktree on a branch `relay/<n>` (the run id is `relay-<n>`; started from your last commit; your own
checkout is never touched). Tasks over 100,000 bytes are refused. `claude`, `codex`, `agy`, `cursor-agent` and `grok` print one JSON event per line while they
work. When the agent stops, pipishrimp itself
runs the `--accept` command; what the agent says about its own work is not the result. If it passes, the relay
ends. If not, the next agent in the chain gets the task plus a handoff made of facts: the files the previous agent
changed (from git; a long list is cut short), the real acceptance output, and the previous agent's last words labelled as an unverified claim
(left out when it crashed or hit `--stage-timeout`). At the end you get the branch to review (`git diff`) and keep
(`git merge`). Relay's commits are unsigned. If you sign your commits (`commit.gpgsign`), make one commit of your own
with `git diff --cached --quiet && git merge --squash <branch> && git commit` (it stops when something is staged). After
merging, `pipishrimp relay-clean <id> --yes` (relay prints it) removes that run's worktree; after a squash merge,
delete the branch with `git branch -D` then. A doubtful pass is printed as `Accepted, but check these first:` (the check already passed before any
agent, the agent was cut off while still working, or no file changed).
The worktrees are in `$PIPI_SHRIMP_DATA_DIR/relay-worktrees/` when that is set, else
`~/pipishrimp-relay-worktrees/` (the temp directory only when neither can be used or it would lie inside your
checkout), and take disk space until removed (`relay-clean`, or `git worktree remove`).

Only agents it has been run with unattended are accepted (`claude`, `codex`, `agy`, `cursor-agent`, `grok`); the others are
refused rather than started with guessed flags. `codex` (checked with `codex-cli 0.138.0`) needs `codex login` (and a
`config.toml` that Codex can load; a broken one moves it last with the reason) and is
started with `exec --sandbox workspace-write` (plus `--add-dir <worktree>` when started from a subfolder): it writes
only in the worktree and `/tmp`, has no network by
default (link dependencies with `--link` or allow the network in `~/.codex/config.toml`), and cannot commit in a
worktree (relay commits); `CODEX_HOME` is passed on while `OPENAI_*` stays removed. `grok` is the SuperGrok / xAI login and is started with
`--permission-mode auto --sandbox workspace`. The agents run with your own logins. Relay removes the `ANTHROPIC_*`,
`CLAUDE*`, `AI_AGENT*` and `OPENAI_*` variables, and git's repository variables such as `GIT_DIR`, from their
environment; all others, such as `GITHUB_TOKEN` or `AWS_*`, reach them. Be aware they can edit files and run commands in that worktree
without asking. On small bug fixes a relay saves neither time nor tokens (we measured it); it is for when one agent
fails, goes quiet, runs out of time or hits a limit and another should pick up with the work checked.

**Silence and status.** `--idle-timeout <seconds>` defaults to 600; `0` turns it off. If no event arrives for that
long while no command of the agent is running, that agent is stopped. A long build it started pauses the clock.
cursor-agent and grok wait at most 120 s for commands they left running in the background, then they are stopped.
A command cursor-agent moved to the background and is not waiting for holds the idle limit off for 120 s at most.
When claude or grok had already answered and only such commands were left, the stage counts as finished, and an
accepted run says which command was stopped.
Stderr does not count as activity. An agent that ends without a final answer (for example it asked for a command
nobody can approve) is treated like a silent one. On that stop, the next agent takes over, and the last agent in
the chain is tried once more, only when the acceptance check does not already pass. A stage marked as a usage
limit is not retried. When the work could not be taken from the worktree (the agent switched to your branch,
deleted the worktree, left a commit that does not come from where it started, or the commit was refused), nothing
is handed to the next agent and the chain stops. Relay's own commit of what an agent left runs none of your git
hooks and is not signed; `git add` and `git commit` get 300 s each, and an `index.lock` a killed agent left in
the relay worktree is removed first. A check that passes on work that was not taken is shown as
`PASSED, but the work is not on the relay branch`, with the reason. `--stage-timeout` (default
2400 s) is still the hard limit. `pipishrimp relay-status` (optional id; `--json`) shows which relays are running,
what each agent is doing (`thinking, last: …` between tool calls, `waiting for the provider (retry 3/10)` while
claude repeats a failed request), how long it has been quiet, and files changed so far. Runs of the current repository
come first (`--here`, also on `relay-log`, shows only those), and with more than 4 the others get one line each. While relay commits and runs the
acceptance command it says "checking the result". On 30 real runs, 29 chains named one agent and 8 acceptance
commands already passed before any work: put a second agent in `--chain` when one is installed, and make
`--accept` require something only the finished task makes true (a new name with `grep`, a new test) beside the
build. The median task took 16 minutes, so `--stage-timeout` defaults to 2400 s.
`--accept-timeout <seconds>` (default 600) limits each run of `--accept`; raise it for a long test suite. When the
last check was stopped at the limit, the printed `Continue:` line doubles it.
`--accept` gets no input (stdin is `/dev/null`), and its stderr is merged into stdout in the order printed.
It runs with `sh` (dash on Debian and Ubuntu), also on `--accept-host`: use `bash -c '...'` for `pipefail`, `source`
or `[[ ]]`.
Relay commits the work before the check (a stage that changed nothing adds no commit), so compare with
`git diff --name-only $RELAY_BASE -- <paths>`, not with HEAD or HEAD~1. `RELAY_BASE` is set for every run of
`--accept`, on `--accept-host` too, to the full hash of the run's base commit (the original one with `--resume`).
Do not use `git stash` in `--accept`: relay has already committed the work, so there is nothing to stash; to run
something without the change use `git worktree add --detach <dir> $RELAY_BASE`.
When the check already passed before any agent ran, a stage whose agent did not finish normally is not accepted and
the next agent takes over; with none left relay prints `Not finished: <agent> <how>. ...` and exits 1.

**Run records.** Every relay is recorded in `relay-runs/<id>/` under the data directory (`PIPI_SHRIMP_DATA_DIR`, else
the user data directory): `run.json` (task, chain, acceptance command, base commit, branch, a top-level `cautions`
array, and per stage the agent, how it ended, seconds, files changed, acceptance result). When an agent did not finish
normally and its stage line does not say why, a `note: <agent> said: ...` line under it gives the reason (also in
`relay-log`, and `reason` in `run.json`). Each stage line shows the
agent's time and the acceptance check's time separately (`agent 33s, check 302s`, or `agent 33s` when no check was
started), and `run.json` records `agent_secs` and `check_secs` alongside the total `secs`. `live.json` exists only
while the agent is running. When the agent stops, relay writes `checking.json` (when it stopped, and the last
action) and removes `live.json` (a killed relay leaves `live.json` instead). Status says "checking the result"
during the commit and the acceptance command, and "was doing checking the result (last: …)" if relay was killed
there, with elapsed frozen at that end time. `stageN.events.jsonl` holds the raw events
without thinking, the first 8 MiB. `stageN.agent.log` holds the agent's words (its final text when it prints
events). `stageN.accept.log` holds what the acceptance command printed. A stage cut off by a trustworthy usage-limit signal
(the stream's own limit event, an error result's error field, a retry/error event, or stderr / plain non-event output of an agent that did not finish cleanly — never ordinary assistant text) is marked `(out of usage: "...")`, is not accepted even when `--accept`
passes, and hands off truthfully to the next agent in `--chain` (skipping later entries with the same agent binary
until the limit resets; Claude's per-model weekly limits, `seven_day_opus` and `seven_day_sonnet`, skip only entries
that name that model; any other `seven_day_*` limit of Claude skips entries with exactly the same model; cursor-agent's limit that says to `switch to a different model` skips only cursor-agent entries
with exactly the same model; agy's `third-party usage limit` (or
`third-party quota reached`) skips only agy entries that do not name a `gemini` model,
including entries with no model). If nobody is left and `--accept` passes, relay prints
`Not finished: <agent> ran out of usage (<message>). The acceptance command passes, but the task may be incomplete.`,
records `accepted: false` and `out_of_usage` in `run.json`, and exits 1. A failed stage with changed files still
checks stderr for a usage limit and is not retried. A failed stage that only matched a
heuristic limit phrase is still marked `(looks like a usage limit: "...")`. An accepted stage that ended with a
non-zero exit code (without a usage limit) or a signal is added to `Accepted, but check these first:`.
`pipishrimp relay-log` lists the newest 30 runs as running, interrupted, unfinished, accepted, accepted (!), out of
usage, or not accepted. `pipishrimp relay-log <id>` (also the branch name `relay/<n>`, the bare `<n>`, the start of an
id including an older one, or `last`; relay prints the command with the run's own id) shows a run's
stages and the end of each failed log, and `--json` prints the raw record. The files are readable only by you,
and each log keeps its last 1 MiB. The newest 30 runs are kept in full, and so is a run that
ended less than 2 days ago, accepted or not, (its `ended`, else the age of `run.json`), below the cap of 500 records; it can still be
resumed. Another older run whose worktree is still on
disk keeps only `run.json` (`logs_pruned`) until `relay-clean` removes that worktree; the record then goes the
next time a relay starts. At most 500 records are kept. A record whose worktree is still on disk is not
deleted below that cap. An interrupted run whose process is dead is cleaned like a finished one. A run whose
process cannot be checked is left whole while it may still be going, even past the cap: if the worktree exists,
for 2 days after `run.json` was last modified (the file's modification time, not `started`); if the worktree is
already gone, for 2 days after the run started.
The logs contain your task text and whatever the agents printed, so they stay on this machine. If the record cannot
be written (a full disk), relay says so.

**Options and checks.**
- `--chain agy:gemini-helium-high,claude:claude-sonnet-5-5,grok:grok-4.7`: a chain entry may name the model for that
  agent (passed to its own `--model`). Needed for `claude` when your global setting names a model only a router
  understands, because the child is started without `ANTHROPIC_*` variables. A bare `claude` stage can fail with
  "issue with the selected model": name one (`claude:<model>`). `agy models` lists agy's models. Put the agent with
  the most free quota first; later agents run only if earlier ones fail.
- `--link node_modules,.venv`: links those untracked paths of your checkout into the local worktree and keeps them
  out of the relay branch. The agent works on your real copy of them. `--link` applies only to the local worktree,
  not to a remote `--accept-host` worktree.
- `--accept-host <HOST:PATH>`: runs `--accept` on `HOST` over system `ssh` (`BatchMode=yes`, `ConnectTimeout=15`,
  `ServerAliveInterval=15`, `ServerAliveCountMax=4`) and `git`, where `PATH` is the root of an existing git checkout
  or bare repository (absolute, or relative to the remote home; IPv6 `[::1]:/path` and `user@[::1]:/path` are
  supported). A `HOST` starting with `-` or containing whitespace is refused. Each check pushes the commit to
  `refs/heads/relay-check/<run id>` (force, `--no-verify`, `--no-follow-tags`, `--recurse-submodules=no`, only that
  ref) and checks it out detached in one reusable worktree `<PATH>-relay-check` beside `PATH`, created with
  `git worktree add --force --detach` when missing. Tracked and untracked leftovers are cleaned (`git reset --hard`,
  `git clean -ffd`, never `-x`), so ignored build caches survive between checks. The checkout at `PATH` itself, its
  branch and its files are never touched, and an ordinary directory or foreign repo at `<PATH>-relay-check` is
  refused and left alone. Concurrent relays hold a lock (`flock` in the remote git directory, or a `mkdir` lock
  directory with owner pid when `flock` is unavailable). The command runs in a non-interactive shell on the host, so
  tools installed via user shell profiles (such as `cargo`) may need `. ~/.cargo/env &&` in `--accept`. Before the
  first agent starts, relay probes the host and runs the `--accept` preflight there instead of locally. The script
  and paths travel over stdin (never pasted unquoted), and closing stdin on `--accept-timeout`, Ctrl-C, or SIGTERM
  tells the remote watchdog to kill the command's process group. What a command that ended normally left running in
  that group is stopped too. Waiting for the lock (up to 6 hours) and checkout
  does not count against `--accept-timeout`; a busy lock or timing out before the command starts is not retried and
  ends the run with that reason and exit code 1. An unavailable remote check (ssh exit 255, failed push,
  missing `PATH`) is retried once after a short pause, then ends the run with that reason and exit code 1 without
  blaming an agent or using up the chain; the branch and worktree are kept. A private marker separates an
  acceptance command exiting 255 from an ssh
  255. `run.json` (`accept_host`) and `relay-log` (`check on ...`) record where the check ran. After the run,
  `refs/heads/relay-check/<run id>` is deleted (best effort; if that fails, stderr shows the command that removes it); the reusable worktree stays so build caches remain
  warm. To remove it: `ssh <HOST> 'git -C <PATH> worktree remove --force <PATH>-relay-check'`. Git LFS objects are not sent to the check host.
- `--repair <N>`: default `1` when relay picked the chain with `--accept`, else `0`; at most `5`. When an agent ended normally, changed at least one file, and `--accept`
  failed, the same agent receives the hand-off packet with the check's output again as a new stage (up to `N`
  times) before moving to the next agent in `--chain`. `--stage-timeout` applies to each round. `relay`,
  `relay-log`, and `relay-status` display `repair 1/2` (`repair` / `repair_max` in `run.json` and `live.json`).
  No repair round runs after a timeout, stall, interrupt, usage limit, or a round that changed nothing. Works with
  local checks and `--accept-host`.
- `--review <AGENT[:MODEL]>`: off by default; see **A second look** below. `--review-rounds <N>` (`0` to `3`,
  default `1`) is how often its findings are sent back.
- `--wait-for-limit <DURATION>`: off by default (`90m`, `6h`, or seconds). When the chain ends without an accepted
  result and at least one agent ran out of usage with a known reset time (from the stream event's `resetsAt`, or from
  the message like `resets 9pm`, `resets at 5:30pm`, `resets in 2h 10m`), relay waits until the earliest reset plus
  one minute and resumes that agent from the current state. Total wait never exceeds `<DURATION>` and at most two
  waits happen per run; if the reset is later or unknown, relay says so and stops. While waiting, `relay-status`
  shows `waiting for <agent> usage until HH:MM` (with the date when not today); Ctrl-C / SIGTERM stops at once.
- Started from a subdirectory, the agent and `--accept` run in the same subdirectory of the worktree (if that
  directory does not exist there, relay uses the worktree root and says so).
- On Ctrl-C (`SIGINT`), `SIGTERM` or a terminal hangup (`SIGHUP`), relay kills the running agent or acceptance
  command group, keeps the worktree and branch, marks the run interrupted, prints where the work is, and exits 130,
  143 or 129 (a second `SIGINT` or `SIGTERM` quits at once). Under `nohup` a hangup stays ignored. Stop a relay with
  `SIGTERM` or Ctrl-C, not `SIGKILL` (Python's `subprocess` timeout sends `SIGKILL`).
- An agent that has given its final answer but does not exit is stopped after 12 seconds without output, and its
  answer counts.
- Files that `--accept` changes (a lockfile, formatting) are not committed: relay names them, and adds a caution to
  a pass. Changes made by the first run on the untouched checkout and by each stage's run (accepted or not) are
  restored, including nested git repositories the command made.
- Edits inside a submodule or a nested repository are not on the relay branch; relay says so and adds a caution.
  Submodules are not checked out in the relay worktree: start `--accept` with `git submodule update --init`.
- Worktrees of one repository share `git stash`. Each prompt tells the agent not to use it; an entry an agent leaves
  is named (`git stash show -p <sha>`) and never touched.
- They also share `.git/config` and the hooks: relay names what changed there during a stage (never the values,
  and it changes nothing back), since it applies to your own checkout too.
- Before any agent starts, `--accept` is run once on the untouched checkout; a note says if it already passes (it then
  cannot show the task was done) or cannot run (exit 126/127).
- Notes after a stage: files the agent made that `.gitignore` hides are not on the relay branch; an agent that made its
  own branch has its commits moved onto the relay branch (in a later stage, a branch that does not build on the
  earlier stages' work is named and not taken, and the relay branch stays as it was); a pass with no file changed is one of the cautions above.
- When no stage passes, the end of the acceptance output is printed.
- `pipishrimp relay-clean [<run>] [--days 3] [--yes]` previews (or with `--yes` does) removing what runs left.
  `<run>` (id, branch name or `last`, as for `relay-log`) takes that run and the runs it went on from (`resumed_from`, at most 20) whatever their age, each by the same rules;
  if the named run is still going it is refused (exit 1) and nothing else is touched, and `--days` cannot be combined with it. What
  relay-clean keeps would be lost with `git worktree remove --force`. Without `<run>` it takes worktrees of runs
  older than that many days (finished, or interrupted and the process is dead) and the branches that hold nothing the
  user lacks (no commit of their own, only commits with the same files as the base, or contained in another local or
  remote branch that is not `relay/*`; HEAD itself does not count). A line `--link` added to `.git/info/exclude` goes
  with the last worktree that needs it. It never runs
  `git worktree prune`, so your own worktrees stay registered. A branch with unmerged work is never deleted. A
  worktree with uncommitted changes, or whose state cannot be read, or a detached HEAD with commits that are
  not on any branch, is kept together with its branch, and relay-clean prints the path and the reason. So is one
  with a repository made inside it, or a submodule with commits on no remote, and the run of a killed relay whose
  agent or check is still running (`relay-status`). Run inside a worktree that it would remove, relay-clean
  removes nothing of that run (exit 1 with `--yes`) and prints the `cd` to your checkout. Ignored
  files do not count as changes, nor do uncommitted changes that a `--resume` of that run committed unchanged. It also lists, without removing them (at most 20 for each place), worktree directories that no run record names
  (path, age, and the `git worktree remove` command), also in the temp directory, where versions before 0.1.15
  made them. A run whose process cannot be checked is left alone. After `--yes` removes a
  worktree, a stripped record goes the next time a relay starts.

**A second look: --review.** An acceptance command says only what it tests. With `--review <AGENT[:MODEL]>` (one
agent, named as in `--chain`; it may be the writer itself), each time the check passes that agent reads the change in
the same worktree and answers with a list of defects and `REVIEW: PASS` or `REVIEW: CHANGES`. Findings go back to the
agent whose work was accepted, at most `--review-rounds` times (default 1; `0` only reports them), and the result is
checked and reviewed again. The check decides, a review never does: it can cause one more round and leave a caution,
but it cannot fail an accepted run. When the round does not pass the check, relay adds a commit that puts the
accepted work back on the branch. Findings nobody worked on, and a review that could not be done, are listed under
`Accepted, but check these first:`. What the reviewer changes in the worktree is undone (ignored files may stay).
It costs one more agent run per review, plus the rounds. The findings are in `relay-log` and in `review<n>.log` in
the run's record. `--resume` keeps both options; `--review none` turns the review off.
Which reviewer: on nine finished jobs with known defects `claude:claude-sonnet-5-6` named a real one in seven, in
under two minutes each; agy in six, in ten minutes; Claude Haiku 5.5 in five, in six minutes, with one false alarm.

**Resuming a run (`--resume`).** When a relay ends without an accepted result and has a record, it prints
`Continue:  pipishrimp relay --resume <id>`. `RUN` is a run id, a unique prefix, or `last` (the newest run of
this repository).

- A resume is a new run: new id, branch, worktree and record (`resumed_from`). The old branch, worktree, index
  and record are only read. `relay-log` and `relay-status` show an older run that did not get there as
  `continued as <id>` (`continued_as` in `--json`). Resuming it again is refused (exit 2) when the continuation is
  running or was accepted, and noted when it was not.
- The task comes from the old record. Giving a text (`pipishrimp relay --resume <id> "<what is still wrong>"`, or `-` for stdin)
  starts a follow-up from the work so far (also on an accepted or NOT CHECKED run): it appends the text under
  `## Asked for after looking at the work so far`, always runs an agent, detaches unless `--foreground`, and checks
  whether `--accept` already passes on the carried-over work (a pass with changes adds a caution; with no file
  changed since the follow-up it is not accepted, unless commits were brought in without conflicts).
  When the branch the first run started on has moved, a follow-up merges those new commits into the new worktree
  only (leaving your checkout untouched), updates `base` to that branch's tip so `git diff <base>..<branch>` shows
  only relay's work and `git merge --no-edit <branch>` fast-forwards, and records `brought_in` in `run.json`. Conflicts are
  committed with their markers so the agent starts clean and is told to resolve them; remaining markers fail the
  stage (skipping `--accept`) on checked runs, become a caution with a `--resume` command on unchecked runs, and are
  remembered by a plain `--resume`. Conflicts that leave no markers are named to the agent as well, with what git
  did: binary files, a file deleted on one side and changed on the other, a file renamed on both sides (both names
  are there; one has to go) and a new file of yours that git could not place because relay moved its folder. Each
  one that the agent did not settle becomes a caution at the end and stays on record for the next round
  (`open_conflicts` in `run.json`). If bringing them in fails, the merge is aborted and
  the run goes on from the old tip; the ending then says that the merge has to be done by hand. Endings that leave
  work on a branch print `Change it:`. Every
  other option keeps the old run's value unless you give it again. After merging, start a new relay for more changes.
  The run works in the same repository and subdirectory, wherever you start it.
- What else may have happened to your branch in the meantime, and what relay does about it:
  - **Renamed or deleted, or the relay started on a detached HEAD:** the branch (or commit) checked out now is
    brought in instead, when the two have history in common. Otherwise a note says that nothing was.
  - **Another branch is checked out now:** relay still brings in the one it started from and prints the
    `git switch` that leads back to it, with the number of commits a merge here would bring along.
  - **You merged the earlier round into another branch, which is checked out now:** that branch takes the place of
    the one the relay started from.
  - **The start commit was amended, rebased or reset away:** a caution names the files that merging would bring
    back or delete, and `Compare with <branch>:` shows them. A reworded or squashed commit with the same content
    gives none.
  - **You took relay's work (a merge or a squash merge) and undid some of it:** a follow-up starts from your state;
    you and the agent are told in which files the work is gone. A file you only moved stays where you put it.
  - **You took relay's work without one of its files:** that file is named, because merging adds it again.
  - **A merge, rebase, cherry-pick or revert of your own is unfinished:** relay says so and does not advise
    `git merge --abort`, which would throw it away.
  - **You committed on the relay branch from your own checkout:** the follow-up starts from that commit. Uncommitted
    changes in the old worktree are then named and stay there.
- It refuses (exit 2) a run that is unknown, ambiguous, still running, already accepted without a follow-up text
  (it prints the `git merge` and `--resume <id> "<what to change>"` commands), or whose branch (merged or removed;
  start a new relay with the whole task) or repository is gone. It also refuses while the agent or check of a killed
  relay is still running (macOS and Linux) and prints the `kill -- -<pgid>` that stops it; relay never does that itself.
- The new branch starts at the tip of the old one. Uncommitted changes in the old worktree (new files too, not
  ignored ones) are added as one commit. Relay prints a note about whatever it cannot carry: commits on another
  branch or a detached commit (with the `git merge` command), contents of nested repositories and submodules,
  paths git refuses. It also names files that may hold conflict markers.
- The acceptance command runs first, on the carried-over work. If only the check was missing (the last stage
  finished cleanly, the host was unavailable or you stopped relay during the check, nothing uncommitted was
  carried over, `--accept` is the same), a pass accepts the run without starting an agent.
- Otherwise the chain starts from its first agent with the hand-off packet. Agents that are still out of usage
  are skipped, or waited for with `--wait-for-limit`. `base` stays the original one, so the review diff shows
  all the work.

### Teaching coding agents the relay workflow

```sh
pipishrimp skill install   # writes ~/.claude/skills/pipishrimp-relay/SKILL.md, and ~/.agents/skills/... when ~/.agents, ~/.codex or ~/.cursor exists
pipishrimp skill show      # prints the embedded skill text
```

Codex, `cursor-agent` and `agy` read `~/.agents/skills`. `--dir` writes only there. If one target is refused or
fails, the other is still written and the exit code is 1; symlinked folders pointing to the same file are written
once. Rerun `pipishrimp skill install` after `brew upgrade` to update the installed copies. A file you wrote yourself
is never overwritten without `--force`.

## Orchestrator mode

`/orchestrate` turns orchestrator mode on and opens a panel: **Left/Right** switch the agent (`main`, `subs` =
the default for all sub-agents, `explore`, `code`, `review`, `general`, then your own profiles), **Up/Down**
choose its model from the list your key can use, **Enter** applies and saves at once, **Delete** goes back to
inherit, typing filters the list, **Esc** closes. The choices are saved in the `[orchestrator]` config table
and shared with `run --orchestrate` and the desktop app.

A saved `main` model wins over the chat's `/model`, which says so; `/orchestrate main none` (or **Delete** on
`main` in the panel) makes the main agent follow `/model` again. `run --model` overrides it for that run.
`run --provider <other than the saved one>` leaves out the saved main model and a worker model that was only
suggested; worker and profile models you chose stay.

Sub-agents can be named: `/orchestrate profile add tester review [model]` creates a profile (a name, one of
the four roles, an optional model and an optional prompt: `/orchestrate profile prompt tester <text>`); the
main agent is told which profiles exist and can start one with `spawn_agent profile=tester`. `profile list`,
`rm`, `model` and `prompt` manage them.

A worker can also be another coding agent installed on this machine instead of a model. In the `/orchestrate`
panel, on every worker tab (`subs`, the four roles and your profiles; not `main`), the agents found here are
listed right after `inherit` (`agent:claude`, `agent:codex`, `agent:agy`, `agent:cursor-agent`). Enter on one opens
that agent's own model list: its default first, then the models it offers (`agy` and `cursor-agent` print their
own list, fetched in the background; `claude` offers `sonnet`, `opus`, `haiku` and your provider's claude ids; you
can also type any model id). In the config this is `workerModels.code = "agent:claude"` or
`"agent:agy:claude-sonnet-5-5-medium"`. Such a worker can edit files whatever its role (those tools' own permissions
are not limited by the role), which is why it always works in its own worktree.

When the main agent spawns such a worker, pipishrimp starts that tool with your own login, in a new git worktree of
the working folder, and stops it on cancel or timeout, and when pipishrimp itself is ended by a signal (a closed
terminal, `kill`). Its report has two parts kept apart: what the tool said (its
own words, not checked) and what pipishrimp checked afterwards (how it ended, which files it changed, and the branch
they are committed on, with the `git diff` to review and the `git merge` to keep them); your own checkout is not
touched, and nothing is left behind when it changed no file. Its cost is not known (it may be your subscription),
so none is shown. The working folder must be a git repository.

As soon as the mode is on, the agents panel (Ctrl-G to focus) draws a fan-out graph: a `main` node and a dim
standby node for every role and profile with the model it will use; a node lights up when a worker starts
and shows its state (running, done, failed, timed out, cancelled). Enter on a standby node opens the model
panel on that slot, Enter on a running worker opens its transcript, `x` cancels it, `v` switches to a list.

To watch a worker live: **Ctrl-G** focuses the panel, **Up/Down** select the worker, **Enter** opens its live
transcript (newest output at the bottom, follows the tail until you scroll up with PageUp/PageDown; **End**
follows again), **Esc** goes back, **x** cancels it. Mouse support is off by default because capturing the
mouse stops your terminal's own text selection: `/mouse on` (saved in `config.toml`) lets you click a node in
the panel (a worker opens its transcript, a standby node or `main` opens the model panel), click the
transcript header or footer to go back, and scroll with the wheel. While it is on, hold Shift (Option in
Terminal.app and iTerm2) and drag to select text; `/mouse off` restores plain selection.

## Update notice

When the chat opens, pipishrimp checks the public GitHub releases at most once a day, in the background, and the
next start says when a newer version is out (with `brew upgrade pipishrimp` for a Homebrew install). The request is
an anonymous GET with a `pipishrimp/<version>` user agent; nothing about you or your projects is sent. `doctor`
shows the result. Off with `PIPISHRIMP_NO_UPDATE_CHECK=1`; it never runs when `CI` is set or with `--offline`.
No other telemetry exists: besides your model provider, pipishrimp only contacts the plugin registry (plugin
commands), the pricing catalog (`pricing update`) and GitHub releases (this check).

## Files, data and uninstall

| What | Where |
| --- | --- |
| Binary | wherever you installed it (for example `~/.local/bin/pipishrimp`) |
| Config dir | `<config_dir>/pipishrimp`: `config.toml`, the `secrets.toml` fallback (Linux without secret service), `pipishrimp-tui.log` |
| Data dir | `<data_local_dir>/pipi-shrimp-agent`: `data.db` plus `data.db-wal` and `data.db-shm`, and `plugins/` |
| Keychain item | service `com.pipishrimp.agent`, account `provider-api-key:<provider-id>` |

`<config_dir>` is `~/Library/Application Support` on macOS and `~/.config` on
Linux; `<data_local_dir>` is `~/Library/Application Support` on macOS and
`~/.local/share` on Linux. `PIPI_SHRIMP_DATA_DIR` overrides the data dir and `PIPISHRIMP_CONFIG_DIR` the
config dir (each is the directory itself).

The data dir is **shared with the desktop app**: both open the same
`data.db`, so chats made in one show up in the other. Do not run builds of very
different ages against the same database. A build refuses a database written by
a newer version (it tells you to update); older data is migrated in place and a
backup is kept next to it.

The keychain item is shared with the desktop app too, so `pipishrimp logout`
also signs the desktop out.

To uninstall:

1. `pipishrimp logout --provider <id>` for each provider you logged in to
   (deletes the keychain item or the `secrets.toml` entry).
2. Delete the binary.
3. Delete the config dir. Delete the data dir only if you also do not use the
   desktop app, or accept losing its chats.
