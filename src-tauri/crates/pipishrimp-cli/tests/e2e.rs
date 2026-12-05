//! End to end: `pipishrimp run` logic against the real engine-backed core
//! (in-process launcher, real tools, real SQLite) and a fake model server that
//! speaks Anthropic-style / OpenAI-style SSE, with a tool-call round trip.

use pipishrimp_cli::client::Client;
use pipishrimp_cli::headless::{run_headless, RunOptions};
use pipishrimp_cli::launcher::{CoreLauncher, InProcessCoreLauncher};
use pipishrimp_cli::onboarding::providers;
use pipishrimp_cli::onboarding::resolve::Resolved;
use pipishrimp_protocol::PermissionMode;
use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sse(lines: &[String]) -> ResponseTemplate {
    let mut body = String::new();
    for l in lines {
        body.push_str(l);
        body.push_str("\n\n");
    }
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

const CMD: &str = "echo e2e-ok > out.txt && cat out.txt";

fn anthropic_tool_turn() -> ResponseTemplate {
    let args = serde_json::to_string(&serde_json::json!({ "command": CMD })).unwrap();
    let partial = serde_json::to_string(&args).unwrap();
    sse(&[
        r#"data: {"type":"message_start","message":{"id":"m","model":"fake","usage":{"input_tokens":9,"output_tokens":0}}}"#.into(),
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"execute_command","input":{}}}"#.into(),
        format!(r#"data: {{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":{partial}}}}}"#),
        r#"data: {"type":"content_block_stop","index":0}"#.into(),
        r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#.into(),
        r#"data: {"type":"message_stop"}"#.into(),
    ])
}

fn anthropic_final_turn() -> ResponseTemplate {
    sse(&[
        r#"data: {"type":"message_start","message":{"id":"m2","model":"fake","usage":{"input_tokens":20,"output_tokens":0}}}"#.into(),
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#.into(),
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"all "}}"#.into(),
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}"#.into(),
        r#"data: {"type":"content_block_stop","index":0}"#.into(),
        r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}"#.into(),
        r#"data: {"type":"message_stop"}"#.into(),
    ])
}

