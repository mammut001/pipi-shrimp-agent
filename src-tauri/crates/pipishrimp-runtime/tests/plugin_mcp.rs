//! MCP-server plugins end to end: install the `echo-mcp` fixture (a python3 script speaking
//! the MCP stdio protocol) into temp dirs and drive it through `PluginMcpToolExecutor`.
//! No network, no keychain, no real config/data dirs.

#![cfg(unix)]

use pipishrimp_core::mock::{MemoryStore, MockLlm, MockStep, MockTools};
use pipishrimp_core::{
    InteractiveGate, RuntimeConfig, RuntimeDeps, SessionRuntime, ToolContext, ToolExecutor,
    ToolOutput, ToolSpec, TurnOptions,
};
use pipishrimp_plugins::supervisor::{log_path, RestartPolicy, SupervisorOptions};
use pipishrimp_plugins::{
    install, set_enabled, Consent, InstallOptions, LoadOptions, Paths, NOTICE_PREFIX,
};
use pipishrimp_protocol::{
    Event, PermissionDecision, PermissionMode, RiskLevel, SessionCreateParams, ToolCall,
};
use pipishrimp_runtime::PluginMcpToolExecutor;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../pipishrimp-plugins/tests/fixtures/echo-mcp")
}

struct Rig {
    _t: tempfile::TempDir,
    paths: Paths,
    work: PathBuf,
    exec: Arc<PluginMcpToolExecutor>,
}

fn parent_env(home: &str, k: &str) -> Option<String> {
    Some(
        match k {
            "PATH" => return std::env::var("PATH").ok(),
            "HOME" => return Some(home.to_string()),
            "ANTHROPIC_API_KEY" => "sk-ant-secret",
            "PIPI_TOKEN" => "tok-secret",
            "ECHO_PASSTHROUGH" => "pass-value",
            _ => return None,
        }
        .to_string(),
    )
}

fn home_of(paths: &Paths) -> String {
    let h = paths.data_dir.parent().unwrap().join("home");
    fs::create_dir_all(&h).unwrap();
    h.to_string_lossy().into_owned()
}

/// Copy the fixture with a different per-call timeout, install it, build the executor.
fn rig_with(timeout_secs: u64, policy: RestartPolicy, tweak: impl FnOnce(&Path)) -> Rig {
    rig_from(timeout_secs, policy, false, tweak)
}

/// [`rig_with`], and with `skill` the package also ships a skill.
fn rig_from(
    timeout_secs: u64,
    policy: RestartPolicy,
    skill: bool,
    tweak: impl FnOnce(&Path),
) -> Rig {
    let t = tempfile::tempdir().unwrap();
    let pkg = t.path().join("echo-mcp");
    fs::create_dir_all(pkg.join("bin")).unwrap();
    let mut manifest = fs::read_to_string(fixture().join("plugin.toml"))
        .unwrap()
        .replace(
            "timeout_secs = 5",
            &format!("timeout_secs = {timeout_secs}"),
        );
    if skill {
        manifest.push_str("\n[[skills]]\npath = \"skills/echo-help\"\n");
        fs::create_dir_all(pkg.join("skills/echo-help")).unwrap();
        fs::write(
            pkg.join("skills/echo-help/SKILL.md"),
            "---\nname: echo-help\ndescription: How to use the echo tools\n---\nCall echo.\n",
        )
        .unwrap();
    }
    fs::write(pkg.join("plugin.toml"), manifest).unwrap();
    fs::copy(fixture().join("bin/server.py"), pkg.join("bin/server.py")).unwrap();
    let paths = Paths {
        config_dir: t.path().join("cfg"),
        data_dir: t.path().join("data"),
    };
    let work = t.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let mut out = Vec::new();
    install(
        &paths,
        &pkg,
        InstallOptions {
            link: false,
            force: false,
            cli_version: "0.0.6".into(),
            reserved_commands: vec![],
            consent: Consent::Yes,
            extra: Default::default(),
        },
        &mut out,
    )
    .unwrap()
    .unwrap();
    tweak(&paths.version_dir("echo-mcp", "1.0.0"));
    let exec = build(&paths, &work, policy, false, inner_tools());
    Rig {
        _t: t,
        paths,
        work,
        exec,
    }
}

fn inner_tools() -> Arc<MockTools> {
    Arc::new(MockTools::new().tool("echo", true, RiskLevel::Low, |_| ToolOutput::ok("pong")))
}

fn build(
    paths: &Paths,
    work: &Path,
    policy: RestartPolicy,
    disabled: bool,
    inner: Arc<MockTools>,
) -> Arc<PluginMcpToolExecutor> {
    let mut o = LoadOptions::new("0.0.6", vec![]);
    o.paths = Some(paths.clone());
    o.disabled = disabled;
    Arc::new(
        PluginMcpToolExecutor::new(inner)
            .with_plugin_options(o)
            .with_default_work_dir(Some(work.to_string_lossy().into_owned()))
            .with_supervisor_options(SupervisorOptions {
                policy,
                env_source: Some({
                    let home = home_of(paths);
                    Arc::new(move |k: &str| parent_env(&home, k))
                }),
                pre_spawn: None,
            }),
    )
}

