//! `pipishrimp __demo-orchestrator` (hidden): the real TUI against an in-process, scripted fake core.
//! It needs no model, key or network, so the orchestrator UI can be seen (and screenshotted)
//! as is. Settings go to a throw-away config dir and the key store is in memory.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use pipishrimp_protocol::{
    AgentActivityKind as K, AgentRole, AgentStatus, Event, EventEnvelope, TokenUsage, ToolCall,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, WriteHalf};
use tokio::sync::Mutex;

use crate::client::{DuplexTransport, Transport};
use crate::launcher::CoreLauncher;
use crate::onboarding::secrets::{account_for, MemorySecretStore, SecretStore};

type Out = Arc<Mutex<WriteHalf<DuplexStream>>>;
type Running = Arc<StdMutex<HashMap<String, Instant>>>;

struct Ctx {
    out: Out,
    seq: Arc<AtomicU64>,
    running: Running,
    orch_session: String,
    speed: f64,
}

pub struct DemoLauncher {
    /// Delay multiplier (1.0 = real time).
    pub speed: f64,
}

impl CoreLauncher for DemoLauncher {
    fn launch(&self) -> anyhow::Result<Box<dyn Transport>> {
        let (client_end, server_end) = DuplexTransport::pair();
        tokio::spawn(serve(server_end, self.speed));
        Ok(Box::new(client_end))
    }
}

/// Throw-away config dir with a provider entry so the TUI goes straight to the chat.
/// Call before the runtime starts any thread (it sets an environment variable).
pub fn prepare_env() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pipishrimp-demo-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(
        dir.join("config.toml"),
        "provider = \"openai\"\nmodel = \"claude-opus-5-5\"\n",
    );
    std::env::set_var("PIPISHRIMP_CONFIG_DIR", &dir);
    dir
}

pub async fn run_demo() -> anyhow::Result<()> {
    let store = MemorySecretStore::default();
    store.set(&account_for("openai"), "sk-demo-not-a-real-key")?;
    let speed = std::env::var("PIPISHRIMP_DEMO_SPEED")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(1.0);
    let r = crate::tui::run_tui(&DemoLauncher { speed }, Arc::new(store)).await;
    // Remove the throw-away config dir (history, log, settings) again.
    if let Some(d) = std::env::var_os("PIPISHRIMP_CONFIG_DIR").map(PathBuf::from) {
        if d.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("pipishrimp-demo-"))
        {
            let _ = std::fs::remove_dir_all(d);
        }
    }
    r
}

async fn write_line(out: &Out, v: &Value) {
    let mut s = serde_json::to_string(v).unwrap_or_default();
    s.push('\n');
    let mut w = out.lock().await;
    let _ = w.write_all(s.as_bytes()).await;
    let _ = w.flush().await;
}

async fn emit(c: &Ctx, session: &str, ev: Event) {
    let env = EventEnvelope {
        session_id: session.to_string(),
        turn_id: Some("t1".into()),
        seq: c.seq.fetch_add(1, Ordering::SeqCst) + 1,
        event: ev,
    };
    write_line(&c.out, &json!({"jsonrpc":"2.0","method":"event","params": serde_json::to_value(env).unwrap_or_default()})).await;
}

async fn pause(c: &Ctx, ms: u64) {
    tokio::time::sleep(Duration::from_millis((ms as f64 * c.speed) as u64)).await;
}

async fn serve(io: DuplexStream, speed: f64) {
    let (r, w) = tokio::io::split(io);
    let ctx = Arc::new(Ctx {
        out: Arc::new(Mutex::new(w)),
        seq: Arc::new(AtomicU64::new(0)),
        running: Arc::default(),
        orch_session: "demo-orchestrator-session".into(),
        speed,
    });
    let runs = Arc::new(AtomicU64::new(0));
    let mut lines = BufReader::new(r).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = req["id"].clone();
        let params = req["params"].clone();
        let result = match req["method"].as_str().unwrap_or("") {
            "initialize" => json!({"protocolVersion":1,"coreVersion":"demo","tools":[]}),
            "session.create" => json!({"sessionId": ctx.orch_session}),
            "agent.list" => json!({"agents": []}),
            "agent.cancel" => {
                let agent = params["agentId"].as_str().unwrap_or("").to_string();
                let started = ctx.running.lock().unwrap().remove(&agent);
                if let Some(t) = started {
                    let c = ctx.clone();
                    tokio::spawn(async move {
                        emit(
                            &c,
                            &c.orch_session.clone(),
                            Event::AgentFinished {
                                agent_id: agent,
                                status: AgentStatus::Cancelled,
                                summary: "cancelled by the user".into(),
                                usage: None,
                                cost_usd: None,
                                elapsed_ms: t.elapsed().as_millis() as u64,
                            },
                        )
                        .await;
                    });
                    json!({"cancelled": true})
                } else {
                    json!({"cancelled": false})
                }
            }
            "turn.send" => {
                let n = runs.fetch_add(1, Ordering::SeqCst);
                let c = ctx.clone();
                tokio::spawn(async move { scenario(c, n * 3).await });
                json!({"turnId":"t1"})
            }
            _ => json!({}),
        };
        write_line(&ctx.out, &json!({"jsonrpc":"2.0","id":id,"result":result})).await;
    }
}

