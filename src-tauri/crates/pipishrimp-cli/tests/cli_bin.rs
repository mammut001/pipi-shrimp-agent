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
        lines[0], "  \u{2026} execute_command echo hi > out.txt",
        "a command is announced when it starts: {err}"
    );
    assert_eq!(
        lines[1], "  \u{2713} execute_command echo hi > out.txt",
        "{err}"
    );
    assert!(
        lines[2].starts_with("\u{2713} complete \u{b7} 1,220 in / 8 out tokens \u{b7} "),
        "{err}"
    );
    assert_eq!(lines.len(), 3, "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quiet_prints_nothing_on_stderr() {
    let (code, out, err) = run_bin(&["--quiet"], &[]).await;
    assert_eq!(code, 0);
    // Only the final answer: the narration before the tool call ("Creating the file.") is not on stdout.
    assert_eq!(out, "All done.\n");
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
    let lines: Vec<serde_json::Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let (last, events) = lines.split_last().unwrap();
    for v in events {
        assert!(v["type"].is_string() && v["seq"].is_number(), "{v}");
    }
    // The last line is the run's result record.
    assert_eq!(last["type"], "result", "{last}");
    assert_eq!(last["exitCode"], 0, "{last}");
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
        err.contains("hint: the model \"fake-model\" is unavailable. Run `pipishrimp models`"),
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

/// Killing the CLI mid-command must not leave the command running: tool processes sit in their
/// own process groups, so nothing but the CLI's signal handler can stop them.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn termination_signals_take_running_commands_down_with_the_cli() {
    for (sig, expect) in [
        (libc::SIGTERM, 143),
        (libc::SIGINT, 130),
        (libc::SIGHUP, 129),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(&[
                r#"data: {"id":"1","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"Waiting."}}]}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"execute_command","arguments":"{\"command\":\"echo $$ > pid.txt; exec sleep 600\"}"}}]}}]}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
                "data: [DONE]",
            ]))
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
        let mut child = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
            .args(["run", "wait", "--no-plugins"])
            .current_dir(work.path())
            .env("HOME", data.path())
            .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
            .env("PIPI_SHRIMP_DATA_DIR", data.path())
            .env("OPENAI_API_KEY", "sk-fake")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid_file = work.path().join("pid.txt");
        let mut tool_pid = None;
        for _ in 0..200 {
            if let Some(p) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|t| t.trim().parse::<i32>().ok())
            {
                tool_pid = Some(p);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let tool_pid = tool_pid.expect("the command never started");
        unsafe { libc::kill(child.id().unwrap() as i32, sig) };
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
            .await
            .expect("the CLI ignored the signal")
            .unwrap();
        assert_eq!(status.code(), Some(expect), "signal {sig}");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_ne!(
            unsafe { libc::kill(tool_pid, 0) },
            0,
            "the command outlived the CLI (signal {sig})"
        );
    }
}

