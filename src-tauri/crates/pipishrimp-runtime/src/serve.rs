//! NDJSON protocol server wired to the real engine-backed runtime.
//!
//! `config.set {key:"provider", value:{id,style,baseUrl,model,apiKey}}` is
//! intercepted here (the key never reaches the core or any log) and stored in
//! the [`SharedProvider`] the LLM client reads. Every other line is forwarded
//! untouched to `pipishrimp_core::serve` over an in-memory pipe, and its
//! output is merged with our own replies onto the real writer.

use crate::provider::{new_shared, ProviderConfig, SharedProvider};
use crate::{EngineLlmClient, EngineToolExecutor, SqliteSessionStore};
use pipishrimp_core::{
    serve_runtime_with_options, ClientCapabilityToolExecutor, InteractiveGate, RuntimeConfig,
    RuntimeDeps, ServeOptions, SessionRuntime,
};
use pipishrimp_protocol::{error_code, method};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{duplex, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

/// Build the production dependencies. The provider cell starts empty.
pub fn engine_deps(
    provider: SharedProvider,
) -> anyhow::Result<(RuntimeDeps, Arc<InteractiveGate>)> {
    let gate = Arc::new(InteractiveGate::new());
    let deps = RuntimeDeps {
        llm: Arc::new(EngineLlmClient::new(provider)),
        tools: Arc::new(ClientCapabilityToolExecutor::new(Arc::new(
            crate::PluginProviderHost::new(Arc::new(crate::PluginMcpToolExecutor::new(Arc::new(
                EngineToolExecutor::new(),
            )))),
        ))),
        store: Arc::new(SqliteSessionStore::open()?),
        permissions: gate.clone(),
    };
    Ok((deps, gate))
}

/// If `line` is a `config.set` for the provider, handle it and return the
/// JSON-RPC reply to send. `None` means "not ours, forward to the core".
pub fn intercept_config_set(line: &str, provider: &SharedProvider) -> Option<Value> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v.get("method")?.as_str()? != method::CONFIG_SET {
        return None;
    }
    let params = v.get("params")?;
    if params.get("key")?.as_str()? != "provider" {
        return None;
    }
    let id = v.get("id")?.clone();
    let reply = match serde_json::from_value::<ProviderConfig>(
        params.get("value").cloned().unwrap_or(Value::Null),
    ) {
        Ok(cfg) => {
            *provider.write().unwrap() = Some(cfg);
            json!({"jsonrpc": "2.0", "id": id, "result": {}})
        }
        Err(e) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": error_code::INVALID_PARAMS, "message": format!("invalid provider config: {e}")}
        }),
    };
    Some(reply)
}

/// Serve one client connection with the real engine-backed core (settings in memory).
pub async fn serve_engine<R, W>(reader: R, writer: W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_engine_with_config(reader, writer, None).await
}

/// [`serve_engine`] with the `config.get`/`config.set` store the host chooses (`pipishrimp
/// serve` persists the orchestrator settings in the CLI's config file); `None` = in memory.
pub async fn serve_engine_with_config<R, W>(
    reader: R,
    writer: W,
    config: Option<Arc<dyn pipishrimp_core::ConfigStore>>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let provider = new_shared();
    let (deps, _gate) =
        engine_deps(provider.clone()).map_err(|e| std::io::Error::other(format!("{e:#}")))?;
    serve_inner(reader, writer, deps, provider, config).await
}

/// Same as [`serve_engine`] with caller-supplied deps (tests).
pub async fn serve_with_deps<R, W>(
    reader: R,
    writer: W,
    deps: RuntimeDeps,
    provider: SharedProvider,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_inner(reader, writer, deps, provider, None).await
}

