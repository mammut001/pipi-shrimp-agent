//! Tiny in-test core: answers requests and streams a canned event script.

use std::sync::Arc;

use pipishrimp_protocol::{Event, EventEnvelope};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, WriteHalf};
use tokio::sync::{Mutex, Notify};

use crate::client::DuplexTransport;

pub type Received = Arc<std::sync::Mutex<Vec<(String, Value)>>>;

/// Spawns a mock core. Events in `script` are streamed after `turn.send`;
/// a `PermissionRequest` pauses the stream until `permission.respond`.
pub fn spawn(script: Vec<Event>) -> (DuplexTransport, Received) {
    spawn_sessions(script.into_iter().map(|e| (None, e)).collect())
}

/// Like [`spawn`], but the core goes away after the script, like one that crashed.
pub fn spawn_closing(script: Vec<Event>) -> (DuplexTransport, Received) {
    spawn_with(script.into_iter().map(|e| (None, e)).collect(), true)
}

/// Like [`spawn`], but an event may carry its own session id (a worker's events).
pub fn spawn_sessions(script: Vec<(Option<String>, Event)>) -> (DuplexTransport, Received) {
    spawn_with(script, false)
}

fn spawn_with(
    script: Vec<(Option<String>, Event)>,
    close_at_end: bool,
) -> (DuplexTransport, Received) {
    let (client_end, server_end) = DuplexTransport::pair();
    let received: Received = Arc::default();
    let rec = received.clone();
    tokio::spawn(async move {
        let (r, w) = tokio::io::split(server_end);
        let w = Arc::new(Mutex::new(w));
        let perm = Arc::new(Notify::new());
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(req) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let id = req["id"].clone();
            let m = req["method"].as_str().unwrap_or("").to_string();
            let params = req["params"].clone();
            rec.lock().unwrap().push((m.clone(), params.clone()));
            let result = match m.as_str() {
                "initialize" => json!({"protocolVersion":1,"coreVersion":"mock","tools":["bash"]}),
                "session.create" => json!({"sessionId":"s1"}),
                "session.resume" => json!({"sessionId": params["sessionId"]}),
                "session.list" => json!({"sessions":[
                    {"sessionId":"s1","title":"First"},{"sessionId":"s2"}]}),
                "turn.send" => json!({"turnId":"t1"}),
                "turn.cancel" | "config.set" => json!({}),
                "agent.list" => json!({"agents": []}),
                "agent.cancel" => json!({"cancelled": true}),
                "permission.respond" => {
                    perm.notify_one();
                    json!({})
                }
                _ => {
                    let e = json!({"jsonrpc":"2.0","id":id,
                        "error":{"code":-32601,"message":"method not found"}});
                    write_line(&w, &e).await;
                    continue;
                }
            };
            write_line(&w, &json!({"jsonrpc":"2.0","id":id,"result":result})).await;
            if m == "turn.send" {
                let (w, perm, script) = (w.clone(), perm.clone(), script.clone());
                let sid = params["sessionId"].as_str().unwrap_or("s1").to_string();
                tokio::spawn(async move {
                    for (i, (own_sid, ev)) in script.into_iter().enumerate() {
                        let pause = matches!(ev, Event::PermissionRequest { .. });
                        let env = EventEnvelope {
                            session_id: own_sid.unwrap_or_else(|| sid.clone()),
                            turn_id: Some("t1".into()),
                            seq: i as u64 + 1,
                            event: ev,
                        };
                        let n = json!({"jsonrpc":"2.0","method":"event",
                            "params": serde_json::to_value(env).unwrap()});
                        write_line(&w, &n).await;
                        if pause {
                            perm.notified().await;
                        }
                    }
                    if close_at_end {
                        let _ = w.lock().await.shutdown().await;
                    }
                });
            }
        }
    });
    (client_end, received)
}