/// With `--json`, SIGINT/SIGTERM/SIGHUP kill running tool processes first, print the resume hint
/// on stderr, and end stdout with a single `interrupted` result record.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn termination_signals_emit_interrupted_json_record() {
    for (sig, expect, name) in [
        (libc::SIGTERM, 143, "SIGTERM"),
        (libc::SIGINT, 130, "SIGINT"),
        (libc::SIGHUP, 129, "SIGHUP"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(&[
                r#"data: {"id":"1","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"Waiting."}}]}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"execute_command","arguments":"{\"command\":\"echo $$ > pid.txt; exec sleep 600\"}"}}]}}]}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
                "data: [DONE]",
            ]))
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
        let child = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
            .args(["run", "wait", "--json", "--no-plugins"])
            .current_dir(work.path())
            .env("HOME", data.path())
            .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
            .env("PIPI_SHRIMP_DATA_DIR", data.path())
            .env("OPENAI_API_KEY", "sk-fake")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let child_pid = child.id().unwrap() as i32;
        let pid_file = work.path().join("pid.txt");
        let mut tool_pid = None;
        for _ in 0..200 {
            if let Some(p) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|t| t.trim().parse::<i32>().ok())
            {
                tool_pid = Some(p);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let tool_pid = tool_pid.expect("the command never started");
        unsafe { libc::kill(child_pid, sig) };
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
                .await
                .expect("the CLI ignored the signal")
                .unwrap();
        assert_eq!(output.status.code(), Some(expect), "signal {name}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lines: Vec<serde_json::Value> = stdout
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid JSON line"))
            .collect();
        let results: Vec<_> = lines.iter().filter(|v| v["type"] == "result").collect();
        assert_eq!(results.len(), 1, "stdout={stdout}");
        let last = lines.last().expect("result line");
        assert_eq!(last["type"], "result");
        assert_eq!(last["status"], "interrupted");
        assert_eq!(last["exitCode"], expect);
        assert_eq!(last["isError"], true);
        assert_eq!(last["error"], format!("interrupted ({name})"));
        assert!(last["sessionId"].is_string(), "{last}");
        assert!(
            stderr.contains("resume with:") && stderr.contains(name),
            "stderr={stderr}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_ne!(
            unsafe { libc::kill(tool_pid, 0) },
            0,
            "the command outlived the CLI (signal {name})"
        );
    }
}

/// `run -` reads the task from stdin (the usual convention) instead of sending a literal "-".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_dash_reads_the_prompt_from_stdin() {
    use tokio::io::AsyncWriteExt;
    let server = MockServer::start().await;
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(["run", "-", "--no-plugins", "-q"])
        .current_dir(work.path())
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(b"summarize the zebra report")
        .await
        .unwrap();
    drop(stdin);
    let out = child.wait_with_output().await.unwrap();
    assert_eq!(out.status.code(), Some(0));
    let bodies: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert!(
        bodies[0].contains("summarize the zebra report"),
        "{}",
        bodies[0]
    );
    assert!(!bodies[0].contains("\"content\":\"-\""), "{}", bodies[0]);
}

/// `--max-rounds` caps tool-using rounds, and a run that hits the cap fails with a hint.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn max_rounds_stops_a_run_that_never_finishes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(tool_turn())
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
    let out = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args([
            "run",
            "loop forever",
            "--no-plugins",
            "-q",
            "--max-rounds",
            "3",
        ])
        .current_dir(work.path())
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("exceeded max tool rounds (3)"), "{err}");
    assert!(err.contains("--max-rounds"), "{err}");
    // Three tool rounds, then one request to sum up (whose tool calls are not run).
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

/// Killing `research run` must not leave its agent running: the agent sits in its own process
/// group (so a timeout can kill it whole), which a signal to the parent never reaches.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn research_run_takes_its_agent_down_with_it() {
    let server = MockServer::start().await;
    // The model never answers in time: the agent child stays alive, waiting.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(final_turn().set_delay(std::time::Duration::from_secs(60)))
        .mount(&server)
        .await;
    let cfg = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(
        cfg.path().join("config.toml"),
        format!(
            "provider = \"openai\"\nbase_url = \"{}/v1\"\nmodel = \"fake-model\"\n",
            server.uri()
        ),
    )
    .unwrap();
    let sh = |c: &str| {
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(c)
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success();
        assert!(ok, "{c}");
    };
    sh("git init -q -b main && git config user.email t@t && git config user.name t");
    std::fs::write(repo.path().join("score.txt"), "10").unwrap();
    std::fs::create_dir_all(repo.path().join(".pipishrimp/research")).unwrap();
    std::fs::write(
        repo.path().join(".pipishrimp/research/brief.json"),
        r#"{"goal":"raise it","evalCmd":"echo METRIC: $(cat score.txt)","direction":"max","patience":2,"maxExperiments":3}"#,
    )
    .unwrap();
    sh("git add -A && git commit -q -m init");

    let mut parent = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(["research", "run", "."])
        .current_dir(repo.path())
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let parent_pid = parent.id().unwrap();
    // wait for the agent child to exist
    let mut agent_pid = None;
    for _ in 0..200 {
        let out = std::process::Command::new("pgrep")
            // only the agent (`run ... --quiet`), not the short-lived git children
            .args(["-P", &parent_pid.to_string(), "-f", "--", "--quiet"])
            .output()
            .unwrap();
        if let Some(p) = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .and_then(|p| p.parse::<i32>().ok())
        {
            agent_pid = Some(p);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let agent_pid = agent_pid.expect("the agent never started");
    unsafe { libc::kill(parent_pid as i32, libc::SIGTERM) };
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), parent.wait())
        .await
        .expect("research run ignored SIGTERM")
        .unwrap();
    assert_eq!(status.code(), Some(143));
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_ne!(
        unsafe { libc::kill(agent_pid, 0) },
        0,
        "the agent outlived research run"
    );
}