async fn serve_inner<R, W>(
    reader: R,
    writer: W,
    deps: RuntimeDeps,
    provider: SharedProvider,
    store: Option<Arc<dyn pipishrimp_core::ConfigStore>>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // core <-> proxy pipe
    let (proxy_end, core_end) = duplex(1 << 16);
    let (core_r, core_w) = tokio::io::split(core_end);
    // Orchestrator cost accounting prices tokens from the engine pricing table.
    let config = RuntimeConfig {
        environment_prompt: true,
        checkpoint_dir: Some(pipishrimp_engine::database::get_data_directory().join("checkpoints")),
        lock_dir: Some(pipishrimp_engine::database::get_data_directory().join("locks")),
        ..RuntimeConfig::default()
    };
    let runtime = SessionRuntime::new(deps, config)
        .with_pricing(std::sync::Arc::new(crate::EnginePricing::load()));
    let mut options = ServeOptions::default()
        .with_models(Arc::new(crate::models::ProviderModelCatalog(
            provider.clone(),
        )))
        .with_schema_version(pipishrimp_engine::database::latest_schema_version() as u32);
    if let Some(c) = store {
        options = options.with_config(c);
    }
    let core = tokio::spawn(serve_runtime_with_options(core_r, core_w, runtime, options));
    let (from_core, mut to_core) = tokio::io::split(proxy_end);

    let out = Arc::new(Mutex::new(writer));

    let out_task = {
        let out = out.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(from_core).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut w = out.lock().await;
                if w.write_all(line.as_bytes()).await.is_err()
                    || w.write_all(b"\n").await.is_err()
                    || w.flush().await.is_err()
                {
                    break;
                }
            }
        })
    };

    let mut reader = BufReader::new(reader);
    // Keep the buffer outside the loop and clear it after each line so read_until stays cancel-safe.
    let mut raw = Vec::new();
    let mut io_err = None;
    loop {
        match reader.read_until(b'\n', &mut raw).await {
            Ok(0) => break,
            Err(e) => {
                // Keep the normal shutdown path so running turns are cancelled before returning.
                io_err = Some(e);
                break;
            }
            Ok(_) => {}
        }
        if raw.last() == Some(&b'\n') {
            raw.pop();
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
        }
        let reply = match std::str::from_utf8(&raw) {
            Ok(text) if text.trim().is_empty() => {
                raw.clear();
                continue;
            }
            Ok(text) => intercept_config_set(text, &provider),
            // Forward invalid UTF-8 unchanged so the core answers with -32700 and keeps running.
            Err(_) => None,
        };
        if let Some(reply) = reply {
            let mut w = out.lock().await;
            let mut line = reply.to_string();
            line.push('\n');
            if let Err(e) = w.write_all(line.as_bytes()).await {
                io_err = Some(e);
                break;
            }
            if let Err(e) = w.flush().await {
                io_err = Some(e);
                break;
            }
        } else if to_core.write_all(&raw).await.is_err() || to_core.write_all(b"\n").await.is_err()
        {
            break;
        }
        raw.clear();
    }
    // Let the core wind down (it cancels running turns) and drain output.
    let _ = to_core.shutdown().await;
    drop(to_core);
    let _ = core.await;
    let _ = out_task.await;
    io_err.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intercepts_only_provider_config_set() {
        let p = new_shared();
        let good = r#"{"jsonrpc":"2.0","id":3,"method":"config.set","params":{"key":"provider","value":{"id":"openai","style":"openai","baseUrl":"http://x/v1","model":"m","apiKey":"secret"}}}"#;
        let reply = intercept_config_set(good, &p).unwrap();
        assert_eq!(reply["id"], 3);
        assert!(reply.get("error").is_none());
        let cfg = p.read().unwrap().clone().unwrap();
        assert_eq!(cfg.model, "m");
        assert!(!format!("{cfg:?}").contains("secret"));

        let other = r#"{"jsonrpc":"2.0","id":4,"method":"config.set","params":{"key":"theme","value":"dark"}}"#;
        assert!(intercept_config_set(other, &p).is_none());
        assert!(intercept_config_set(
            r#"{"jsonrpc":"2.0","id":5,"method":"turn.send","params":{}}"#,
            &p
        )
        .is_none());
        assert!(intercept_config_set("not json", &p).is_none());

        let bad = r#"{"jsonrpc":"2.0","id":6,"method":"config.set","params":{"key":"provider","value":{"id":"x"}}}"#;
        let r = intercept_config_set(bad, &p).unwrap();
        assert_eq!(r["error"]["code"], error_code::INVALID_PARAMS);
    }

    /// The proxy must carry `capability.invoke` up to the client and the
    /// client's response back down to the core.
    #[tokio::test]
    async fn proxy_relays_capability_invoke_and_response() {
        use pipishrimp_core::mock::{MemoryStore, MockLlm, MockStep, MockTools};
        use pipishrimp_core::PolicyGate;
        let deps = RuntimeDeps {
            llm: Arc::new(MockLlm::new(vec![
                MockStep::tool("c1", "browser_get_page", "{}"),
                MockStep::text("done"),
            ])),
            tools: Arc::new(ClientCapabilityToolExecutor::new(
                Arc::new(MockTools::new()),
            )),
            store: Arc::new(MemoryStore::new()),
            permissions: Arc::new(PolicyGate),
        };
        let (client_io, server_io) = duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server_io);
        tokio::spawn(serve_with_deps(sr, sw, deps, new_shared()));
        let (cr, mut cw) = tokio::io::split(client_io);
        let mut lines = BufReader::new(cr).lines();
        async fn send(w: &mut (impl AsyncWriteExt + Unpin), v: Value) {
            w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        }
        async fn next(
            l: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        ) -> Value {
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), l.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        }
        send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"client":"desktop","capabilities":["browser"]}})).await;
        let init = next(&mut lines).await;
        assert!(init["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "browser_get_page"));
        send(
            &mut cw,
            json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{}}),
        )
        .await;
        let sid = next(&mut lines).await["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        send(&mut cw, json!({"jsonrpc":"2.0","id":3,"method":"turn.send","params":{"sessionId":sid,"text":"go","permissionMode":"allow-all"}})).await;
        let mut result_content = None;
        loop {
            let m = next(&mut lines).await;
            if m["method"] == "capability.invoke" {
                assert_eq!(m["params"]["tool"], "browser_get_page");
                send(&mut cw, json!({"jsonrpc":"2.0","id":m["id"],"result":{"content":"PAGE","isError":false}})).await;
            } else if m["method"] == "event" && m["params"]["type"] == "tool_result" {
                result_content = Some(m["params"]["content"].clone());
            } else if m["method"] == "event" && m["params"]["type"] == "turn_complete" {
                break;
            }
        }
        assert_eq!(result_content, Some(json!("PAGE")));
    }

    /// `models.list` reaches the core through the proxy, which answers from the provider it holds;
    /// `initialize` reports the supported schema.
    #[tokio::test]
    async fn proxy_serves_models_list_and_reports_schema() {
        use pipishrimp_core::mock::{MemoryStore, MockLlm, MockTools};
        use pipishrimp_core::PolicyGate;
        let deps = RuntimeDeps {
            llm: Arc::new(MockLlm::new(vec![])),
            tools: Arc::new(MockTools::new()),
            store: Arc::new(MemoryStore::new()),
            permissions: Arc::new(PolicyGate),
        };
        let (client_io, server_io) = duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server_io);
        tokio::spawn(serve_with_deps(sr, sw, deps, new_shared()));
        let (cr, mut cw) = tokio::io::split(client_io);
        let mut lines = BufReader::new(cr).lines();
        for v in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"minProtocolVersion":1,"client":"desktop"}}),
            json!({"jsonrpc":"2.0","id":2,"method":"models.list","params":{}}),
        ] {
            cw.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        }
        let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(init["result"]["schemaVersion"].as_u64().unwrap() >= 1);
        assert_eq!(init["result"]["maxProtocolVersion"], 1);
        let r: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r["error"]["code"], error_code::PROVIDER_NOT_CONFIGURED);
    }

    /// A line that is not valid UTF-8 must be forwarded to the core (which answers -32700)
    /// without ending the proxy or later requests.
    #[tokio::test]
    async fn proxy_survives_invalid_utf8_line() {
        use pipishrimp_core::mock::{MemoryStore, MockLlm, MockTools};
        use pipishrimp_core::PolicyGate;
        let deps = RuntimeDeps {
            llm: Arc::new(MockLlm::new(vec![])),
            tools: Arc::new(MockTools::new()),
            store: Arc::new(MemoryStore::new()),
            permissions: Arc::new(PolicyGate),
        };
        let (client_io, server_io) = duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server_io);
        tokio::spawn(serve_with_deps(sr, sw, deps, new_shared()));
        let (cr, mut cw) = tokio::io::split(client_io);
        let mut lines = BufReader::new(cr).lines();
        async fn next(
            l: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        ) -> Value {
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), l.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        }
        cw.write_all(
            format!(
                "{}\n",
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"client":"desktop"}})
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let init = next(&mut lines).await;
        assert_eq!(init["id"], 1);
        assert!(init.get("error").is_none());

        cw.write_all(b"{\"x\":\"\xff\"}\n").await.unwrap();
        let err = next(&mut lines).await;
        assert_eq!(err["error"]["code"], error_code::PARSE_ERROR);

        cw.write_all(
            format!(
                "{}\n",
                json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{}})
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let created = next(&mut lines).await;
        assert_eq!(created["id"], 2);
        assert!(created["result"]["sessionId"].as_str().is_some());
    }

    struct FailAfter {
        data: Vec<u8>,
        pos: usize,
        err: Option<std::io::Error>,
    }

    impl AsyncRead for FailAfter {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.pos < self.data.len() {
                let remaining = &self.data[self.pos..];
                let n = remaining.len().min(buf.remaining());
                buf.put_slice(&remaining[..n]);
                self.pos += n;
                std::task::Poll::Ready(Ok(()))
            } else {
                let err = self
                    .err
                    .take()
                    .unwrap_or_else(|| std::io::Error::other("read failed"));
                std::task::Poll::Ready(Err(err))
            }
        }
    }

    struct FailWrite;

    impl AsyncWrite for FailWrite {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "write boom",
            )))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn serve_returns_reader_error_after_initialize() {
        use pipishrimp_core::mock::{MemoryStore, MockLlm, MockTools};
        use pipishrimp_core::PolicyGate;
        let deps = RuntimeDeps {
            llm: Arc::new(MockLlm::new(vec![])),
            tools: Arc::new(MockTools::new()),
            store: Arc::new(MemoryStore::new()),
            permissions: Arc::new(PolicyGate),
        };
        let init_line = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"client":"desktop"}})
        );
        let reader = FailAfter {
            data: init_line.into_bytes(),
            pos: 0,
            err: Some(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "stdin boom",
            )),
        };
        let (client_io, server_io) = duplex(1 << 16);
        let err = serve_with_deps(reader, server_io, deps, new_shared())
            .await
            .expect_err("read error must be returned");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(err.to_string().contains("stdin boom"), "{err}");
        let mut lines = BufReader::new(client_io).lines();
        let reply: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(reply["id"], 1);
    }

    #[tokio::test]
    async fn serve_returns_writer_error_on_config_set_reply() {
        use pipishrimp_core::mock::{MemoryStore, MockLlm, MockTools};
        use pipishrimp_core::PolicyGate;
        let deps = RuntimeDeps {
            llm: Arc::new(MockLlm::new(vec![])),
            tools: Arc::new(MockTools::new()),
            store: Arc::new(MemoryStore::new()),
            permissions: Arc::new(PolicyGate),
        };
        let line = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"config.set","params":{"key":"provider","value":{"id":"openai","style":"openai","baseUrl":"http://x/v1","model":"m","apiKey":"secret"}}})
        );
        let reader = std::io::Cursor::new(line.into_bytes());
        let err = serve_with_deps(reader, FailWrite, deps, new_shared())
            .await
            .expect_err("config.set write error must be returned");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(err.to_string().contains("write boom"), "{err}");
    }
}
