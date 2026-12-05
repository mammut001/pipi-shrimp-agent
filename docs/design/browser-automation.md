# Browser automation

Browser control is a **plugin**, not part of the core. pipishrimp does not ship its own browser engine: two
plugins wrap maintained MCP servers, and their tools go to the same agent, with the same permission prompts,
in the TUI, in `pipishrimp run` and in the desktop app.

| Plugin | Server | Browser | Use it for |
| --- | --- | --- | --- |
| `browser` | Microsoft [Playwright MCP](https://playwright.dev/mcp/introduction) `@playwright/mcp@0.0.86` | A Chrome window of its own, visible, profile kept per project folder | Most tasks. Log in once in that window, the login is kept |
| `chrome` | Google [Chrome DevTools MCP](https://developer.chrome.com/docs/devtools/agents/use-cases/auto-connect) `chrome-devtools-mcp@1.15.0 --autoConnect` | The Chrome you already have open (144+), your tabs and logins | Tasks that need your real session. Chrome asks you to allow each connection |

Sources: `packaging/plugin-registry/plugins/{browser,chrome}`. Install with `pipishrimp plugin install browser`
(or `chrome`). Both need Node.js (`npx`); the first start downloads the pinned package.

## Why not our own engine

The desktop app used to carry a CDP engine (about 9k lines of Rust, 18k lines of TypeScript): its own agent
loop with direct provider calls, a hand-built page model, three engines behind flags, and a Chrome started with
`--remote-debugging-port`. It did not share context or permissions with the chat, and it only ran in the
desktop. It was removed in the 2026-12 desktop rewrite.

## How a page reaches the model

- Both servers describe the page as an **accessibility snapshot**: roles, names and a `ref` / `uid` per
  element. The model acts by ref, never by screen coordinates.
- Playwright MCP's action replies are short (URL, title, a link to the snapshot file). The model reads the page
  with `browser_find` (search the snapshot, cheap) or `browser_snapshot` (with `depth` or a `target` ref on
  large pages). Plugin tool results are capped at 64 KiB.
- Screenshots are not shown to the model yet: MCP image blocks are dropped by the core
  (`pipishrimp-runtime/src/plugin_mcp.rs`, `format_result`). The `browser` plugin runs with
  `--image-responses omit` and saves screenshots to a file.
- The `browser` plugin writes snapshots, screenshots and console logs to `{data_dir}/output`
  (`<data dir>/plugins/browser/data/output`), never into the project.

## Permissions

Each manifest lists every tool the server offers with a claim the core clamps:

- read-only, low risk: snapshot, find, screenshot, console and network reads, wait;
- medium: navigate, click, type, fill, select, press key, tabs, dialogs;
- high: JavaScript evaluation, running Playwright code, file upload, drop.

In `ask` mode the medium and high tools prompt, and "Allow for this session" covers one tool for the rest of
the session. The `chrome` plugin starts its server with JavaScript evaluation, performance, memory and
emulation tools turned off, usage statistics off and sensitive network headers redacted.

The skills (`web-browsing`, `your-chrome`) tell the model to treat page text as untrusted, never to type
secrets it was not given, and to stop before anything that spends money, sends, posts or deletes.

## Testing

`pipishrimp run "/browse ..."` with a scripted OpenAI-compatible fake provider and a local test page drove
navigate, snapshot, type, click and find through the real Playwright MCP server and Chromium; the desktop app
ran the same flow through the dev bridge with permission prompts. The `chrome` plugin's tool flow was run
against a Chromium started with a debugging port (`--browserUrl`), not through `--autoConnect`.

## Next

- Pass screenshots to models that accept images (tool results with image parts in the engine's provider
  adapters).
