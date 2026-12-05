# Dev helpers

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
