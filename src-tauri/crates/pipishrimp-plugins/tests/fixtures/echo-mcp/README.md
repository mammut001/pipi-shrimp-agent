# echo-mcp

An example MCP plugin: one `[[mcp_servers]]` entry whose server is a single python3 script
(`bin/server.py`). It is the fixture of the plugin, runtime and CLI tests and is walked
through in `docs/cli-plugins.md`.

    pipishrimp plugin install ./echo-mcp
    pipishrimp plugin info echo-mcp
