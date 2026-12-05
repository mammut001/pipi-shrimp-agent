# chrome

Lets the agent use the Chrome you already have open, with your tabs and logins, through Google's
[Chrome DevTools MCP](https://developer.chrome.com/docs/devtools/agents/use-cases/auto-connect) server
(`--autoConnect`). For a separate, agent-only browser use the `browser` plugin instead.

Setup (once): Chrome 144 or later, open `chrome://inspect/#remote-debugging` and turn remote debugging
on. When the agent first connects, Chrome asks you to allow it.

- `/chrome <task>` runs a task in your Chrome; the tools are also there for any message.
- Tools appear as `chrome__devtools__*` and go through the normal permission prompt. Reading tools are
  read-only; clicking and typing ask in `ask` mode; uploading files is high risk.
- JavaScript evaluation, performance tracing, memory and device emulation tools are turned off.
- Usage statistics and CrUX lookups are turned off; sensitive network headers are redacted.
- Models that read images see the screenshots they take.
- Everything the agent does happens as you, in your profile. Use it only for tasks you would do yourself.

Requirements: Node.js 20.19+ (`npx`). Install: `pipishrimp plugin install chrome`.
