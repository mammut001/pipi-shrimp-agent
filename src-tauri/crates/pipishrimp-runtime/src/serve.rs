//! NDJSON protocol server wired to the real engine-backed runtime.
//!
//! `config.set {key:"provider", value:{id,style,baseUrl,model,apiKey}}` is
//! intercepted here (the key never reaches the core or any log) and stored in
//! the [`SharedProvider`] the LLM client reads. Every other line is forwarded
//! untouched to `pipishrimp_core::serve` over an in-memory pipe, and its
//! output is merged with our own replies onto the real writer.

use crate::provider::{new_shared, ProviderConfig, SharedProvider};
use crate::{EngineLlmClient, EngineToolExecutor, SqliteSessionStore};
use pipishrimp_core::{serve, InteractiveGate, RuntimeDeps};
use pipishrimp_protocol::{error_code, method};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{
    duplex, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::Mutex;

/// Build the production dependencies. The provider cell starts empty.
pub fn engine_deps(provider: SharedProvider) -> anyhow::Result<(RuntimeDeps, Arc<InteractiveGate>)> {
    let gate = Arc::new(InteractiveGate::new());
    let deps = RuntimeDeps {
        llm: Arc::new(EngineLlmClient::new(provider)),
        tools: Arc::new(EngineToolExecutor::new()),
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
    let reply = match serde_json::from_value::<ProviderConfig>(params.get("value").cloned().unwrap_or(Value::Null)) {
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

/// Serve one client connection with the real engine-backed core.
pub async fn serve_engine<R, W>(reader: R, writer: W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let provider = new_shared();
    let (deps, _gate) = engine_deps(provider.clone())
        .map_err(|e| std::io::Error::other(format!("{e:#}")))?;
    serve_with_deps(reader, writer, deps, provider).await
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
    // core <-> proxy pipe
    let (proxy_end, core_end) = duplex(1 << 16);
    let (core_r, core_w) = tokio::io::split(core_end);
    let core = tokio::spawn(serve(core_r, core_w, deps));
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

    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = intercept_config_set(&line, &provider) {
            let mut w = out.lock().await;
            w.write_all(reply.to_string().as_bytes()).await?;
            w.write_all(b"\n").await?;
            w.flush().await?;
            continue;
        }
        if to_core.write_all(line.as_bytes()).await.is_err()
            || to_core.write_all(b"\n").await.is_err()
        {
            break;
        }
    }
    // EOF: let the core wind down (it cancels running turns) and drain output.
    let _ = to_core.shutdown().await;
    drop(to_core);
    let _ = core.await;
    let _ = out_task.await;
    Ok(())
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
        assert!(intercept_config_set(r#"{"jsonrpc":"2.0","id":5,"method":"turn.send","params":{}}"#, &p).is_none());
        assert!(intercept_config_set("not json", &p).is_none());

        let bad = r#"{"jsonrpc":"2.0","id":6,"method":"config.set","params":{"key":"provider","value":{"id":"x"}}}"#;
        let r = intercept_config_set(bad, &p).unwrap();
        assert_eq!(r["error"]["code"], error_code::INVALID_PARAMS);
    }
}
