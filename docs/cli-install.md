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
pipishrimp run "<prompt>"  # run one task non-interactively and exit
pipishrimp serve           # run as a long-lived server for other front ends
pipishrimp --help          # authoritative list of commands and flags
```

Run `pipishrimp <command> --help` for the options of each command; the flags
below reflect the intended design and `--help` is the source of truth.

## Permission modes

The agent asks before taking risky actions (writing files, running shell
commands). The permission mode controls how much it asks:

| Mode | Behavior |
| --- | --- |
| default / ask | Prompts for approval of each risky action. |
| accept-edits | File edits are applied without prompting; commands still prompt. |
| danger / bypass | Nothing prompts. Only use in a disposable sandbox or container. |

For non-interactive `run` and `serve`, there is no one to answer prompts, so
choose the mode explicitly and prefer the most restrictive one that works.