/// A signal during acceptance verification must not leave the acceptance command (typically a
/// long test suite) running: it sits in its own process group, out of the signal's reach.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn termination_during_acceptance_takes_the_acceptance_command_down() {
    let server = MockServer::start().await;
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args([
            "run",
            "go",
            "--no-plugins",
            "-q",
            "--accept",
            // The first run (the baseline) passes at once; the second (verification) hangs.
            "test -f ran || { touch ran; exit 0; }; echo $$ > accept.pid; exec sleep 600",
        ])
        .current_dir(work.path())
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid_file = work.path().join("accept.pid");
    let mut accept_pid = None;
    for _ in 0..200 {
        if let Some(p) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|t| t.trim().parse::<i32>().ok())
        {
            accept_pid = Some(p);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let accept_pid = accept_pid.expect("the acceptance command never started");
    unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) };
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .expect("the CLI ignored the signal")
        .unwrap();
    assert_eq!(status.code(), Some(143));
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_ne!(
        unsafe { libc::kill(accept_pid, 0) },
        0,
        "the acceptance command outlived the CLI"
    );
}

fn reply_turn(text: &str) -> ResponseTemplate {
    let chunk = format!(
        r#"data: {{"id":"g","model":"fake","choices":[{{"index":0,"delta":{{"role":"assistant","content":{}}}}}]}}"#,
        serde_json::to_string(text).unwrap()
    );
    sse(&[
        &chunk,
        r#"data: {"id":"g","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":10}}"#,
        "data: [DONE]",
    ])
}

async fn run_goal(server: &MockServer, goal: &str) -> (i32, String, String) {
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
    let out = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(["run", "do the thing", "--no-plugins", "--goal", goal])
        .current_dir(work.path())
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `--goal`: an unmet verdict is followed by another turn, a met one ends the run (exit 0) and the
/// reported tokens are the total of all turns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn goal_keeps_going_until_the_agent_reports_it_met() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(reply_turn("half way\nGOAL NOT MET: tests still red"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(reply_turn("fixed\nGOAL MET"))
        .mount(&server)
        .await;
    let (code, _out, err) = run_goal(&server, "tests pass").await;
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("goal not met yet; continuing (turn 2/"),
        "{err}"
    );
    assert!(err.contains("goal met"), "{err}");
    assert!(err.contains("200 in / 20 out tokens"), "{err}");
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2);
    // The second turn carries the goal and what the agent said remained.
    let second = String::from_utf8_lossy(&reqs[1].body);
    assert!(
        second.contains("tests pass") && second.contains("tests still red"),
        "{second}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn goal_blocked_stops_and_fails_with_the_reason() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(reply_turn("GOAL BLOCKED: I need the deploy key"))
        .mount(&server)
        .await;
    let (code, _out, err) = run_goal(&server, "deployed").await;
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("goal blocked: I need the deploy key"), "{err}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn goal_that_never_gets_met_stops_after_the_turn_budget() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(reply_turn("no idea, carry on"))
        .mount(&server)
        .await;
    let (code, _out, err) = run_goal(&server, "impossible").await;
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("goal not met after 20 turns"), "{err}");
    assert_eq!(server.received_requests().await.unwrap().len(), 20);
}