struct Step {
    delay: u64,
    activity: Option<(K, &'static str)>,
    tool: Option<(&'static str, &'static str, &'static str)>,
    text: Option<&'static str>,
}

fn st(delay: u64, kind: K, line: &'static str) -> Step {
    Step {
        delay,
        activity: Some((kind, line)),
        tool: None,
        text: None,
    }
}

fn tool(delay: u64, name: &'static str, args: &'static str, result: &'static str) -> Step {
    Step {
        delay,
        activity: Some((K::Tool, "")),
        tool: Some((name, args, result)),
        text: None,
    }
}

struct Plan {
    role: AgentRole,
    model: &'static str,
    task: &'static str,
    steps: Vec<Step>,
    status: AgentStatus,
    summary: &'static str,
    usage: (u64, u64),
    cost: f64,
}

fn plans() -> Vec<Plan> {
    vec![
        Plan {
            role: AgentRole::Explore,
            model: "claude-haiku-5-5",
            task: "Map the authentication module: list its files, the entry points and who calls login()",
            steps: vec![
                tool(900, "list_directory", r#"{"path":"src/auth"}"#, "mod.rs\nsession.rs\ntoken.rs\nstore.rs"),
                tool(1100, "grep_search", r#"{"pattern":"login("}"#, "src/main.rs:41\nsrc/api/routes.rs:88"),
                Step { delay: 700, activity: Some((K::Text, "the session cache lives in SessionStore")), tool: None, text: Some("The session cache lives in `SessionStore`; tokens are checked in `token.rs`.\n") },
                tool(1200, "read_file", r#"{"path":"src/auth/session.rs"}"#, "pub struct SessionStore { ... }"),
                tool(1100, "read_file", r#"{"path":"src/auth/token.rs"}"#, "pub fn verify(token: &str) -> Result<Claims>"),
                st(900, K::Status, "summarising findings"),
            ],
            status: AgentStatus::Done,
            summary: "Auth lives in src/auth/ (4 files). login() is called from main.rs:41 and api/routes.rs:88; sessions are cached in SessionStore, tokens are verified in token.rs.",
            usage: (18_400, 1_200),
            cost: 0.0071,
        },
        Plan {
            role: AgentRole::Code,
            model: "claude-sonnet-5-5",
            task: "给命令行添加 --version 参数\nPrint the package version and exit 0.",
            steps: vec![
                tool(1300, "read_file", r#"{"path":"src/main.rs"}"#, "fn main() { ... }"),
                st(1200, K::Text, "我来修改 main.rs，加入 --version 的处理逻辑"),
                tool(1800, "edit_file", r#"{"path":"src/main.rs","edits":[{}]}"#, "edited src/main.rs"),
                tool(2400, "execute_command", r#"{"command":"cargo check"}"#, "Finished dev profile"),
                st(1500, K::Status, "verifying the flag prints the version"),
                tool(2200, "execute_command", r#"{"command":"cargo run -- --version"}"#, concat!("pipishrimp ", env!("CARGO_PKG_VERSION"))),
            ],
            status: AgentStatus::Done,
            summary: "已添加 --version 参数 (src/main.rs)。`cargo run -- --version` prints the package version and exits 0.",
            usage: (41_900, 3_050),
            cost: 0.0312,
        },
        Plan {
            role: AgentRole::Review,
            model: "claude-haiku-5-5",
            task: "Run the test suite (cargo test) and report any failing tests",
            steps: vec![
                tool(1000, "execute_command", r#"{"command":"cargo test --workspace"}"#, "running 212 tests\n...\ntest result: FAILED. 210 passed; 2 failed"),
                st(1500, K::Text, "two failures, reading the first one"),
                tool(1400, "read_file", r#"{"path":"src/auth/token.rs"}"#, "#[test] fn expired_token() { ... }"),
                st(1600, K::Status, "writing the report"),
            ],
            status: AgentStatus::Failed,
            summary: "cargo test: 2 failed (auth::tests::expired_token, api::tests::login_rate_limit), 210 passed.",
            usage: (9_700, 640),
            cost: 0.0019,
        },
    ]
}

async fn run_worker(c: Arc<Ctx>, id: String, session: String, plan: Plan) {
    let t0 = Instant::now();
    for (i, s) in plan.steps.iter().enumerate() {
        pause(&c, s.delay).await;
        if !c.running.lock().unwrap().contains_key(&id) {
            return; // cancelled meanwhile
        }
        if let Some((name, args, result)) = s.tool {
            let call_id = format!("{id}-c{i}");
            emit(
                &c,
                &session,
                Event::ToolCall {
                    tool: ToolCall {
                        id: call_id.clone(),
                        name: name.into(),
                        arguments: args.into(),
                        extra_content: None,
                    },
                },
            )
            .await;
            pause(&c, 250).await;
            emit(
                &c,
                &session,
                Event::ToolResult {
                    id: call_id,
                    content: result.into(),
                    is_error: false,
                    images: vec![],
                },
            )
            .await;
            let shown = crate::tui::tools::summarize_tool(name, args);
            emit(
                &c,
                &c.orch_session.clone(),
                Event::AgentActivity {
                    agent_id: id.clone(),
                    kind: K::Tool,
                    summary: shown,
                },
            )
            .await;
            continue;
        }
        if let Some(t) = s.text {
            emit(&c, &session, Event::TextDelta { content: t.into() }).await;
        }
        if let Some((kind, line)) = s.activity {
            emit(
                &c,
                &c.orch_session.clone(),
                Event::AgentActivity {
                    agent_id: id.clone(),
                    kind,
                    summary: line.into(),
                },
            )
            .await;
        }
    }
    pause(&c, 600).await;
    if c.running.lock().unwrap().remove(&id).is_none() {
        return;
    }
    emit(
        &c,
        &session,
        Event::TextDelta {
            content: plan.summary.into(),
        },
    )
    .await;
    emit(
        &c,
        &c.orch_session.clone(),
        Event::AgentFinished {
            agent_id: id,
            status: plan.status,
            summary: plan.summary.into(),
            usage: Some(TokenUsage {
                input_tokens: plan.usage.0,
                output_tokens: plan.usage.1,
                model: Some(plan.model.into()),
                ..Default::default()
            }),
            cost_usd: Some(plan.cost),
            elapsed_ms: t0.elapsed().as_millis() as u64,
        },
    )
    .await;
}

async fn scenario(c: Arc<Ctx>, base: u64) {
    let orch = c.orch_session.clone();
    for chunk in [
        "I'll split this into three independent pieces and run them in parallel:\n\n",
        "- **explore** the auth module (read-only)\n",
        "- **code** the `--version` flag\n",
        "- **review** by running the test suite\n\n",
    ] {
        emit(
            &c,
            &orch,
            Event::TextDelta {
                content: chunk.into(),
            },
        )
        .await;
        pause(&c, 350).await;
    }
    let mut handles = Vec::new();
    for (i, plan) in plans().into_iter().enumerate() {
        let id = format!("a{}", base + i as u64 + 1);
        let session = format!("w-{id}");
        c.running.lock().unwrap().insert(id.clone(), Instant::now());
        emit(
            &c,
            &orch,
            Event::AgentStarted {
                agent_id: id.clone(),
                parent_session_id: orch.clone(),
                agent_session_id: session.clone(),
                role: plan.role,
                model: plan.model.into(),
                task: plan.task.into(),
                profile: None,
            },
        )
        .await;
        handles.push(tokio::spawn(run_worker(c.clone(), id, session, plan)));
        pause(&c, 450).await;
    }
    emit(
        &c,
        &orch,
        Event::TextDelta {
            content: "Workers are running; I will pick up their summaries as they land.\n".into(),
        },
    )
    .await;
    emit(
        &c,
        &orch,
        Event::CostUpdate {
            orchestrator_usd: 0.0121,
            workers_usd: 0.0,
            saved_estimate_usd: None,
        },
    )
    .await;
    // The orchestrator's turn ends here: the user may keep talking while the workers run.
    let first_turn = TokenUsage {
        input_tokens: 3_100,
        output_tokens: 380,
        model: Some("claude-opus-5-5".into()),
        ..Default::default()
    };
    emit(
        &c,
        &orch,
        Event::TurnComplete {
            token_usage: Some(first_turn),
        },
    )
    .await;
    let mut done_cost = 0.0;
    for h in handles {
        let _ = h.await;
        done_cost += 0.01;
        emit(
            &c,
            &orch,
            Event::CostUpdate {
                orchestrator_usd: 0.0121 + done_cost * 0.1,
                workers_usd: done_cost * 0.4,
                saved_estimate_usd: Some(done_cost * 1.3),
            },
        )
        .await;
    }
    for chunk in [
        "\nAll three agents reported back:\n\n",
        "- **explore**: auth lives in `src/auth/`; sessions are cached in `SessionStore`.\n",
        "- **code**: the `--version` flag is in `src/main.rs` and works.\n",
        "- **review**: **2 tests failed** (`expired_token`, `login_rate_limit`).\n\n",
        "Next I would fix the two failing tests.\n",
    ] {
        emit(
            &c,
            &orch,
            Event::TextDelta {
                content: chunk.into(),
            },
        )
        .await;
        pause(&c, 300).await;
    }
    emit(
        &c,
        &orch,
        Event::CostUpdate {
            orchestrator_usd: 0.0421,
            workers_usd: 0.0402,
            saved_estimate_usd: Some(0.3118),
        },
    )
    .await;
    emit(
        &c,
        &orch,
        Event::TurnComplete {
            token_usage: Some(TokenUsage {
                input_tokens: 5_200,
                output_tokens: 610,
                model: Some("claude-opus-5-5".into()),
                ..Default::default()
            }),
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{turn_params, Client};
    use crate::tui::state::ChatState;
    use pipishrimp_protocol::ClientKind;

    #[tokio::test]
    async fn scripted_scenario_drives_the_ui_state() {
        let (client, mut events) = Client::connect(DemoLauncher { speed: 0.01 }.launch().unwrap());
        client.initialize(ClientKind::Tui, vec![]).await.unwrap();
        let sid = client
            .session_create(Default::default())
            .await
            .unwrap()
            .session_id;
        client
            .turn_send(turn_params(&sid, "go", None, vec![]))
            .await
            .unwrap();
        let mut chat = ChatState {
            session_id: Some(sid),
            ..Default::default()
        };
        let mut completes = 0;
        while let Some(env) = tokio::time::timeout(Duration::from_secs(20), events.recv())
            .await
            .unwrap()
        {
            if matches!(env.event, Event::TurnComplete { .. }) {
                completes += 1;
            }
            chat.apply_event(env);
            if completes == 2 {
                break;
            }
        }
        let a = &chat.agents;
        assert_eq!(a.workers.len(), 3);
        let st: Vec<_> = a.workers.iter().map(|w| w.status).collect();
        assert_eq!(
            st,
            [AgentStatus::Done, AgentStatus::Done, AgentStatus::Failed]
        );
        assert!(
            a.workers.iter().all(|w| w.transcript.line_count() > 0),
            "worker transcripts filled"
        );
        assert!(a.cost.unwrap().saved_estimate_usd.unwrap() > 0.0);
        assert_eq!(a.running_count(), 0);
    }

    #[tokio::test]
    async fn cancel_ends_a_running_worker_once() {
        let (client, mut events) = Client::connect(DemoLauncher { speed: 1.0 }.launch().unwrap());
        client.initialize(ClientKind::Tui, vec![]).await.unwrap();
        let sid = client
            .session_create(Default::default())
            .await
            .unwrap()
            .session_id;
        client
            .turn_send(turn_params(&sid, "go", None, vec![]))
            .await
            .unwrap();
        loop {
            let env = tokio::time::timeout(Duration::from_secs(10), events.recv())
                .await
                .unwrap()
                .unwrap();
            if matches!(env.event, Event::AgentStarted { ref agent_id, .. } if agent_id == "a3") {
                break;
            }
        }
        assert!(client.agent_cancel("a1").await.unwrap());
        assert!(
            !client.agent_cancel("a1").await.unwrap(),
            "second cancel finds nothing running"
        );
        loop {
            let env = tokio::time::timeout(Duration::from_secs(10), events.recv())
                .await
                .unwrap()
                .unwrap();
            if let Event::AgentFinished {
                agent_id, status, ..
            } = env.event
            {
                assert_eq!((agent_id.as_str(), status), ("a1", AgentStatus::Cancelled));
                break;
            }
        }
    }
}