fn openai_tool_turn() -> ResponseTemplate {
    let args = serde_json::to_string(&serde_json::json!({ "command": CMD })).unwrap();
    let partial = serde_json::to_string(&args).unwrap();
    sse(&[
        r#"data: {"id":"1","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"execute_command","arguments":""}}]}}]}"#.into(),
        format!(r#"data: {{"id":"1","choices":[{{"index":0,"delta":{{"tool_calls":[{{"index":0,"function":{{"arguments":{partial}}}}}]}}}}]}}"#),
        r#"data: {"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":9,"completion_tokens":5}}"#.into(),
        "data: [DONE]".into(),
    ])
}

fn openai_final_turn() -> ResponseTemplate {
    sse(&[
        r#"data: {"id":"2","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"all "}}]}"#.into(),
        r#"data: {"id":"2","choices":[{"index":0,"delta":{"content":"done"}}]}"#.into(),
        r#"data: {"id":"2","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":3}}"#.into(),
        "data: [DONE]".into(),
    ])
}

struct RunResult {
    code: i32,
    events: Vec<Value>,
    stderr: String,
}

async fn run(
    provider_id: &str,
    base_url: String,
    accept: Vec<String>,
    mode: PermissionMode,
) -> RunResult {
    let transport = InProcessCoreLauncher.launch().unwrap();
    let (client, events) = Client::connect(transport);
    let resolved = Resolved {
        provider: providers::find(provider_id).unwrap(),
        base_url,
        model: "fake-model".into(),
        api_key: "test-key".into(),
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_headless(
        client,
        events,
        RunOptions {
            json: true,
            accept,
            resolved: Some(resolved),
            ..RunOptions::new("make a file", mode)
        },
        &mut out,
        &mut err,
    )
    .await;
    let events = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    RunResult {
        code,
        events,
        stderr: String::from_utf8(err).unwrap(),
    }
}

fn types(events: &[Value]) -> Vec<&str> {
    events.iter().map(|e| e["type"].as_str().unwrap()).collect()
}

fn text(events: &[Value]) -> String {
    events
        .iter()
        .filter(|e| e["type"] == "text_delta")
        .map(|e| e["content"].as_str().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_with_tool_round_trip_both_endpoint_styles() {
    let data = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::env::set_var("PIPI_SHRIMP_DATA_DIR", data.path());
    // The tool executor binds to the process cwd when a session has no project folder.
    std::env::set_current_dir(work.path()).unwrap();

    // ---- Anthropic style, with an acceptance gate.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(anthropic_tool_turn())
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(anthropic_final_turn())
        .mount(&server)
        .await;
    let r = run(
        "anthropic",
        format!("{}/v1", server.uri()),
        vec!["test -f out.txt".into()],
        PermissionMode::AllowAll,
    )
    .await;
    assert_eq!(
        r.code,
        0,
        "stderr: {}\nevents: {:?}",
        r.stderr,
        types(&r.events)
    );
    let t = types(&r.events);
    assert!(t.contains(&"tool_call"), "{t:?}");
    let result = r
        .events
        .iter()
        .find(|e| e["type"] == "tool_result")
        .unwrap();
    let is_err = result
        .get("isError")
        .or_else(|| result.get("is_error"))
        .unwrap();
    assert_eq!(is_err, false, "{result}");
    assert!(
        result["content"].as_str().unwrap().contains("e2e-ok"),
        "{result}"
    );
    assert_eq!(text(&r.events), "all done");
    assert!(t.contains(&"turn_complete"));
    assert_eq!(
        std::fs::read_to_string(work.path().join("out.txt"))
            .unwrap()
            .trim(),
        "e2e-ok"
    );
    let accepted = r
        .events
        .iter()
        .any(|e| e["type"] == "completion_update" && e["state"] == "accepted");
    assert!(accepted, "{t:?}");

    // ---- OpenAI style.
    std::fs::remove_file(work.path().join("out.txt")).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(openai_tool_turn())
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(openai_final_turn())
        .mount(&server)
        .await;
    let r = run(
        "openai",
        format!("{}/v1", server.uri()),
        vec![],
        PermissionMode::AllowAll,
    )
    .await;
    assert_eq!(
        r.code,
        0,
        "stderr: {}\nevents: {:?}",
        r.stderr,
        types(&r.events)
    );
    let result = r
        .events
        .iter()
        .find(|e| e["type"] == "tool_result")
        .unwrap();
    assert!(
        result["content"].as_str().unwrap().contains("e2e-ok"),
        "{result}"
    );
    assert_eq!(text(&r.events), "all done");
    assert!(work.path().join("out.txt").exists());

    // ---- Deny mode: the high-risk command is not executed and the model gets the refusal.
    std::fs::remove_file(work.path().join("out.txt")).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(openai_tool_turn())
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(openai_final_turn())
        .mount(&server)
        .await;
    let r = run(
        "openai",
        format!("{}/v1", server.uri()),
        vec![],
        PermissionMode::Deny,
    )
    .await;
    assert_eq!(r.code, 0, "stderr: {}", r.stderr);
    assert!(
        !work.path().join("out.txt").exists(),
        "denied command must not run"
    );

    // ---- Provider failure maps to a non-zero exit.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(401).set_body_string("{\"error\":{\"message\":\"bad key\"}}"),
        )
        .mount(&server)
        .await;
    let r = run(
        "openai",
        format!("{}/v1", server.uri()),
        vec![],
        PermissionMode::AllowAll,
    )
    .await;
    assert_eq!(r.code, 1);
    assert!(
        r.events.iter().any(|e| e["type"] == "error"),
        "{:?}",
        types(&r.events)
    );
}