#[tokio::test]
async fn interactive_mode_without_a_terminal_exits_usage() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .env("HOME", home.path())
        .env("PIPISHRIMP_CONFIG_DIR", home.path())
        .env("PIPI_SHRIMP_DATA_DIR", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(
            "interactive mode needs a terminal; use pipishrimp run with a task for scripts"
        ),
        "{err}"
    );
}

async fn pricing_cmd(
    args: &[&str],
    url: &str,
    data: &std::path::Path,
    cfg: &std::path::Path,
) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(args)
        .env("PIPISHRIMP_CONFIG_DIR", cfg)
        .env("PIPI_SHRIMP_DATA_DIR", data)
        .env("PIPISHRIMP_PRICING_URL", url)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `pricing status` / `pricing update`: the bundled snapshot is used until an update saves a table
/// (the catalog URL is pointed at a local server); a failed update keeps whatever was there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pricing_update_saves_a_table_and_a_failed_update_keeps_it() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models-ok"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"data":[
              {"id":"anthropic/claude-test-9","name":"Test 9","pricing":{"prompt":"0.000003","completion":"0.000015"}},
              {"id":"openai/gpt-test","name":"GPT test","pricing":{"prompt":"0.000001","completion":"0.000004"}}
            ]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/models-down"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let data = tempfile::tempdir().unwrap();
    let cfg = tempfile::tempdir().unwrap();
    let ok = format!("{}/models-ok", server.uri());
    let down = format!("{}/models-down", server.uri());

    let (code, out, _) = pricing_cmd(&["pricing", "status"], &ok, data.path(), cfg.path()).await;
    assert_eq!(code, 0);
    assert!(
        out.contains("bundled snapshot") && out.contains("pricing update"),
        "{out}"
    );

    let (code, out, err) = pricing_cmd(&["pricing", "update"], &ok, data.path(), cfg.path()).await;
    assert_eq!(code, 0, "{err}");
    // retired models of the previous table are kept, so only the active count is fixed
    assert!(
        out.contains("price table updated:") && out.contains("(2 active)"),
        "{out}"
    );

    let (_, out, _) = pricing_cmd(&["pricing", "status"], &ok, data.path(), cfg.path()).await;
    assert!(
        out.contains("saved table") && out.contains("(2 active)"),
        "{out}"
    );

    // a failing catalog leaves the saved table alone and says so
    let (code, _, err) = pricing_cmd(&["pricing", "update"], &down, data.path(), cfg.path()).await;
    assert_eq!(code, 1);
    assert!(
        err.contains("HTTP 503") && err.contains("previous price table is kept"),
        "{err}"
    );
    let (_, out, _) = pricing_cmd(&["pricing", "status"], &down, data.path(), cfg.path()).await;
    assert!(
        out.contains("saved table") && out.contains("(2 active)"),
        "{out}"
    );
}

/// `printf ... | pipishrimp run "<task>"`: the piped text reaches the model as context.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn piped_input_is_attached_to_the_task() {
    use tokio::io::AsyncWriteExt;
    let server = MockServer::start().await;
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(["run", "why does this fail?", "--no-plugins", "-q"])
        // A loaded test machine can be slow to start the child.
        .env("PIPISHRIMP_STDIN_WAIT", "60")
        .current_dir(work.path())
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(b"thread main panicked: index out of bounds\n")
        .await
        .unwrap();
    drop(stdin);
    let out = child.wait_with_output().await.unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reqs = server.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&reqs[0].body);
    assert!(
        body.contains(
            r"why does this fail?\n\n<stdin>\nthread main panicked: index out of bounds\n</stdin>"
        ),
        "{body}"
    );
}

