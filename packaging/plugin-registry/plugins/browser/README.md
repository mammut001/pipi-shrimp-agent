# browser

Browser automation for pipishrimp: the agent drives a real Chrome window through Microsoft's
[Playwright MCP](https://playwright.dev/mcp/introduction) server.

- Tools appear as `browser__playwright__browser_*` and go through the normal permission prompt.
  Reading tools (snapshot, find, screenshot, console, network) are read-only; clicking and typing ask
  in `ask` mode; running JavaScript and uploading files are high risk.
- Pages cannot add tools of their own (`--no-webmcp`).
- `/browse <task>` sends a browsing task; the `web-browsing` skill tells the model how to use the tools.
- The browser is visible and keeps its profile (and your logins) per project folder.
- Snapshots, screenshots and console logs are written to the plugin's data folder
  (`<data dir>/plugins/browser/data/output`), not to your project.
- Models that read images (Claude, GPT, Gemini, MiniMax, vision models on OpenRouter) also see the
  screenshots they take; others get the file path only.

Requirements: Node.js 20+ (`npx`) and Google Chrome. The first start downloads the pinned
`@playwright/mcp` package; to do that ahead of time run `npx -y @playwright/mcp@0.0.86 --version`.

Install: `pipishrimp plugin install browser` (or `pipishrimp plugin install ./browser` from this folder).
