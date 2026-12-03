//! Drives the real `pipishrimp` binary against a wiremock model server:
//! human-readable `run` output and silent engine startup.

use std::process::Stdio;

use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sse(lines: &[&str]) -> ResponseTemplate {
    let body: String = lines.iter().map(|l| format!("{l}\n\n")).collect();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn tool_turn() -> ResponseTemplate {
    sse(&[
        r#"data: {"id":"1","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"Creating the file."}}]}"#,
        r#"data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"execute_command","arguments":"{\"command\":\"echo hi > out.txt\"}"}}]}}]}"#,
        r#"data: {"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1200,"completion_tokens":5}}"#,
        "data: [DONE]",
    ])
}

fn final_turn() -> ResponseTemplate {
    sse(&[
        r#"data: {"id":"2","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"All done."}}]}"#,
        r#"data: {"id":"2","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":3}}"#,
        "data: [DONE]",
    ])
}

async fn run_bin(extra: &[&str], envs: &[(&str, &str)]) -> (i32, String, String) {
    let (c, o, e, _) = run_bin_ctx(extra, envs, None).await;
    (c, o, e)
}

/// Like `run_bin`, optionally with an AGENTS.md in the work dir; also returns
/// the request bodies the fake provider received.
async fn run_bin_ctx(
    extra: &[&str],
    envs: &[(&str, &str)],
    agents_md: Option<&str>,
) -> (i32, String, String, Vec<String>) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(tool_turn())
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(final_turn())
        .mount(&server)
        .await;
    let cfg = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        cfg.path().join("config.toml"),
        format!(
            "provider = \"openai\"\nbase_url = \"{}/v1\"\nmodel = \"fake-model\"\n",
            server.uri()
        ),
    )
    .unwrap();
    if let Some(t) = agents_md {
        std::fs::write(work.path().join("AGENTS.md"), t).unwrap();
    }
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pipishrimp"));
    cmd.arg("run")
        .arg("make a file")
        .args(extra)
        .current_dir(work.path())
        // No real ~/.config/pipishrimp/AGENTS.md leaks into the tests.
        .env("HOME", data.path())
        .env_remove("PIPISHRIMP_NO_CONTEXT_FILES")
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .env_remove("PIPISHRIMP_VERBOSE")
        .env_remove("PIPISHRIMP_QUIET")
        .stdin(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let o = cmd.output().await.unwrap();
    let bodies = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    (
        o.status.code().unwrap(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
        bodies,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn context_file_is_announced_and_injected() {
    let (code, _, err, bodies) = run_bin_ctx(&[], &[], Some("Always say moo.")).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        err.lines()
            .next()
            .unwrap()
            .starts_with("context: ./AGENTS.md (15 B)"),
        "{err}"
    );
    assert!(!bodies.is_empty());
    for b in &bodies {
        assert!(
            b.contains("<project-context path=") && b.contains("Always say moo."),
            "{b}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn context_files_can_be_disabled_by_flag_and_env() {
    for (extra, envs) in [
        (vec!["--no-context-files"], vec![]),
        (vec![], vec![("PIPISHRIMP_NO_CONTEXT_FILES", "1")]),
    ] {
        let (code, _, err, bodies) = run_bin_ctx(&extra, &envs, Some("Always say moo.")).await;
        assert_eq!(code, 0, "{err}");
        assert!(!err.contains("context:"), "{err}");
        assert!(!bodies.is_empty());
        assert!(bodies
            .iter()
            .all(|b| !b.contains("moo") && !b.contains("project-context")));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_output_is_clean_and_engine_is_quiet() {
    let (code, out, err) = run_bin(&[], &[]).await;
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(
        out, "Creating the file.\nAll done.\n",
        "stdout carries only assistant text"
    );
    assert!(
        !err.contains("Database") && !err.contains("migration"),
        "engine chatter leaked: {err}"
    );
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(
        lines[0], "  \u{2713} execute_command echo hi > out.txt",
        "{err}"
    );
    assert!(
        lines[1].starts_with("\u{2713} complete \u{b7} 1,220 in / 8 out tokens \u{b7} "),
        "{err}"
    );
    assert_eq!(lines.len(), 2, "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quiet_prints_nothing_on_stderr() {
    let (code, out, err) = run_bin(&["--quiet"], &[]).await;
    assert_eq!(code, 0);
    assert!(out.contains("All done."));
    assert!(err.is_empty(), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verbose_env_restores_engine_messages() {
    let (code, _, err) = run_bin(&[], &[("PIPISHRIMP_VERBOSE", "1")]).await;
    assert_eq!(code, 0);
    assert!(err.contains("Database"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn json_mode_keeps_stdout_pure_and_stderr_empty() {
    let (code, out, err) = run_bin(&["--json"], &[]).await;
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err}");
    for l in out.lines() {
        let v: serde_json::Value = serde_json::from_str(l).unwrap();
        assert!(v["type"].is_string() && v["seq"].is_number());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retired_model_error_gets_a_hint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404).set_body_string(
            r#"{"error":{"message":"The model `fake-model` does not exist or was retired"}}"#,
        ))
        .mount(&server)
        .await;
    let cfg = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(
        cfg.path().join("config.toml"),
        format!(
            "provider = \"openai\"\nbase_url = \"{}/v1\"\nmodel = \"fake-model\"\n",
            server.uri()
        ),
    )
    .unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(["run", "hi"])
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains(
            "hint: your configured model \"fake-model\" is unavailable. Run `pipishrimp models`"
        ),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_orchestrate_flag_is_accepted_end_to_end() {
    let (code, out, err, _) = run_bin_ctx(
        &["--orchestrate", "--worker-model", "cheap-fake"],
        &[],
        None,
    )
    .await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("All done."), "{out}");
    assert!(err.contains("complete"), "{err}");
    // --worker-model needs --orchestrate
    let (code, _, err) = run_bin(&["--worker-model", "x"], &[]).await;
    assert_eq!(code, 2, "{err}");
}

#[tokio::test]
async fn demo_command_is_hidden_and_config_set_orchestrator_roundtrips() {
    let cfg = tempfile::tempdir().unwrap();
    std::fs::write(
        cfg.path().join("config.toml"),
        "provider = \"openai\"\nmodel = \"m\"\n",
    )
    .unwrap();
    let bin = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_pipishrimp"));
        c.args(args)
            .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
            .env("OPENAI_API_KEY", "sk-fake")
            .stdin(Stdio::null());
        c
    };
    let help = bin(&["--help"]).output().await.unwrap();
    assert!(!String::from_utf8_lossy(&help.stdout).contains("__demo-orchestrator"));
    let o = bin(&["config", "set", "worker-model", "explore", "cheap-1"])
        .output()
        .await
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let o = bin(&["config", "set", "orchestrator", "on"])
        .output()
        .await
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let show = bin(&["config", "show"]).output().await.unwrap();
    let t = String::from_utf8_lossy(&show.stdout).into_owned();
    assert!(
        t.contains("orchestrator: on") && t.contains("explore=cheap-1"),
        "{t}"
    );
    // the saved file keeps the provider and stays a plain TOML table
    let file = std::fs::read_to_string(cfg.path().join("config.toml")).unwrap();
    assert!(
        file.contains("provider = \"openai\"") && file.contains("[orchestrator]"),
        "{file}"
    );
    assert!(!file.to_lowercase().contains("sk-fake"));
}