/// `--json` still ends with a result record when the run cannot even start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn json_without_a_provider_still_prints_a_result_record() {
    let cfg = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(["run", "hi", "--json"])
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one JSON line");
    assert_eq!(
        (v["type"].as_str(), v["exitCode"].as_i64()),
        (Some("result"), Some(2))
    );
    assert!(v["error"].as_str().unwrap().contains("provider"), "{v}");
}

/// `--no-stdin`: piped input is left alone (shell loops keep their input).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_stdin_leaves_piped_input_alone() {
    use tokio::io::AsyncWriteExt;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(final_turn())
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(["run", "task one", "--no-plugins", "-q", "--no-stdin"])
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"task two\ntask three\n").await.unwrap();
    drop(stdin);
    let out = child.wait_with_output().await.unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body =
        String::from_utf8_lossy(&server.received_requests().await.unwrap()[0].body).into_owned();
    assert!(
        body.contains("task one") && !body.contains("task two"),
        "{body}"
    );
}

/// `run -c` continues this folder's last session: the second request carries the first
/// exchange; `--session <id>` picks one by id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_continue_and_session_pick_up_a_conversation() {
    let server = MockServer::start().await;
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
    let run = |args: Vec<&'static str>| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_pipishrimp"));
        c.arg("run")
            .args(args)
            .current_dir(work.path())
            .env("HOME", data.path())
            .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
            .env("PIPI_SHRIMP_DATA_DIR", data.path())
            .env("OPENAI_API_KEY", "sk-fake")
            .stdin(Stdio::null());
        c
    };
    let first = run(vec![
        "remember the word PINEAPPLE",
        "--no-plugins",
        "--json",
    ])
    .output()
    .await
    .unwrap();
    assert_eq!(first.status.code(), Some(0));
    let rec: serde_json::Value = serde_json::from_str(
        String::from_utf8_lossy(&first.stdout)
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    let sid = rec["sessionId"].as_str().unwrap().to_string();

    let second = run(vec!["which word?", "--no-plugins", "-c"])
        .output()
        .await
        .unwrap();
    assert_eq!(second.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&second.stderr).contains(&format!("continuing session {sid}")),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let reqs = server.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&reqs[1].body).into_owned();
    assert!(
        body.contains("PINEAPPLE") && body.contains("which word?"),
        "{body}"
    );

    let third = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(["run", "and now?", "--no-plugins", "--session", &sid])
        .current_dir(work.path())
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(third.status.code(), Some(0));
    let reqs = server.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&reqs[2].body).into_owned();
    assert!(
        body.contains("PINEAPPLE") && body.contains("which word?") && body.contains("and now?")
    );
}

/// Continuing a session whose folder was deleted is refused before the model is called.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_refuses_a_session_whose_folder_was_deleted() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(final_turn())
        .mount(&server)
        .await;
    let (cfg, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let work = tempfile::tempdir().unwrap();
    let gone = work.path().join("gone-project");
    std::fs::create_dir(&gone).unwrap();
    std::fs::write(
        cfg.path().join("config.toml"),
        format!(
            "provider = \"openai\"\nbase_url = \"{}/v1\"\nmodel = \"fake-model\"\n",
            server.uri()
        ),
    )
    .unwrap();
    let run = |dir: &std::path::Path, args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_pipishrimp"));
        c.args(["run", "hi", "--no-plugins", "--json"])
            .args(args)
            .current_dir(dir)
            .env("HOME", data.path())
            .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
            .env("PIPI_SHRIMP_DATA_DIR", data.path())
            .env("OPENAI_API_KEY", "sk-fake")
            .stdin(Stdio::null());
        c
    };
    let last = |o: &std::process::Output| -> serde_json::Value {
        let text = String::from_utf8_lossy(&o.stdout);
        serde_json::from_str(text.lines().last().unwrap()).unwrap()
    };
    let first = run(&gone, &[]).output().await.unwrap();
    assert_eq!(first.status.code(), Some(0));
    let sid = last(&first)["sessionId"].as_str().unwrap().to_string();
    let calls = server.received_requests().await.unwrap().len();
    std::fs::remove_dir_all(&gone).unwrap();

    let out = run(work.path(), &["--session", &sid])
        .output()
        .await
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(
        err.contains("gone-project") && err.contains("no longer exists"),
        "{err}"
    );
    let v = last(&out);
    assert_eq!(v["exitCode"].as_i64(), Some(2));
    assert!(v["error"].as_str().unwrap().contains("gone-project"), "{v}");
    assert_eq!(server.received_requests().await.unwrap().len(), calls);
}

