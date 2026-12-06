# browser

Browser automation for pipishrimp: the agent drives a real Chrome window through Microsoft's
[Playwright MCP](https://playwright.dev/mcp/introduction) server.

- Tools appear as `browser__playwright__browser_*` and go through the normal permission prompt.
  Reading tools (snapshot, find, screenshot, console, network) are read-only; clicking and typing ask
  in `ask` mode ("Allow browser actions for this session" covers all of them); running JavaScript and
  uploading files are high risk and asked one by one.
- Pages cannot add tools of their own (`--no-webmcp`).
- `/browse <task>` sends a browsing task; the `web-browsing` skill tells the model how to use the tools.
- The browser is visible and keeps its profile (and your logins) per project folder.
- Screenshots, downloads and console logs are written to the plugin's data folder
  (`<data dir>/plugins/browser/data/output`), not to your project. Files of earlier sessions are
  deleted, oldest first, once the folder passes 50 MiB: the agent copies a download you want to keep
  to the folder you name.
- Models that read images (Claude, GPT, Gemini, MiniMax, vision models on OpenRouter) also see the
  screenshots they take; others get the file path only.

Requirements: Node.js 20+ (`npx`) and Google Chrome. The first start downloads the pinned
`@playwright/mcp` package; to do that ahead of time run `npx -y @playwright/mcp@0.0.86 --version`.

Another browser, or no window: set these with `pipishrimp plugin env browser KEY=VALUE` (used from the
next message on, by the CLI and the desktop app; `--unset KEY` removes it), or in the environment
pipishrimp starts from:

- `PLAYWRIGHT_MCP_BROWSER=msedge` uses Microsoft Edge instead of Chrome (`firefox` and `webkit` need
  `npx playwright install firefox` / `webkit` first).
- `PLAYWRIGHT_MCP_EXECUTABLE_PATH=/path/to/chrome` uses that Chrome or Chromium binary.
- `PLAYWRIGHT_MCP_HEADLESS=true` runs it without a window (you cannot sign in by hand then). On Linux
  without a display it already runs that way.

Install: `pipishrimp plugin install browser` (or `pipishrimp plugin install ./browser` from this folder).