async fn write_line(w: &Arc<Mutex<WriteHalf<tokio::io::DuplexStream>>>, v: &Value) {
    let mut s = serde_json::to_string(v).unwrap();
    s.push('\n');
    let mut w = w.lock().await;
    let _ = w.write_all(s.as_bytes()).await;
    let _ = w.flush().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{turn_params, Client};
    use pipishrimp_protocol::{ClientKind, PermissionDecision, SessionCreateParams};

    #[tokio::test]
    async fn client_roundtrip_and_events() {
        let (t, rec) = spawn(vec![
            Event::TextDelta {
                content: "hi".into(),
            },
            Event::TurnComplete { token_usage: None },
        ]);
        let (client, mut events) = Client::connect(Box::new(t));
        let init = client.initialize(ClientKind::Tui, vec![]).await.unwrap();
        assert_eq!(init.core_version, "mock");
        let s = client
            .session_create(SessionCreateParams::default())
            .await
            .unwrap();
        assert_eq!(s.session_id, "s1");
        assert_eq!(client.session_list().await.unwrap().len(), 2);
        client
            .turn_send(turn_params("s1", "yo", None, vec![]))
            .await
            .unwrap();
        let e1 = events.recv().await.unwrap();
        assert!(matches!(e1.event, Event::TextDelta { .. }));
        assert_eq!(e1.seq, 1);
        assert!(matches!(
            events.recv().await.unwrap().event,
            Event::TurnComplete { .. }
        ));
        client.turn_cancel("s1", None).await.unwrap();
        client
            .permission_respond("p", PermissionDecision::Deny)
            .await
            .unwrap();
        let methods: Vec<String> = rec.lock().unwrap().iter().map(|(m, _)| m.clone()).collect();
        assert!(methods.contains(&"turn.cancel".to_string()));
        let err = client.call("nope", json!({})).await.unwrap_err();
        assert!(matches!(err, crate::client::ClientError::Rpc(_)));
    }

    #[tokio::test]
    async fn closed_connection_fails_pending() {
        let (t, server) = DuplexTransport::pair();
        let (client, mut events) = Client::connect(Box::new(t));
        drop(server);
        assert!(client.call("x", json!({})).await.is_err());
        assert!(events.recv().await.is_none());
    }

    #[tokio::test]
    async fn agent_helpers_roundtrip() {
        let (t, rec) = spawn(vec![]);
        let (client, _events) = Client::connect(Box::new(t));
        assert!(client.agent_list("s1").await.unwrap().is_empty());
        assert!(client.agent_cancel("a1").await.unwrap());
        let cfg = pipishrimp_protocol::OrchestratorConfig {
            enabled: true,
            ..Default::default()
        };
        client.config_set_orchestrator(&cfg).await.unwrap();
        let got = rec.lock().unwrap().clone();
        assert!(got.contains(&("agent.list".to_string(), json!({"sessionId":"s1"}))));
        assert!(got.contains(&("agent.cancel".to_string(), json!({"agentId":"a1"}))));
        let set = got.iter().find(|(m, _)| m == "config.set").unwrap();
        assert_eq!(set.1["key"], "orchestrator");
        assert_eq!(set.1["value"]["enabled"], true);
        assert_eq!(set.1["value"]["maxConcurrent"], 4);
    }

    #[test]
    fn turn_override_is_set_only_when_asked() {
        let p = crate::client::turn_params("s", "t", None, vec![]);
        assert!(crate::client::with_orchestrator(p.clone(), None)
            .overrides
            .orchestrator
            .is_none());
        let cfg = pipishrimp_protocol::OrchestratorConfig {
            enabled: true,
            ..Default::default()
        };
        let q = crate::client::with_orchestrator(p, Some(cfg.clone()));
        assert_eq!(q.overrides.orchestrator, Some(cfg));
        let v = serde_json::to_value(&q).unwrap();
        assert_eq!(v["orchestrator"]["enabled"], true);
    }
}