/// `run -C <dir>` works in that folder (its AGENTS.md, tools and session folder) and
/// `--append-system-prompt` reaches the system prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_in_another_folder_with_extra_instructions() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(final_turn())
        .mount(&server)
        .await;
    let cfg = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("AGENTS.md"), "Always answer in haiku.").unwrap();
    std::fs::write(
        cfg.path().join("config.toml"),
        format!(
            "provider = \"openai\"\nbase_url = \"{}/v1\"\nmodel = \"fake-model\"\n",
            server.uri()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .arg("run")
        .arg("hi")
        .arg("--no-plugins")
        .arg("-C")
        .arg(other.path())
        .args(["--append-system-prompt", "Reply in French."])
        .current_dir(elsewhere.path())
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .env_remove("PIPISHRIMP_NO_CONTEXT_FILES")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body =
        String::from_utf8_lossy(&server.received_requests().await.unwrap()[0].body).into_owned();
    assert!(
        body.contains("Always answer in haiku."),
        "AGENTS.md of the -C folder"
    );
    assert!(body.contains("Reply in French."));
    let other_path = other.path().canonicalize().unwrap();
    assert!(
        body.contains(&*other_path.to_string_lossy())
            || body.contains(&*other.path().to_string_lossy()),
        "work folder in the environment block"
    );
}

/// `run --image`: the image goes to the model with the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_image_is_sent_with_the_task() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(final_turn())
        .mount(&server)
        .await;
    let cfg = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("shot.png"),
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, PNG_1X1).unwrap(),
    )
    .unwrap();
    std::fs::write(
        cfg.path().join("config.toml"),
        format!(
            "provider = \"openai\"\nbase_url = \"{}/v1\"\nmodel = \"gpt-5.5\"\n",
            server.uri()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args([
            "run",
            "what is in this picture?",
            "--no-plugins",
            "--image",
            "shot.png",
        ])
        .current_dir(work.path())
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body =
        String::from_utf8_lossy(&server.received_requests().await.unwrap()[0].body).into_owned();
    assert!(
        body.contains(&format!("data:image/png;base64,{PNG_1X1}")),
        "{body}"
    );

    let bad = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(["run", "x", "--image", "notes.txt"])
        .current_dir(work.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
}

/// A real 1x1 PNG (images are checked by their bytes, not their name).
const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// A closed terminal or a lost ssh session: the agent has its own process group, so only relay
/// can stop it. Under `nohup` (SIGHUP ignored) the run goes on.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hangup_stops_relay_and_its_agent_unless_hangups_are_ignored() {
    use std::os::unix::fs::PermissionsExt;
    for ignored in [false, true] {
        let repo = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q"][..],
            &["commit", "-q", "--allow-empty", "-m", "base"],
        ] {
            let ok = std::process::Command::new("git")
                .current_dir(repo.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .status()
                .unwrap();
            assert!(ok.success());
        }
        let pid_file = bin.path().join("agent.pid");
        let agent = bin.path().join("agy");
        std::fs::write(
            &agent,
            format!(
                "#!/bin/sh\necho $$ > {}\nexec sleep 600\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_pipishrimp"));
        command
            .args(["relay", "wait", "--chain", "agy", "--accept", "true"])
            .current_dir(repo.path())
            .env("PATH", path)
            .env("HOME", data.path())
            .env("TMPDIR", data.path())
            .env("PIPISHRIMP_CONFIG_DIR", data.path())
            .env("PIPI_SHRIMP_DATA_DIR", data.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let disposition = if ignored {
            libc::SIG_IGN
        } else {
            libc::SIG_DFL
        };
        // SAFETY: `signal` is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                libc::signal(libc::SIGHUP, disposition);
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let mut agent_pid = None;
        for _ in 0..200 {
            if let Some(p) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|t| t.trim().parse::<i32>().ok())
            {
                agent_pid = Some(p);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let agent_pid = agent_pid.expect("the agent never started");
        let relay_pid = child.id().unwrap() as i32;
        // A tab close can deliver two hangups: the second must not skip the record.
        unsafe { libc::kill(relay_pid, libc::SIGHUP) };
        unsafe { libc::kill(relay_pid, libc::SIGHUP) };
        let expect = if ignored {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            assert!(child.try_wait().unwrap().is_none(), "nohup did not hold");
            unsafe { libc::kill(relay_pid, libc::SIGTERM) };
            143
        } else {
            129
        };
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
            .await
            .expect("relay ignored the signal")
            .unwrap();
        assert_eq!(status.code(), Some(expect));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_ne!(
            unsafe { libc::kill(agent_pid, 0) },
            0,
            "the agent outlived relay"
        );
        let run = std::fs::read_dir(data.path().join("relay-runs"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let record = std::fs::read_to_string(run.path().join("run.json")).unwrap();
        let record: serde_json::Value = serde_json::from_str(&record).unwrap();
        assert_eq!(record["interrupted"], true, "{record}");
        assert_eq!(record["exit_code"], expect, "{record}");
    }
}

/// Started from a git alias or hook (`GIT_DIR` and others set), with a variable that is not
/// Unicode: relay works in its own worktree and leaves the user's branch and index alone.
#[cfg(unix)]
#[tokio::test]
async fn relay_started_by_git_keeps_to_its_worktree_and_a_task_must_be_utf8() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let repo = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(repo.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "base"]);
    let head = git(&["rev-parse", "HEAD"]);
    let agent = bin.path().join("agy");
    std::fs::write(&agent, "#!/bin/sh\necho done > made.txt\n").unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let relay = |task: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pipishrimp"));
        command
            .args([
                "relay",
                task,
                "--chain",
                "agy",
                "--accept",
                "test -f made.txt",
            ])
            .current_dir(repo.path())
            .env("PATH", &path)
            .env("HOME", data.path())
            .env("PIPISHRIMP_CONFIG_DIR", data.path())
            .env("PIPI_SHRIMP_DATA_DIR", data.path())
            .env("GIT_DIR", repo.path().join(".git"))
            .env("GIT_WORK_TREE", repo.path())
            .env("GIT_INDEX_FILE", repo.path().join(".git/index"))
            .env("CLAUDE_NOT_UNICODE", std::ffi::OsStr::from_bytes(b"\xff"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    };

    let out = relay("make a file").output().await.unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(git(&["rev-parse", "HEAD"]), head);
    assert_eq!(git(&["status", "--porcelain"]), "");
    let branch = git(&["branch", "--list", "--format=%(refname:short)", "relay/*"]);
    assert_eq!(
        git(&["show", &format!("{}:made.txt", branch.trim())]),
        "done\n"
    );

    let mut child = relay("-").spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut stdin, b"\xff")
        .await
        .unwrap();
    drop(stdin);
    let out = child.wait_with_output().await.unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("relay: could not read the task from stdin:"),
        "{said}"
    );
}

#[test]
fn skill_install_with_dir_writes_only_there() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .args(["skill", "install", "--dir"])
        .arg(dir.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("pipishrimp-relay").join("SKILL.md")).unwrap(),
        pipishrimp_cli::skill_cmd::RELAY_SKILL
    );
    assert!(!home.path().join(".claude").exists());
    assert!(!home.path().join(".agents").exists());
}
