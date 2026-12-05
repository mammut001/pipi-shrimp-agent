# Dev helpers

- `core-bridge.mjs` – run the desktop UI in a plain browser against the real core. It spawns
  `pipishrimp serve` (`PIPISHRIMP_BIN`, else `src-tauri/target/debug/pipishrimp`, else the one on PATH)
  and relays JSON-RPC over HTTP + server-sent events on `127.0.0.1:4317`. The UI picks the bridge up
  automatically when it is not running inside Tauri (`VITE_CORE_BRIDGE` overrides the URL). Folder picking
  and confirmations fall back to `window.prompt` / `window.confirm`.

  ```bash
  pnpm dev:core   # terminal 1 (accepts the same env as the CLI, e.g. PIPISHRIMP_CONFIG_DIR)
  pnpm dev        # terminal 2, then open http://127.0.0.1:5173
  ```

  Together with the fake provider below this gives a full end-to-end setup with no real model and no
  keychain: point `PIPISHRIMP_CONFIG_DIR` at a config whose `base_url` is the fake server, and set
  `OPENAI_API_KEY=sk-fake` and `PIPI_SHRIMP_DATA_DIR` to a scratch folder.

- `fake_orchestrator_provider.py <port> [logfile]` – a tiny OpenAI-compatible streaming server for
  exercising orchestrator mode end to end without a real model. When a request offers the
  `spawn_agent` tool it spawns an `explore` and a `code` worker, answers worker requests with a
  short summary (delay via `WORKER_DELAY`, seconds), and finishes once `<agent-result>` blocks
  arrive. Each request is logged as `kind model action tools=[...]`, which makes it easy to check
  which tools every agent was offered.

  ```bash
  python3 tools/dev/fake_orchestrator_provider.py 18811 /tmp/orch.log &
  mkdir -p /tmp/orch-cfg && printf 'provider = "openai"\nbase_url = "http://127.0.0.1:18811/v1"\nmodel = "fake-orch"\n' > /tmp/orch-cfg/config.toml
  PIPISHRIMP_CONFIG_DIR=/tmp/orch-cfg OPENAI_API_KEY=sk-fake pipishrimp run --orchestrate --worker-model fake-worker "build the feature"
  ```
  It never touches the keychain (the key comes from the environment).
