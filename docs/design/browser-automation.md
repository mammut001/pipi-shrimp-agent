# Browser automation

Browser control is a **plugin**, not part of the core. pipishrimp does not ship its own browser engine: two
plugins wrap maintained MCP servers, and their tools go to the same agent, with the same permission prompts,
in the TUI, in `pipishrimp run` and in the desktop app.

| Plugin | Server | Browser | Use it for |
| --- | --- | --- | --- |
| `browser` | Microsoft [Playwright MCP](https://playwright.dev/mcp/introduction) `@playwright/mcp@0.0.86` | A Chrome window of its own, visible, profile kept per project folder | Most tasks. Log in once in that window, the login is kept |
| `chrome` | Google [Chrome DevTools MCP](https://developer.chrome.com/docs/devtools/agents/use-cases/auto-connect) `chrome-devtools-mcp@1.15.0 --autoConnect` | The Chrome you already have open (144+), your tabs and logins | Tasks that need your real session. Chrome asks you to allow each connection |

Sources: `packaging/plugin-registry/plugins/{browser,chrome}`. Install with `pipishrimp plugin install browser`
(or `chrome`). Both need Node.js (`npx`); the first start downloads the pinned package, and the turn shows
"starting browser/playwright (the first start downloads it and can take a minute)" while it waits, then
"started browser/playwright" once the server listed its tools (up to the
plugin's `timeout_secs`, 120 s: the ~40 MB download is not cut off at the usual 30 s handshake limit). Without Node.js the
transcript says so ("command 'npx' was not found on PATH: install Node.js 20 or newer"). The desktop app starts
the core with the `PATH` of your login shell, so a Node.js from Homebrew, nvm or the installer is found even
when the app was opened from the Finder or the Dock (which give apps only `/usr/bin:/bin:/usr/sbin:/sbin`).
On Windows `npx` is `npx.cmd`: the plugin runtime looks a command up with `.com .exe .bat .cmd` (the extensionless
`npx` Node.js installs next to it is a Git Bash script Windows cannot start) and passes the system variables Node.js
needs (`SYSTEMROOT`, `APPDATA`, `LOCALAPPDATA`, `PROGRAMFILES`, ...), without a console window.
Without Google Chrome, `pipishrimp plugin env browser PLAYWRIGHT_MCP_BROWSER=msedge` (or
`PLAYWRIGHT_MCP_EXECUTABLE_PATH`, or the same variable in the environment) picks another browser from the next
message on, also in a running desktop app; `PLAYWRIGHT_MCP_HEADLESS=true` hides the window. The `browser` plugin passes only these three
`PLAYWRIGHT_MCP_*` variables (and the proxy variables in both spellings) to the server.

## Why not our own engine

The desktop app used to carry a CDP engine (about 9k lines of Rust, 18k lines of TypeScript): its own agent
loop with direct provider calls, a hand-built page model, three engines behind flags, and a Chrome started with
`--remote-debugging-port`. It did not share context or permissions with the chat, and it only ran in the
desktop. It was removed in the 2026-12 desktop rewrite.

## How a page reaches the model

- Both servers describe the page as an **accessibility snapshot**: roles, names and a `ref` / `uid` per
  element. The model acts by ref, never by screen coordinates.
- Playwright MCP runs with `--snapshot-mode none`: action replies are short (URL, title, an open dialog), with
  no link to a snapshot file the model cannot open. The model reads the page with `browser_find` (search the
  snapshot, cheap) or `browser_snapshot`. A whole snapshot of a big site is 60 to 130 KB (GitHub repository
  page 87 KB, releases 127 KB; Chrome DevTools MCP's `take_snapshot` of the releases page 110 KB), and plugin
  tool results are capped at 64 KiB, which cuts them before the main content. The `web-browsing` skill has the
  model start big sites with an outline (`depth: 6`, 5 to 18 KB on those pages) and read a region by `target`
  (a ref, or a selector such as `main`). A reply that is cut anyway is kept whole: `read_cut_output` reads on
  or searches it (with `find`, the lines that carry the wanted text and their ref or uid), which is how the
  `chrome` plugin, whose snapshot has no depth or target, reads big pages.
- Screenshots reach the model when it reads images. An MCP image block becomes an image on the tool
  result (`pipishrimp-runtime/src/tool_image.rs` checks it: PNG, JPEG, GIF or WebP by its bytes, at most
  ~2.6 MB and 8000 px a side, two per result; anything else is replaced by a note so a provider never
  rejects the stored history). The engine sends it inside the Anthropic `tool_result`, or as one user
  message right after the run of OpenAI tool messages. Providers without image support (DeepSeek) get a
  one-line note instead. Custom OpenAI-compatible endpoints (OpenRouter, proxies) get images for model
  families known to read them (Claude, GPT-4o/4.1/5, Gemini, Pixtral, `*-vl`, `*4v`); if an endpoint
  still rejects a request over images, it is retried once without them and that endpoint and model get
  no images for the rest of the process. A request keeps the newest four images, each counted as ~1.6k
  tokens for compaction. The desktop shows the screenshot under the tool call.
- The `browser` plugin writes screenshots, downloads and console logs to `{data_dir}/output`
  (`<data dir>/plugins/browser/data/output`), never into the project, and names them by absolute path
  (`--file-paths absolute`). Old files there are deleted past 50 MiB, so the skill has the model copy a
  download the user wants to keep to the folder they name (checked: download, then `cp` into the project).

## Permissions

Each manifest lists every tool the server offers with a claim the core clamps:

- read-only, low risk: snapshot, find, screenshot, console and network reads, wait;
- medium: navigate, click, type, fill, select, press key, tabs, dialogs;
- high: JavaScript evaluation, running Playwright code, file upload, drop.

In `ask` mode the medium and high tools prompt. "Allow browser actions for this session" (the desktop's
button; the core grants the request's `suggestedScope`, `browser__playwright__*`) covers every low- and
medium-risk tool of that plugin's server for the rest of the session, so a task asks once instead of once
for navigate, once for click, once for type; high-risk tools are still asked one by one. The `chrome` plugin starts its server with JavaScript evaluation, performance, memory and
emulation tools turned off, usage statistics off and sensitive network headers redacted. The `browser` plugin
starts Playwright MCP with `--no-webmcp`, so a page cannot register tools of its own for the agent.

The skills (`web-browsing`, `your-chrome`) tell the model to treat page text as untrusted, never to type
secrets it was not given, and to stop before anything that spends money, sends, posts or deletes.

## Testing

`pipishrimp run "/browse ..."` with a scripted OpenAI-compatible fake provider and a local test page drove
navigate, snapshot, type, click and find through the real Playwright MCP server and Chromium; the desktop app
ran the same flow through the dev bridge with permission prompts. The `chrome` plugin's tool flow was run
against a Chromium started with a debugging port (`--browserUrl`), not through `--autoConnect`.

Big pages were run the same way against github.com: `browser_navigate` to the Playwright releases page,
`browser_snapshot` (129 KB, cut at 64 KiB), `read_cut_output` with `find: "Next"` (found the "Next page" link
past the cut), `browser_click` on its ref, which opened page 2. The `chrome` plugin (pointed at a Chromium with
a debugging port) did the same: `take_snapshot` cut at 65,507 of 110,950 bytes, `read_cut_output` found
`uid=1_2816 link "Next page"`, and `click` on that uid opened page 2.

The screenshot path was checked the same way: `browser_take_screenshot` through the real server, with
fake OpenAI and Anthropic providers that report the image they received (a 1280x720 PNG), and in the
desktop app, which showed it under the tool call.

## Install

`pipishrimp plugin install browser` (or `chrome`) downloads the package from the default registry, this
repository's `packaging/plugin-registry` on `main`, and checks its sha256. Installing from the branch's
raw URL was tested the same way.

No terminal is needed: `/browse <task>` and `/chrome <task>` are in the `/` menu before their plugin is installed,
and sending one in the TUI or the desktop app offers to install it (a first yes, then the CLI's summary of what the
plugin provides and a second yes), then runs the command. In
the desktop app the summary and the second yes are a native dialog owned by the shell. This was run in the
desktop app through the dev bridge from an empty data directory: install, then the browser task, in one go.

## Tools on demand

Every request used to carry the tool schemas of every installed plugin, whether the task needed a browser or
not. Measured on one request of `pipishrimp run` (JSON of the tool definitions as sent to an OpenAI-compatible
provider): built-in tools 6.5 KB, `browser` 20 KB (25 tools), `chrome` 22 KB (26 tools, with performance,
memory and emulation already turned off): about 10k tokens a request with both, and two sets of browser tools
for the model to choose from.

A plugin that ships skills now has its tools offered only once the session uses it: a skill of it was loaded
(`/browse` and `/chrome` ask for that first; the skills block of the system prompt says loading a skill brings
its plugin's tools), or one of its tools was called, in this session's history too. The tools appear in the
next model request of the same turn. Measured with both plugins installed and the real servers: a coding
question sends 6.5 KB of tool schemas (49 KB before); a browsing task sends 6.5 KB until `load_skill
web-browsing`, then 26.7 KB, and the `chrome` tools stay out. A turn with a tool allowlist offers what it
names at once. The plugin servers still start when a turn starts (their tools are listed then).