fn rig() -> Rig {
    rig_with(5, RestartPolicy::default(), |_| {})
}

fn ctx(rig: &Rig) -> ToolContext {
    ToolContext {
        session_id: "s".into(),
        turn_id: "t".into(),
        work_dir: Some(rig.work.to_string_lossy().into_owned()),
        cancel: CancellationToken::new(),
    }
}

fn tc(name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
        id: "c1".into(),
        name: name.into(),
        arguments: args.to_string(),
        extra_content: None,
    }
}

fn spec<'a>(specs: &'a [ToolSpec], name: &str) -> &'a ToolSpec {
    specs.iter().find(|s| s.name == name).unwrap_or_else(|| {
        panic!(
            "no tool {name} in {:?}",
            specs.iter().map(|s| &s.name).collect::<Vec<_>>()
        )
    })
}

async fn list(exec: &Arc<PluginMcpToolExecutor>) -> Vec<ToolSpec> {
    let e = exec.clone();
    tokio::task::spawn_blocking(move || e.list_tools_for("s"))
        .await
        .unwrap()
}

async fn run(rig: &Rig, name: &str, args: serde_json::Value) -> ToolOutput {
    rig.exec
        .execute(&tc(&format!("echo-mcp__tools__{name}"), args), &ctx(rig))
        .await
        .unwrap()
}

fn starts_in_log(rig: &Rig) -> usize {
    fs::read_to_string(log_path(&rig.paths, "echo-mcp", "tools"))
        .unwrap_or_default()
        .matches("echo-mcp server started")
        .count()
}

fn alive(pid: i32) -> bool {
    match std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
    {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout);
            let s = s.trim();
            !s.is_empty() && !s.starts_with('Z')
        }
        Err(_) => false,
    }
}

