# 2026-12-05 iteration: what changed and how it was checked

All commits are on `feat/pipishrimp-cli` (PR #229). Commit ids are from `git log 5570592..HEAD`.

## Asked for, and done

| Ask | What exists now | How it was checked |
| --- | --- | --- |
| Fewer CI minutes | Draft PRs run no CI; a cheap "changed areas" job skips work a PR does not touch (`d8f1cab`). PR #229 is a draft except while CI is deliberately run. | pushes to the draft showed every workflow "skipped" |
| Orchestrator UI in the right panel, chat column clean | Orchestrator card at the top of the right panel's main tab, narrow 330-unit layout, inline worker detail with Back, small status chip in the chat (`4287467`, `47c6a49` display-width truncation for Chinese) | demo page in the browser (idle, running, failed, narrow window), real app shell in the browser (chip expands inline when the right panel is hidden) |
| Redundant "session goal" panel | duplicate clarify button, duplicate label and the long description removed (`1237774`) | jest |
| Watch a sub-agent from the CLI TUI | hints ("Ctrl-G to watch live"), LIVE tag, opt-in `/mouse` (click a node = Enter, wheel scrolls) (`d92d5a3`) | real model in a real terminal (pty): live worker transcript opened by key and by an SGR mouse click; mouse mode released on quit, SIGTERM, panic |
| CLI standalone | database refuses a newer schema, safe concurrent init, consistent backups, `doctor` reports the schema, no keychain read with an env key, non-tty guard, real install docs, priced current Claude models, clear message without a provider (`fd3fd8f`, `67e580d`, `af6b04d`, `6ff46bc`, `4a19086`) | fresh temp dirs with the real binary: `doctor`, `models`, first-run onboarding, `/goal`, orchestrated runs, Ctrl-C with a live worker (no orphan processes) |
| Desktop = display + control over the CLI core | models picked from the core's live list and saved through `config.set` (`1a54d20`); chats resume their core session after a restart (`048d5af`); persona, output folder, session goal, memories and core.md reach the core as `systemPromptSuffix` (`1088418`, `5d9a8af`) | unit tests, a replay of a capture of a real orchestrated run (`f5a5e71`); NOT run inside the real desktop app |

## Housekeeping done at the owner's request ("do all")

- `cli-v0.1.0` is no longer "Latest"; desktop `0.0.6` is again.
- Homebrew formula published to `mammut001/homebrew-tap` (0.1.0; one `on_linux` block after `brew style`).
- 239 of my own test sessions deleted from the real database (11 of the owner's kept), after a verified backup at
  `<data dir>/backups/pre-cleanup-20261205.sqlite`. Delete that file when satisfied.

## Known gaps

- Nothing here was run inside the real desktop app; the orchestrator card, model picker and prompt suffix are covered by
  the demo page, unit tests and a real core, not by the app itself.
- Whether a desktop chat and its core session both appear in the sidebar is unverified.
- The desktop still carries a legacy TypeScript engine (see `docs/desktop-on-cli.md`).
- The price table is a snapshot; `pipishrimp pricing status | update` (`0f37933`) refreshes it, checked against a local
  fake catalog but not yet against the real OpenRouter.
- The engine crate has older clippy warnings, so it is not in the CI clippy set.
