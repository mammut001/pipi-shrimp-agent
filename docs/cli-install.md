# Installing and using the `pipishrimp` CLI

`pipishrimp` is the terminal front end to the pipi-shrimp-agent core. It is a
single Rust binary with no Tauri/desktop dependencies.

## Install

### Homebrew (macOS and Linux)

```sh
brew install mammut001/tap/pipishrimp
pipishrimp --version
```

### Manual download

Download `pipishrimp-<version>-<target>.tar.gz` from the
[releases page](https://github.com/mammut001/pipi-shrimp-agent/releases)
(look for tags starting with `cli-v`). Targets: `aarch64-apple-darwin`,
`x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`.
Verify against the `.sha256` file, extract, and put `pipishrimp` on your `PATH`.

### From source

```sh
cd src-tauri && cargo install --path crates/pipishrimp-cli
```

## Usage

```sh
pipishrimp                 # interactive session in the current directory
pipishrimp -c              # continue this folder's latest chat
pipishrimp run "<prompt>"  # run one task non-interactively and exit
pipishrimp research run    # improve-until-plateau loop (plan it with /research in the chat; docs/cli-research.md)
pipishrimp doctor          # check config, keychain, provider, git and pdftotext
pipishrimp serve           # run as a long-lived server for other front ends
pipishrimp --help          # authoritative list of commands and flags
```

Run `pipishrimp <command> --help` for the options of each command; the flags
below reflect the intended design and `--help` is the source of truth.

## Permission modes

pipishrimp runs in **turbo mode by default**: every tool call (file writes,
shell commands) is auto-approved and nothing prompts. Use it in a project
folder you trust, or in a disposable sandbox or container.

There is no sandbox around the agent: the old blocklists for system directories, the
"dangerous command" refusals and the allowed-roots check are deleted from the
engine, so commands and file paths run as written (the shell is yours). (The
desktop app keeps path checks only for the commands its webview can call, such as
the terminal folder and database export.) The
one guard is that **destructive calls are confirmed every single time**, in
every mode including turbo: `rm`/`rmdir`/`unlink`/`shred`, `find -delete`,
`git clean`, `git reset --hard`, force pushes, `git branch -D`, discarding
checkouts, `dd`, `rsync --remove-source-files`, scripting one-liners that call a deletion API
(`shutil.rmtree`, `os.remove`, `fs.rmSync`, `FileUtils.rm_rf`, ...), and tools whose name says
delete/remove/drop. The check is a best-effort scan of the command text (a false alarm costs one
confirmation; deliberately obfuscated commands are not caught). The prompt is
preceded by a `⚠ destructive` notice, offers no "allow for the session" option,
and a session grant never covers these calls. Where nobody can answer
(`pipishrimp run`, orchestrator workers without a client) they are refused.
A bound project folder still confines file tools to that folder (the
orchestrator relies on it to scope workers).

`pipishrimp run --permission-mode <mode>` (and the `permissionMode` protocol
field) can still restrict a run:

| Mode | Behavior |
| --- | --- |
| `allow-all` (default) | Everything runs without asking. |
| `allow-read-only` | Only read-only tools run; writes and commands are refused. |
| `deny` | Every tool call is refused; the model can only answer in text. |
| `ask` | Opt-in: risky tools prompt for approval (TUI/desktop only). |

## Sessions

Every chat is saved (the same database the desktop app uses). `pipishrimp -c` (`--continue`) picks up the
most recent session of the folder you start it in and shows where the conversation stopped. In the chat:
`/sessions` lists this folder's sessions (newest first, with their age), `/sessions all` lists every folder,
`/resume <id>` switches to one (Tab completes ids), `/new` starts a fresh one. A new session is named after
its first message; `/rename <title>` changes the name. `/delete <id>` removes a saved session and its messages
for good: it describes what it will delete and only does so when you repeat the same command (the current
session and running ones cannot be deleted).
Opening and closing the chat leaves nothing behind: the session a chat created on its own is deleted again when
nothing was sent, and the next chat in the same folder removes untouched `CLI session` leftovers of killed chats
(older than an hour).