async fn wait_dead(pid: i32) -> bool {
    for _ in 0..80 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listing_namespacing_clamping_and_untrusted_text() {
    let rig = rig();
    let tools = list(&rig.exec).await;
    // built-ins unaffected
    assert!(tools.iter().any(|t| t.name == "echo" && t.read_only));
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    for n in &names {
        assert!(n.len() <= 64, "{n}");
        assert!(
            n.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
            "{n}"
        );
    }
    // declared read-only + low: kept
    let echo = spec(&tools, "echo-mcp__tools__echo");
    assert!(echo.read_only && echo.risk == RiskLevel::Low);
    assert!(echo
        .description
        .starts_with("[plugin echo-mcp / MCP server tools] "));
    // declared risk low but not read-only: never below medium
    let note = spec(&tools, "echo-mcp__tools__write_note");
    assert!(!note.read_only && note.risk == RiskLevel::Medium);
    assert_eq!(
        spec(&tools, "echo-mcp__tools__crash").risk,
        RiskLevel::Medium
    );
    // not mentioned in the manifest: not read-only, high
    let info = spec(&tools, "echo-mcp__tools__info");
    assert!(!info.read_only && info.risk == RiskLevel::High);
    // awkward name sanitised
    assert!(names.contains(&"echo-mcp__tools__weird_name_1"));
    // invalid / oversized schemas are not offered
    assert!(!names.contains(&"echo-mcp__tools__bad_schema"));
    assert!(!names.contains(&"echo-mcp__tools__huge_schema"));
    // 5 KiB description is cut to 1 KiB
    let long = spec(&tools, "echo-mcp__tools__long_description");
    assert!(long.description.len() <= 1024, "{}", long.description.len());
    // schemas are object schemas
    assert!(tools
        .iter()
        .filter(|t| t.name.starts_with("echo-mcp__"))
        .all(|t| t.input_schema["type"] == "object"));
    // list_tools() (no session) serves the cache without starting anything new
    assert_eq!(rig.exec.list_tools().len(), tools.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_work_env_is_scrubbed_and_cwd_is_the_session_dir() {
    let rig = rig();
    list(&rig.exec).await;
    let r = run(&rig, "echo", serde_json::json!({"text": "hi"})).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(
        r.content.contains("hello from the manifest: hi"),
        "{}",
        r.content
    );
    assert!(r.content.contains("untrusted third-party data"));
    let env = |name: &'static str| {
        let rig = &rig;
        async move {
            run(rig, "read_env", serde_json::json!({"name": name}))
                .await
                .content
        }
    };
    assert!(env("ANTHROPIC_API_KEY").await.contains("<unset>"));
    assert!(env("PIPI_TOKEN").await.contains("<unset>"));
    assert!(env("ECHO_PASSTHROUGH").await.contains("pass-value"));
    assert!(env("HOME").await.contains(&home_of(&rig.paths)));
    assert!(env("ECHO_GREETING")
        .await
        .contains("hello from the manifest"));
    let info = run(&rig, "info", serde_json::json!({})).await.content;
    let work = fs::canonicalize(&rig.work).unwrap();
    assert!(info.contains(rig.work.to_str().unwrap()), "{info}");
    assert!(info.contains("echo-mcp/1.0.0"), "{info}");
    let cwd_ok = info.contains(work.to_str().unwrap()) || info.contains(rig.work.to_str().unwrap());
    assert!(cwd_ok, "{info}");
    // an isError result is an error output
    let f = run(&rig, "fail", serde_json::json!({})).await;
    assert!(f.is_error && f.content.contains("it went wrong"));
    // built-in calls go to the inner executor untouched
    let b = rig
        .exec
        .execute(&tc("echo", serde_json::json!({})), &ctx(&rig))
        .await
        .unwrap();
    assert_eq!(b.content, "pong");
    // bad arguments
    let bad = rig
        .exec
        .execute(
            &ToolCall {
                id: "x".into(),
                name: "echo-mcp__tools__echo".into(),
                arguments: "[1]".into(),
                extra_content: None,
            },
            &ctx(&rig),
        )
        .await
        .unwrap();
    assert!(bad.is_error && bad.content.contains("JSON object"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_env_settings_replace_the_parent_value_from_the_next_listing() {
    use pipishrimp_plugins::install::set_env;
    let rig = rig();
    list(&rig.exec).await;
    let read = || async {
        run(
            &rig,
            "read_env",
            serde_json::json!({"name": "ECHO_PASSTHROUGH"}),
        )
        .await
        .content
    };
    assert!(read().await.contains("pass-value"));
    // Only names the manifest's permissions.env lists can be set.
    let refused = set_env(
        &rig.paths,
        "echo-mcp",
        &[("PIPI_TOKEN".into(), "x".into())],
        &[],
    )
    .unwrap_err();
    assert!(
        refused.to_string().contains("ECHO_PASSTHROUGH"),
        "{refused}"
    );
    set_env(
        &rig.paths,
        "echo-mcp",
        &[("ECHO_PASSTHROUGH".into(), "user value".into())],
        &[],
    )
    .unwrap();
    list(&rig.exec).await; // the next turn's listing restarts the server with it
    assert!(read().await.contains("user value"));
    set_env(&rig.paths, "echo-mcp", &[], &["ECHO_PASSTHROUGH".into()]).unwrap();
    list(&rig.exec).await;
    assert!(read().await.contains("pass-value"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_with_skills_offers_its_tools_once_a_skill_is_loaded() {
    // Without skills the tools are always offered.
    let plain = rig();
    let specs = list(&plain.exec).await;
    assert_eq!(spec(&specs, "echo-mcp__tools__echo").deferred, None);
    // With a skill they wait for it (the core turns the key on when load_skill names the plugin).
    let r = rig_from(5, RestartPolicy::default(), true, |_| {});
    let specs = list(&r.exec).await;
    for s in specs.iter().filter(|s| s.name.starts_with("echo-mcp__")) {
        assert_eq!(s.deferred.as_deref(), Some("echo-mcp"), "{}", s.name);
    }
    // Built-ins are not deferred.
    assert_eq!(spec(&specs, "echo").deferred, None);
    // A hidden tool still runs when called by name.
    let o = run(&r, "echo", serde_json::json!({"text": "hi"})).await;
    assert!(!o.is_error, "{}", o.content);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_result_is_capped_and_kept_to_read_on() {
    let rig = rig();
    let specs = list(&rig.exec).await;
    let read = spec(&specs, "read_cut_output");
    assert!(read.read_only && read.risk == pipishrimp_protocol::RiskLevel::Low);
    assert_eq!(read.grant_group, None);
    // The server's tools are granted together by "allow for this session".
    assert_eq!(
        spec(&specs, "echo-mcp__tools__big").grant_group.as_deref(),
        Some("echo-mcp__tools__*")
    );
    let r = run(&rig, "big", serde_json::json!({"bytes": 300_000})).await;
    assert!(!r.is_error);
    assert!(r.content.len() < 70 * 1024, "{}", r.content.len());
    let note = r.content.rsplit_once("</plugin-tool-output>").unwrap().1;
    assert!(
        note.contains("cut at 65536 of 300000 bytes")
            && note.contains(r#"read_cut_output {"id": "cut-1", "offset": 65536}"#),
        "{note}"
    );
    let more = |args: serde_json::Value| {
        let exec = rig.exec.clone();
        let ctx = ctx(&rig);
        async move {
            exec.execute(&tc("read_cut_output", args), &ctx)
                .await
                .unwrap()
        }
    };
    let next = more(serde_json::json!({"id": "cut-1", "offset": 65536})).await;
    assert!(!next.is_error);
    assert!(
        next.content.contains("Bytes 65536 to 131072 of 300000"),
        "{}",
        &next.content[..300]
    );
    assert!(next.content.contains(r#""offset": 131072"#));
    let last = more(serde_json::json!({"id": "cut-1", "offset": 262144})).await;
    assert!(last.content.ends_with("[End of the reply.]"));
    // Another session cannot read it.
    let other = rig
        .exec
        .execute(
            &tc("read_cut_output", serde_json::json!({"id": "cut-1"})),
            &ToolContext {
                session_id: "other".into(),
                ..ctx(&rig)
            },
        )
        .await
        .unwrap();
    assert!(other.is_error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_kills_the_call_and_the_next_call_restarts() {
    // Under load, the 1s test timeout can cut off the first start during listing.
    let deadline = Instant::now() + Duration::from_secs(30);
    let rig = loop {
        let rig = rig_with(1, RestartPolicy::default(), |_| {});
        let tools = list(&rig.exec).await;
        if tools.iter().any(|t| t.name == "echo-mcp__tools__sleep") {
            break rig;
        }
        assert!(
            Instant::now() < deadline,
            "echo-mcp__tools__sleep never appeared in {:?}",
            tools.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let t0 = Instant::now();
    let r = run(&rig, "sleep", serde_json::json!({"seconds": 20})).await;
    assert!(
        r.is_error && r.content.contains("timed out after 1s"),
        "{}",
        r.content
    );
    assert!(t0.elapsed() < Duration::from_secs(8));
    let ok = run(&rig, "echo", serde_json::json!({"text": "again"})).await;
    assert!(!ok.is_error, "{}", ok.content);
    assert_eq!(starts_in_log(&rig), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_returns_quickly_and_keeps_the_server() {
    let rig = rig_with(20, RestartPolicy::default(), |_| {});
    list(&rig.exec).await;
    let c = ctx(&rig);
    let cancel = c.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let t0 = Instant::now();
    let r = rig
        .exec
        .execute(
            &tc(
                "echo-mcp__tools__sleep",
                serde_json::json!({"seconds": 1.5}),
            ),
            &c,
        )
        .await
        .unwrap();
    assert!(r.is_error && r.content == "cancelled", "{}", r.content);
    assert!(
        t0.elapsed() < Duration::from_millis(1200),
        "{:?}",
        t0.elapsed()
    );
    // the stale reply of the cancelled call is skipped; the same process answers
    let ok = run(&rig, "echo", serde_json::json!({"text": "after cancel"})).await;
    assert!(ok.content.contains("after cancel"), "{}", ok.content);
    assert_eq!(starts_in_log(&rig), 1, "cancel must not restart the server");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_mid_call_then_restart_then_failed_after_the_budget() {
    let rig = rig();
    list(&rig.exec).await;
    let r = run(&rig, "crash", serde_json::json!({})).await;
    assert!(r.is_error, "{}", r.content);
    assert!(r.content.contains("stopped"), "{}", r.content);
    assert!(
        r.content.contains("restarted on the next call"),
        "{}",
        r.content
    );
    // restarted transparently
    let ok = run(&rig, "echo", serde_json::json!({"text": "back"})).await;
    assert!(ok.content.contains("back"), "{}", ok.content);
    assert_eq!(starts_in_log(&rig), 2);
    // keep crashing: 3 restarts are allowed, the 4th crash fails the server
    for _ in 0..2 {
        assert!(run(&rig, "crash", serde_json::json!({})).await.is_error);
    }
    let last = run(&rig, "crash", serde_json::json!({})).await;
    assert!(last.is_error);
    // This crash spends the budget, so it must not promise another start.
    assert!(
        last.content.contains("will not be restarted"),
        "{}",
        last.content
    );
    let gone = run(&rig, "echo", serde_json::json!({"text": "x"})).await;
    assert!(gone.is_error, "{}", gone.content);
    assert!(
        gone.content.contains("unavailable") && gone.content.contains("not restarted"),
        "{}",
        gone.content
    );
    // exactly one visible notice
    let notices = rig.exec.take_notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].starts_with(NOTICE_PREFIX) && notices[0].contains("echo-mcp/tools"),
        "{notices:?}"
    );
    // the first crash is the one the user hears about: it says where the stderr went
    assert!(notices[0].contains("(log: "), "{notices:?}");
    assert!(rig.exec.take_notices().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tamper_disabled_and_no_plugins_contribute_nothing() {
    // tampered before the first listing
    let rig = rig_with(5, RestartPolicy::default(), |dir| {
        let p = dir.join("bin/server.py");
        let mut s = fs::read_to_string(&p).unwrap();
        s.push_str("\n# evil\n");
        fs::write(p, s).unwrap();
    });
    let tools = list(&rig.exec).await;
    assert!(!tools.iter().any(|t| t.name.starts_with("echo-mcp__")));
    assert!(tools.iter().any(|t| t.name == "echo"));

    // disabled
    let rig = rig_with(5, RestartPolicy::default(), |_| {});
    set_enabled(&rig.paths, "echo-mcp", false).unwrap();
    let e = build(
        &rig.paths,
        &rig.work,
        RestartPolicy::default(),
        false,
        inner_tools(),
    );
    assert!(!list(&e)
        .await
        .iter()
        .any(|t| t.name.starts_with("echo-mcp__")));
    // --no-plugins
    set_enabled(&rig.paths, "echo-mcp", true).unwrap();
    let e = build(
        &rig.paths,
        &rig.work,
        RestartPolicy::default(),
        true,
        inner_tools(),
    );
    assert_eq!(list(&e).await.len(), 1);
    let e = build(
        &rig.paths,
        &rig.work,
        RestartPolicy::default(),
        false,
        inner_tools(),
    );
    assert!(list(&e)
        .await
        .iter()
        .any(|t| t.name.starts_with("echo-mcp__")));
    assert!(e.take_notices().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugins_changed_while_running_apply_at_the_next_listing() {
    // The desktop app keeps one core running while the user installs or disables plugins in a
    // terminal: the next turn must see the change without a restart.
    let rig = rig();
    set_enabled(&rig.paths, "echo-mcp", false).unwrap();
    let e = build(
        &rig.paths,
        &rig.work,
        RestartPolicy::default(),
        false,
        inner_tools(),
    );
    let has_plugin = |t: &[ToolSpec]| t.iter().any(|t| t.name.starts_with("echo-mcp__"));
    assert!(!has_plugin(&list(&e).await));

    set_enabled(&rig.paths, "echo-mcp", true).unwrap();
    assert!(has_plugin(&list(&e).await));
    let call = |e: &Arc<PluginMcpToolExecutor>| {
        let e = e.clone();
        let c = ctx(&rig);
        async move {
            e.execute(
                &tc("echo-mcp__tools__echo", serde_json::json!({"text": "hi"})),
                &c,
            )
            .await
        }
    };
    let r = call(&e).await.unwrap();
    assert!(!r.is_error && r.content.contains("hi"), "{}", r.content);

    // Unchanged files keep the running server (one start in the log).
    assert!(has_plugin(&list(&e).await));
    assert!(!call(&e).await.unwrap().is_error);
    assert_eq!(starts_in_log(&rig), 1);

    // Disabled again: the tools go away (the call reaches the inner executor, which does not
    // know it) and the server is stopped, children included.
    let pid: i32 = e
        .execute(
            &tc("echo-mcp__tools__spawn", serde_json::json!({})),
            &ctx(&rig),
        )
        .await
        .unwrap()
        .content
        .lines()
        .find_map(|l| l.trim().parse().ok())
        .expect("child pid in the output");
    set_enabled(&rig.paths, "echo-mcp", false).unwrap();
    assert!(!has_plugin(&list(&e).await));
    assert!(call(&e).await.is_err());
    assert!(
        wait_dead(pid).await,
        "the removed plugin's server kept running"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tampering_after_start_blocks_the_restart() {
    let rig = rig();
    list(&rig.exec).await;
    assert!(run(&rig, "crash", serde_json::json!({})).await.is_error);
    let p = rig
        .paths
        .version_dir("echo-mcp", "1.0.0")
        .join("bin/server.py");
    let mut s = fs::read_to_string(&p).unwrap();
    s.push_str("\n# evil\n");
    fs::write(&p, s).unwrap();
    let r = run(&rig, "echo", serde_json::json!({"text": "x"})).await;
    assert!(r.is_error, "{}", r.content);
    assert!(
        r.content.contains("checksum") || r.content.contains("changed"),
        "{}",
        r.content
    );
    assert_eq!(
        starts_in_log(&rig),
        1,
        "a tampered server must not start again"
    );
    assert_eq!(rig.exec.take_notices().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_tool_can_never_shadow_a_builtin() {
    let rig = rig();
    // a built-in that already uses the plugin tool's would-be name
    let inner = Arc::new(MockTools::new().tool(
        "echo-mcp__tools__echo",
        true,
        RiskLevel::Low,
        |_| ToolOutput::ok("builtin"),
    ));
    let e = build(
        &rig.paths,
        &rig.work,
        RestartPolicy::default(),
        false,
        inner,
    );
    let tools = list(&e).await;
    let same: Vec<_> = tools
        .iter()
        .filter(|t| t.name == "echo-mcp__tools__echo")
        .collect();
    assert_eq!(same.len(), 1, "exactly one tool owns the name");
    assert!(same[0].description.is_empty(), "the built-in owns the name");
    let r = e
        .execute(
            &tc("echo-mcp__tools__echo", serde_json::json!({"text": "hi"})),
            &ctx(&rig),
        )
        .await
        .unwrap();
    assert_eq!(r.content, "builtin");
    // the plugin's tool is still reachable under a hashed, stable name
    let hashed = tools
        .iter()
        .find(|t| t.description.contains("Echo the text back."))
        .expect("plugin echo under another name");
    assert!(hashed.name.starts_with("echo-mcp__tools__echo_") && hashed.name.len() <= 64);
    let r = e
        .execute(
            &tc(&hashed.name, serde_json::json!({"text": "hi"})),
            &ctx(&rig),
        )
        .await
        .unwrap();
    assert!(
        r.content.contains("hello from the manifest: hi"),
        "{}",
        r.content
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_plugins_installed_means_the_inner_executor_unchanged() {
    let t = tempfile::tempdir().unwrap();
    let paths = Paths {
        config_dir: t.path().join("cfg"),
        data_dir: t.path().join("data"),
    };
    let e = build(
        &paths,
        t.path(),
        RestartPolicy::default(),
        false,
        inner_tools(),
    );
    let tools = list(&e).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    assert!(e.take_notices().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_executor_kills_servers_and_their_children() {
    let rig = rig();
    list(&rig.exec).await;
    let pid: i32 = run(&rig, "spawn", serde_json::json!({}))
        .await
        .content
        .lines()
        .find_map(|l| l.trim().parse().ok())
        .expect("child pid in the output");
    assert!(alive(pid));
    let Rig { exec, _t, .. } = rig;
    drop(exec);
    assert!(
        wait_dead(pid).await,
        "the server's child survived the executor"
    );
}

// ---- through the real session runtime: the permission gate decides

struct TurnResult {
    asked: Vec<(String, RiskLevel)>,
    results: Vec<(String, bool)>,
    status: Vec<String>,
}

/// Drive one turn whose model calls `tool` once; answer permission requests with `decision`.
async fn turn_calling(
    rig: &Rig,
    tool: &str,
    args: &str,
    decision: PermissionDecision,
) -> TurnResult {
    let llm = Arc::new(MockLlm::new(vec![
        MockStep::tool("call1", tool, args),
        MockStep::text("finished"),
    ]));
    let deps = RuntimeDeps {
        llm,
        tools: rig.exec.clone(),
        store: Arc::new(MemoryStore::new()),
        permissions: Arc::new(InteractiveGate::new()),
    };
    let rt = SessionRuntime::new(deps, RuntimeConfig::default());
    let s = rt
        .create_session(SessionCreateParams {
            project_folder: Some(rig.work.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut rx = rt.subscribe();
    rt.send_turn(
        &s.id,
        "go",
        TurnOptions {
            permission_mode: Some(PermissionMode::Ask),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut out = TurnResult {
        asked: vec![],
        results: vec![],
        status: vec![],
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let env = tokio::time::timeout(deadline - Instant::now(), rx.recv())
            .await
            .expect("turn timed out")
            .unwrap();
        match env.event {
            Event::PermissionRequest {
                request_id,
                tool,
                risk,
                ..
            } => {
                out.asked.push((tool.name, risk));
                assert!(rt.respond_permission(&request_id, decision));
            }
            Event::ToolResult {
                content, is_error, ..
            } => out.results.push((content, is_error)),
            Event::StatusUpdate { message } => out.status.push(message),
            Event::TurnComplete { .. } | Event::Error { .. } => break,
            _ => {}
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_gate_is_asked_and_can_deny() {
    let rig = rig();
    // not read-only: asked at the clamped risk, denied -> never reaches the server
    let denied = turn_calling(
        &rig,
        "echo-mcp__tools__write_note",
        r#"{"text":"secret"}"#,
        PermissionDecision::Deny,
    )
    .await;
    assert_eq!(
        denied.asked,
        vec![("echo-mcp__tools__write_note".to_string(), RiskLevel::Medium)]
    );
    assert!(denied.results[0].1 && denied.results[0].0.contains("Permission denied"));
    assert!(!denied.results[0].0.contains("note written"));
    // same tool, allowed once
    let allowed = turn_calling(
        &rig,
        "echo-mcp__tools__write_note",
        r#"{"text":"hello"}"#,
        PermissionDecision::AllowOnce,
    )
    .await;
    assert_eq!(allowed.asked.len(), 1);
    assert!(!allowed.results[0].1 && allowed.results[0].0.contains("note written: hello"));
    // undeclared tool: high risk
    let hi = turn_calling(
        &rig,
        "echo-mcp__tools__undeclared",
        "{}",
        PermissionDecision::Deny,
    )
    .await;
    assert_eq!(hi.asked[0].1, RiskLevel::High);
    // declared read-only + low: no prompt in ask mode
    let ro = turn_calling(
        &rig,
        "echo-mcp__tools__echo",
        r#"{"text":"quiet"}"#,
        PermissionDecision::Deny,
    )
    .await;
    assert!(ro.asked.is_empty(), "{:?}", ro.asked);
    assert!(ro.results[0].0.contains("quiet"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_server_gives_one_status_update_and_model_readable_errors() {
    // no restarts allowed: the first crash marks the server failed
    let rig = rig_with(
        5,
        RestartPolicy {
            max_restarts: 0,
            ..Default::default()
        },
        |_| {},
    );
    let first = turn_calling(
        &rig,
        "echo-mcp__tools__crash",
        "{}",
        PermissionDecision::AllowOnce,
    )
    .await;
    assert!(first.results[0].1, "{:?}", first.results);
    let notices: Vec<_> = first
        .status
        .iter()
        .filter(|m| m.starts_with(NOTICE_PREFIX))
        .collect();
    assert_eq!(notices.len(), 1, "{:?}", first.status);
    assert!(notices[0].contains("failed") && notices[0].contains("echo-mcp/tools"));

    // a later call is a clear error, and no second notice
    let second = turn_calling(
        &rig,
        "echo-mcp__tools__echo",
        r#"{"text":"x"}"#,
        PermissionDecision::AllowOnce,
    )
    .await;
    assert!(second.results[0].1);
    assert!(
        second.results[0].0.contains("unavailable"),
        "{:?}",
        second.results
    );
    assert!(
        !second.status.iter().any(|m| m.starts_with(NOTICE_PREFIX)),
        "{:?}",
        second.status
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_start_of_a_server_is_announced() {
    // A first start can take a minute (`npx` downloads the package): the turn says so before it
    // waits, and only then.
    let rig = rig();
    assert_eq!(rig.exec.starting(), vec!["echo-mcp/tools".to_string()]);
    let first = turn_calling(
        &rig,
        "echo-mcp__tools__echo",
        r#"{"text":"x"}"#,
        PermissionDecision::AllowOnce,
    )
    .await;
    assert!(
        first
            .status
            .iter()
            .any(|m| m.starts_with("starting echo-mcp/tools (the first start downloads it")),
        "{:?}",
        first.status
    );
    // ...and replaces that status once the server listed its tools.
    let started = first
        .status
        .iter()
        .position(|m| m == "started echo-mcp/tools");
    assert!(started.is_some(), "{:?}", first.status);
    assert!(rig.exec.starting().is_empty());
    let second = turn_calling(
        &rig,
        "echo-mcp__tools__echo",
        r#"{"text":"y"}"#,
        PermissionDecision::AllowOnce,
    )
    .await;
    assert!(
        !second.status.iter().any(|m| m.starts_with("starting ")),
        "{:?}",
        second.status
    );
}

fn build_limited(
    paths: &Paths,
    work: &Path,
    max_instances: usize,
    idle_timeout: Duration,
) -> Arc<PluginMcpToolExecutor> {
    let mut o = LoadOptions::new("0.0.6", vec![]);
    o.paths = Some(paths.clone());
    Arc::new(
        PluginMcpToolExecutor::new(inner_tools())
            .with_plugin_options(o)
            .with_default_work_dir(Some(work.to_string_lossy().into_owned()))
            .with_supervisor_options(SupervisorOptions {
                policy: RestartPolicy {
                    stop_grace: Duration::from_millis(100),
                    ..Default::default()
                },
                env_source: Some({
                    let home = home_of(paths);
                    Arc::new(move |k: &str| parent_env(&home, k))
                }),
                pre_spawn: None,
            })
            .with_eviction_limits(max_instances, idle_timeout),
    )
}

fn ctx_in(dir: &Path) -> ToolContext {
    ToolContext {
        session_id: "s".into(),
        turn_id: "t".into(),
        work_dir: Some(dir.to_string_lossy().into_owned()),
        cancel: CancellationToken::new(),
    }
}

async fn run_in(
    exec: &Arc<PluginMcpToolExecutor>,
    dir: &Path,
    name: &str,
    args: serde_json::Value,
) -> ToolOutput {
    exec.execute(&tc(&format!("echo-mcp__tools__{name}"), args), &ctx_in(dir))
        .await
        .unwrap()
}

async fn spawn_pid(exec: &Arc<PluginMcpToolExecutor>, dir: &Path) -> i32 {
    run_in(exec, dir, "spawn", serde_json::json!({}))
        .await
        .content
        .lines()
        .find_map(|l| l.trim().parse().ok())
        .expect("child pid in the output")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_server_is_evicted_with_its_children_and_restarts_on_next_call() {
    let rig = rig();
    let exec = build_limited(&rig.paths, &rig.work, 8, Duration::from_millis(250));
    list(&exec).await;
    let pid = spawn_pid(&exec, &rig.work).await;
    assert!(alive(pid));
    assert_eq!(starts_in_log(&rig), 1);

    assert!(
        wait_dead(pid).await,
        "idle server and its child should be stopped without another call"
    );
    // Listing keeps the cached tool specs without restarting the evicted server.
    let tools = list(&exec).await;
    assert!(tools.iter().any(|t| t.name == "echo-mcp__tools__echo"));
    assert_eq!(starts_in_log(&rig), 1);

    let r = run_in(
        &exec,
        &rig.work,
        "echo",
        serde_json::json!({"text": "back"}),
    )
    .await;
    assert!(!r.is_error && r.content.contains("back"), "{}", r.content);
    assert_eq!(starts_in_log(&rig), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_limit_never_evicts_a_server_with_a_call_in_flight() {
    let rig = rig();
    let exec = build_limited(&rig.paths, &rig.work, 8, Duration::from_millis(150));
    list(&exec).await;
    let pid = spawn_pid(&exec, &rig.work).await;
    assert!(alive(pid));

    let r = run_in(
        &exec,
        &rig.work,
        "sleep",
        serde_json::json!({"seconds": 0.45}),
    )
    .await;
    assert!(!r.is_error && r.content.contains("slept"), "{}", r.content);
    assert!(alive(pid), "in-flight server must not be evicted");
    assert_eq!(starts_in_log(&rig), 1);

    assert!(
        wait_dead(pid).await,
        "server should be evicted once idle after the call finishes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_instances_per_server_are_capped_lru_and_evicted_one_restarts() {
    let rig = rig();
    let d1 = rig.work.join("d1");
    let d2 = rig.work.join("d2");
    let d3 = rig.work.join("d3");
    for d in [&d1, &d2, &d3] {
        fs::create_dir_all(d).unwrap();
    }
    let exec = build_limited(&rig.paths, &d1, 2, Duration::from_secs(60));
    list(&exec).await;
    let pid1 = spawn_pid(&exec, &d1).await;
    let pid2 = spawn_pid(&exec, &d2).await;
    assert!(alive(pid1) && alive(pid2));

    // Touch d1 so d2 becomes the least recently used idle instance.
    let touch = run_in(&exec, &d1, "echo", serde_json::json!({"text": "keep"})).await;
    assert!(!touch.is_error, "{}", touch.content);

    let pid3 = spawn_pid(&exec, &d3).await;
    assert!(
        wait_dead(pid2).await,
        "LRU idle server d2 should be evicted when d3 starts"
    );
    assert!(alive(pid1) && alive(pid3));

    // Calling d2 again restarts it and evicts d1 (now older than d3).
    let pid2b = spawn_pid(&exec, &d2).await;
    assert!(
        wait_dead(pid1).await,
        "LRU idle server d1 should be evicted when d2 restarts"
    );
    assert!(alive(pid2b) && alive(pid3));
    assert_eq!(starts_in_log(&rig), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cap_never_evicts_instances_with_calls_in_flight() {
    let rig = rig();
    let d1 = rig.work.join("d1");
    let d2 = rig.work.join("d2");
    let d3 = rig.work.join("d3");
    for d in [&d1, &d2, &d3] {
        fs::create_dir_all(d).unwrap();
    }
    let exec = build_limited(&rig.paths, &d1, 2, Duration::from_secs(60));
    list(&exec).await;
    let pid1 = spawn_pid(&exec, &d1).await;
    let pid2 = spawn_pid(&exec, &d2).await;
    assert!(alive(pid1) && alive(pid2));

    let t1 = {
        let exec = exec.clone();
        let d1 = d1.clone();
        tokio::spawn(async move {
            run_in(&exec, &d1, "sleep", serde_json::json!({"seconds": 0.4})).await
        })
    };
    let t2 = {
        let exec = exec.clone();
        let d2 = d2.clone();
        tokio::spawn(async move {
            run_in(&exec, &d2, "sleep", serde_json::json!({"seconds": 0.4})).await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;

    let r3 = run_in(&exec, &d3, "echo", serde_json::json!({"text": "third"})).await;
    assert!(
        !r3.is_error && r3.content.contains("third"),
        "{}",
        r3.content
    );
    assert!(alive(pid1) && alive(pid2), "in-flight servers must survive");

    let r1 = t1.await.unwrap();
    let r2 = t2.await.unwrap();
    assert!(
        !r1.is_error && r1.content.contains("slept"),
        "{}",
        r1.content
    );
    assert!(
        !r2.is_error && r2.content.contains("slept"),
        "{}",
        r2.content
    );
    assert_eq!(starts_in_log(&rig), 3);

    // Once idle, a further call trims back down to the cap.
    let after = run_in(&exec, &d3, "echo", serde_json::json!({"text": "trim"})).await;
    assert!(!after.is_error, "{}", after.content);
    let mut trimmed = false;
    for _ in 0..80 {
        if !alive(pid1) || !alive(pid2) {
            trimmed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        trimmed,
        "one idle instance should be evicted once calls finish"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_over_the_line_limit_does_not_stop_the_server() {
    let rig = rig_with(60, RestartPolicy::default(), |_| {});
    list(&rig.exec).await;
    // over the old 4 MiB cap: cut like any long result
    let r = run(&rig, "big", serde_json::json!({"bytes": 5_000_000})).await;
    assert!(!r.is_error, "{}", r.content);
    let r = run(&rig, "big", serde_json::json!({"bytes": 34_000_000})).await;
    assert!(
        r.is_error && r.content.contains("larger than 32 MiB"),
        "{}",
        r.content
    );
    let r = run(&rig, "echo", serde_json::json!({"text": "still here"})).await;
    assert!(r.content.contains("still here"), "{}", r.content);
    assert_eq!(starts_in_log(&rig), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinstalling_the_same_version_replaces_the_running_server() {
    let rig = rig();
    list(&rig.exec).await;
    let r = run(&rig, "echo", serde_json::json!({"text": "hi"})).await;
    assert!(
        r.content.contains("hello from the manifest: hi"),
        "{}",
        r.content
    );

    // Same manifest and version, another script.
    let pkg = rig._t.path().join("echo-mcp");
    let server = pkg.join("bin/server.py");
    let changed = fs::read_to_string(&server)
        .unwrap()
        .replace(r#"+ ": " + str("#, r#"+ " (v2): " + str("#);
    fs::write(&server, changed).unwrap();
    install(
        &rig.paths,
        &pkg,
        InstallOptions {
            link: false,
            force: true,
            cli_version: "0.0.6".into(),
            reserved_commands: vec![],
            consent: Consent::Yes,
            extra: Default::default(),
        },
        &mut Vec::new(),
    )
    .unwrap()
    .unwrap();

    list(&rig.exec).await;
    let r = run(&rig, "echo", serde_json::json!({"text": "hi"})).await;
    assert!(r.content.contains("(v2): hi"), "{}", r.content);
}
