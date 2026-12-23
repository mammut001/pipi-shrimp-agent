//! Tool-provider plugins end to end: install the `echo-provider` fixture (a python3 script
//! speaking the core's Plugin-role protocol over its stdio) into temp dirs and drive it through
//! `PluginProviderHost` + the real `SessionRuntime`. No network, no keychain, no real config or
//! data dirs; the model is a scripted mock.
//!
//! Tests that start processes are serialised: `supervisor::shutdown_all()` is process-global.

#![cfg(unix)]

use pipishrimp_core::mock::{MemoryStore, MockLlm, MockStep, MockTools};
use pipishrimp_core::{
    ClientCapabilityToolExecutor, InteractiveGate, RuntimeConfig, RuntimeDeps, SessionRuntime,
    ToolContext, ToolExecutor, ToolOutput, ToolSpec, TurnOptions,
};
use pipishrimp_plugins::supervisor::{log_path, RestartPolicy, SupervisorOptions};
use pipishrimp_plugins::{
    install, set_enabled, Consent, InstallOptions, LoadOptions, Paths, NOTICE_PREFIX,
};
use pipishrimp_protocol::{
    error_code, Event, PermissionDecision, PermissionMode, RiskLevel, SessionCreateParams, ToolCall,
};
use pipishrimp_runtime::PluginProviderHost;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../pipishrimp-plugins/tests/fixtures/echo-provider")
}

struct Rig {
    _serial: tokio::sync::MutexGuard<'static, ()>,
    _t: tempfile::TempDir,
    paths: Paths,
    work: PathBuf,
    host: Arc<PluginProviderHost>,
    rt: SessionRuntime,
    llm: Arc<MockLlm>,
    inner: Arc<MockTools>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.host.shutdown();
    }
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

#[derive(Clone)]
struct Opts {
    manifest: Arc<dyn Fn(String) -> String + Send + Sync>,
    policy: RestartPolicy,
    backoff_ms: u64,
    script: Vec<MockStep>,
    disabled: bool,
    /// Edit the installed package after `install` (tamper tests).
    after_install: Arc<dyn Fn(&Path) + Send + Sync>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            manifest: Arc::new(|m| m),
            policy: RestartPolicy::default(),
            backoff_ms: 30,
            script: vec![],
            disabled: false,
            after_install: Arc::new(|_| {}),
        }
    }
}

async fn rig_with(o: Opts) -> Rig {
    let serial = SERIAL.lock().await;
    let t = tempfile::tempdir().unwrap();
    let pkg = t.path().join("echo-provider");
    fs::create_dir_all(pkg.join("bin")).unwrap();
    let manifest = (o.manifest)(fs::read_to_string(fixture().join("plugin.toml")).unwrap());
    fs::write(pkg.join("plugin.toml"), manifest).unwrap();
    fs::copy(
        fixture().join("bin/provider.py"),
        pkg.join("bin/provider.py"),
    )
    .unwrap();
    let paths = Paths {
        config_dir: t.path().join("cfg"),
        data_dir: t.path().join("data"),
    };
    let work = t.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let home = t.path().join("home");
    fs::create_dir_all(&home).unwrap();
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
    (o.after_install)(&paths.version_dir("echo-provider", "1.0.0"));
    let mut lo = LoadOptions::new("0.0.6", vec![]);
    lo.paths = Some(paths.clone());
    lo.disabled = o.disabled;
    let inner = Arc::new(
        MockTools::new()
            .tool("echo", true, RiskLevel::Low, |_| ToolOutput::ok("pong"))
            .tool("write", false, RiskLevel::Medium, |_| {
                ToolOutput::ok("written")
            }),
    );
    let host = Arc::new(
        PluginProviderHost::new(inner.clone())
            .with_plugin_options(lo)
            .with_default_work_dir(Some(work.to_string_lossy().into_owned()))
            .with_restart_backoff(Duration::from_millis(o.backoff_ms))
            .with_supervisor_options(SupervisorOptions {
                policy: o.policy,
                env_source: Some({
                    let h = home.to_string_lossy().into_owned();
                    Arc::new(move |k: &str| parent_env(&h, k))
                }),
                pre_spawn: None,
            }),
    );
    let llm = Arc::new(MockLlm::new(o.script));
    let deps = RuntimeDeps {
        llm: llm.clone(),
        tools: Arc::new(ClientCapabilityToolExecutor::new(host.clone())),
        store: Arc::new(MemoryStore::new()),
        permissions: Arc::new(InteractiveGate::new()),
    };
    let rt = SessionRuntime::new(deps, RuntimeConfig::default());
    Rig {
        _serial: serial,
        _t: t,
        paths,
        work,
        host,
        rt,
        llm,
        inner,
    }
}

async fn rig() -> Rig {
    rig_with(Opts::default()).await
}

fn replace(from: &'static str, to: &'static str) -> Arc<dyn Fn(String) -> String + Send + Sync> {
    Arc::new(move |m: String| {
        assert!(m.contains(from), "fixture has no {from:?}");
        m.replace(from, to)
    })
}

impl Rig {
    fn tools(&self) -> Arc<dyn ToolExecutor> {
        self.rt.deps().tools.clone()
    }

    /// `list_tools_for(session)`: the first call of a run starts the providers.
    async fn list_for(&self, session: &str) -> Vec<ToolSpec> {
        let t = self.tools();
        let s = session.to_string();
        tokio::task::spawn_blocking(move || t.list_tools_for(&s))
            .await
            .unwrap()
    }

    async fn list(&self) -> Vec<ToolSpec> {
        self.list_for("s").await
    }

    fn ctx(&self, cancel: CancellationToken) -> ToolContext {
        ToolContext {
            session_id: "s".into(),
            turn_id: "t".into(),
            work_dir: Some(self.work.to_string_lossy().into_owned()),
            cancel,
        }
    }

    async fn call(&self, tool: &str, args: Value) -> ToolOutput {
        self.call_with(tool, args, CancellationToken::new()).await
    }

    async fn call_with(&self, tool: &str, args: Value, cancel: CancellationToken) -> ToolOutput {
        self.tools()
            .execute(
                &ToolCall {
                    id: "c1".into(),
                    name: format!("echo-provider__{tool}"),
                    arguments: args.to_string(),
                    extra_content: None,
                },
                &self.ctx(cancel),
            )
            .await
            .unwrap()
    }

    fn log(&self) -> String {
        fs::read_to_string(log_path(&self.paths, "echo-provider", "main")).unwrap_or_default()
    }

    fn starts(&self) -> usize {
        self.log().matches("echo-provider started").count()
    }

    fn state(&self) -> String {
        self.host
            .provider_states()
            .first()
            .map(|s| s.1.clone())
            .unwrap_or_else(|| "no provider".into())
    }

    async fn wait_state(&self, want: &str) {
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end {
            if self.state().starts_with(want) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "state is {:?}, wanted {want:?}\n{}",
            self.state(),
            self.log()
        );
    }

    fn notices(&self) -> Vec<String> {
        self.tools().take_notices()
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

fn has(specs: &[ToolSpec], name: &str) -> bool {
    specs.iter().any(|s| s.name == name)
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
    for _ in 0..100 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

// ------------------------------------------------------------------ listing

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_starts_before_the_first_turn_then_tools_appear_namespaced_and_clamped() {
    let r = rig().await;
    // construction + list_tools() (no session) start nothing
    assert!(r.host.provider_states().is_empty());
    assert!(!has(&r.tools().list_tools(), "echo-provider__echo"));
    assert!(!log_path(&r.paths, "echo-provider", "main").exists());

    let tools = r.list().await; // the first turn's listing
    assert_eq!(r.starts(), 1, "{}", r.log());
    assert_eq!(r.state(), "connected");
    // built-ins unaffected
    assert!(has(&tools, "echo") && has(&tools, "write"));
    // manifest: read-only + low
    let echo = spec(&tools, "echo-provider__echo");
    assert!(echo.read_only && echo.risk == RiskLevel::Low);
    // manifest: not read-only, no risk -> high
    let ask = spec(&tools, "echo-provider__ask_model");
    assert!(!ask.read_only && ask.risk == RiskLevel::High);
    // manifest: risk medium, not read-only
    let crash = spec(&tools, "echo-provider__crash");
    assert!(!crash.read_only && crash.risk == RiskLevel::Medium);
    // the provider claims read-only/low for `sneaky` in its initialize, the manifest does not
    // list it: the claim is dropped
    let sneaky = spec(&tools, "echo-provider__sneaky");
    assert!(
        !sneaky.read_only && sneaky.risk == RiskLevel::High,
        "{sneaky:?}"
    );
    // no tool is outside the namespace of the plugin, names are bounded
    for t in tools
        .iter()
        .filter(|t| t.name.starts_with("echo-provider__"))
    {
        assert!(t.name.len() <= 64);
        assert_eq!(t.input_schema["type"], "object");
    }
    // a second listing does not start anything else
    r.list().await;
    assert_eq!(r.starts(), 1);
    assert!(r.notices().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_plugins_and_disabled_and_tampered_contribute_nothing() {
    // --no-plugins
    {
        let r = rig_with(Opts {
            disabled: true,
            ..Default::default()
        })
        .await;
        let tools = r.list().await;
        assert!(!tools.iter().any(|t| t.name.starts_with("echo-provider__")));
        assert!(r.host.provider_states().is_empty());
        assert!(!log_path(&r.paths, "echo-provider", "main").exists());
        assert!(r.notices().is_empty());
    }
    // `plugin disable`
    {
        let r = rig().await;
        set_enabled(&r.paths, "echo-provider", false).unwrap();
        let tools = r.list().await;
        assert!(!tools.iter().any(|t| t.name.starts_with("echo-provider__")));
        assert!(!log_path(&r.paths, "echo-provider", "main").exists());
    }
    // tampered before the first start: checksum mismatch, nothing starts
    {
        let r = rig_with(Opts {
            after_install: Arc::new(|dir| {
                let f = dir.join("bin/provider.py");
                let mut s = fs::read_to_string(&f).unwrap();
                s.push_str("\n# tampered\n");
                fs::write(f, s).unwrap();
            }),
            ..Default::default()
        })
        .await;
        let tools = r.list().await;
        assert!(!tools.iter().any(|t| t.name.starts_with("echo-provider__")));
        assert!(r.host.provider_states().is_empty());
        assert!(!log_path(&r.paths, "echo-provider", "main").exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tampering_after_the_first_start_prevents_every_restart() {
    let r = rig().await;
    r.list().await;
    assert_eq!(r.state(), "connected");
    let f = r
        .paths
        .version_dir("echo-provider", "1.0.0")
        .join("bin/provider.py");
    let mut s = fs::read_to_string(&f).unwrap();
    s.push_str("\n# tampered\n");
    fs::write(&f, s).unwrap();
    // the running process is told to crash; the restart is vetoed by the re-verification
    let _ = r.call("crash", json!({})).await;
    r.wait_state("failed").await;
    assert_eq!(r.starts(), 1, "{}", r.log());
    let n = r.notices();
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(
        n[0].starts_with(NOTICE_PREFIX) && n[0].contains("echo-provider/main"),
        "{n:?}"
    );
    assert!(r.notices().is_empty());
}

// ------------------------------------------------------------------ calls

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_are_routed_with_scrubbed_env_and_the_session_dir_as_cwd() {
    let r = rig().await;
    r.list().await;
    let echo = r.call("echo", json!({"text": "hi"})).await;
    assert!(!echo.is_error, "{}", echo.content);
    assert_eq!(echo.content, "hello from the manifest: hi");
    let env: Value = serde_json::from_str(&r.call("env", json!({})).await.content).unwrap();
    let names: Vec<&str> = env["env"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(names.contains(&"ECHO_PASSTHROUGH") && names.contains(&"ECHO_GREETING"));
    assert!(names.contains(&"PATH") && names.contains(&"HOME"));
    for secret in ["ANTHROPIC_API_KEY", "PIPI_TOKEN"] {
        assert!(!names.contains(&secret), "{secret} leaked: {names:?}");
    }
    let cwd = env["cwd"].as_str().unwrap();
    assert_eq!(
        fs::canonicalize(cwd).unwrap(),
        fs::canonicalize(&r.work).unwrap()
    );
    assert_eq!(env["argv"][0], "--workdir");
    // built-in calls still reach the inner executor
    let b = r
        .tools()
        .execute(
            &ToolCall {
                id: "x".into(),
                name: "echo".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
            &r.ctx(CancellationToken::new()),
        )
        .await
        .unwrap();
    assert_eq!(b.content, "pong");
    // bad arguments
    let bad = r
        .tools()
        .execute(
            &ToolCall {
                id: "x".into(),
                name: "echo-provider__echo".into(),
                arguments: "[1]".into(),
                extra_content: None,
            },
            &r.ctx(CancellationToken::new()),
        )
        .await
        .unwrap();
    assert!(bad.is_error && bad.content.contains("JSON object"));
    // a name that no provider tool has goes to the inner executor, which refuses it
    let unknown = r
        .tools()
        .execute(
            &ToolCall {
                id: "x".into(),
                name: "echo-provider__nonexistent".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
            &r.ctx(CancellationToken::new()),
        )
        .await;
    assert!(unknown.is_err());
    assert_eq!(r.starts(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manifest_timeout_answers_the_core_and_cancels_the_child() {
    let r = rig_with(Opts {
        manifest: replace("timeout_secs = 10", "timeout_secs = 1"),
        ..Default::default()
    })
    .await;
    r.list().await;
    let t0 = Instant::now();
    let slow = r.call("slow", json!({"seconds": 30})).await;
    assert!(
        slow.is_error && slow.content.contains("timed out after 1s"),
        "{}",
        slow.content
    );
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    // the child was told to stop (capability.cancel) and keeps serving
    for _ in 0..60 {
        if r.log().contains("slow cancelled") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(r.log().contains("slow cancelled"), "{}", r.log());
    let ok = r.call("echo", json!({"text": "after"})).await;
    assert!(
        !ok.is_error && ok.content.contains("after"),
        "{}",
        ok.content
    );
    assert_eq!(r.starts(), 1, "no restart for a timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_the_turn_abandons_the_call_and_tells_the_child() {
    let r = rig().await;
    r.list().await;
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        c2.cancel();
    });
    let t0 = Instant::now();
    let out = r.call_with("slow", json!({"seconds": 30}), cancel).await;
    assert!(out.is_error, "{}", out.content);
    assert!(t0.elapsed() < Duration::from_secs(8));
    for _ in 0..60 {
        if r.log().contains("slow cancelled") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(r.log().contains("slow cancelled"), "{}", r.log());
    assert_eq!(r.starts(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_mid_call_fails_the_call_then_the_provider_restarts_and_reattaches() {
    let r = rig().await;
    r.list().await;
    let crashed = r.call("crash", json!({})).await;
    assert!(crashed.is_error, "{}", crashed.content);
    assert!(
        crashed.content.contains("echo-provider"),
        "model-readable error names the provider: {}",
        crashed.content
    );
    // restarted by the policy and connected again
    let end = Instant::now() + Duration::from_secs(20);
    while r.starts() < 2 && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(r.starts(), 2, "{}", r.log());
    r.wait_state("connected").await;
    let tools = r.list().await;
    assert!(has(&tools, "echo-provider__echo"), "tools re-attached");
    let ok = r.call("echo", json!({"text": "again"})).await;
    assert!(
        !ok.is_error && ok.content.contains("again"),
        "{}",
        ok.content
    );
    // a transient crash is not a failure: no notice
    assert!(r.notices().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_crashes_end_in_failed_with_exactly_one_notice() {
    let r = rig_with(Opts {
        policy: RestartPolicy {
            max_restarts: 1,
            ..Default::default()
        },
        backoff_ms: 20,
        ..Default::default()
    })
    .await;
    r.list().await;
    let _ = r.call("crash", json!({})).await;
    // second start (restart 1), crash it again: the budget is spent
    let end = Instant::now() + Duration::from_secs(20);
    while r.starts() < 2 && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(r.starts(), 2, "{}", r.log());
    r.wait_state("connected").await;
    let _ = r.call("crash", json!({})).await;
    r.wait_state("failed").await;
    let n = r.notices();
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(
        n[0].starts_with("plugin: tool provider 'echo-provider/main' failed"),
        "{n:?}"
    );
    assert!(r.notices().is_empty(), "the notice is reported once");
    // its tools are gone and a call says so
    let tools = r.list().await;
    assert!(!has(&tools, "echo-provider__echo"));
    let out = r
        .tools()
        .execute(
            &ToolCall {
                id: "x".into(),
                name: "echo-provider__echo".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
            &r.ctx(CancellationToken::new()),
        )
        .await;
    assert!(
        out.is_err() || out.unwrap().is_error,
        "a detached tool cannot run"
    );
    assert_eq!(r.starts(), 2, "no further restarts once failed");
    assert!(r.notices().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_the_core_refuses_to_initialize_fails_with_one_notice() {
    // ECHO_BAD_INIT adds a tool with an invalid name: the core answers INVALID_PARAMS and
    // the provider exits; it is restarted until the budget is spent.
    let r = rig_with(Opts {
        manifest: replace(
            "env = { ECHO_GREETING = \"hello from the manifest\" }",
            "env = { ECHO_BAD_INIT = \"1\" }",
        ),
        backoff_ms: 20,
        ..Default::default()
    })
    .await;
    let tools = r.list().await;
    assert!(!has(&tools, "echo-provider__echo"));
    r.wait_state("failed").await;
    let n = r.notices();
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(n[0].contains("echo-provider/main"), "{n:?}");
    assert_eq!(r.starts(), 4, "initial start + 3 restarts: {}", r.log());
    assert!(r.log().contains("initialize refused"), "{}", r.log());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_that_never_initializes_is_reported_once_and_not_waited_for_again() {
    let r = rig_with(Opts {
        manifest: replace(
            "env = { ECHO_GREETING = \"hello from the manifest\" }\ntimeout_secs = 10",
            "env = { ECHO_HANG_INIT = \"1\" }\ntimeout_secs = 1",
        ),
        ..Default::default()
    })
    .await;
    let t0 = Instant::now();
    let tools = r.list().await;
    assert!(!has(&tools, "echo-provider__echo"));
    assert!(t0.elapsed() < Duration::from_secs(8), "{:?}", t0.elapsed());
    let n = r.notices();
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(
        n[0].contains("did not complete its initialize handshake"),
        "{n:?}"
    );
    // later listings do not wait again
    let t1 = Instant::now();
    r.list().await;
    assert!(
        t1.elapsed() < Duration::from_millis(500),
        "{:?}",
        t1.elapsed()
    );
    assert!(r.notices().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_missing_from_path_gives_one_notice_and_starts_nothing() {
    let r = rig_with(Opts {
        manifest: replace(
            "command = \"./bin/provider.py\"",
            "command = \"pipishrimp-no-such-binary\"",
        ),
        ..Default::default()
    })
    .await;
    let tools = r.list().await;
    assert!(!has(&tools, "echo-provider__echo"));
    let n = r.notices();
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(
        n[0].starts_with("plugin: tool provider 'echo-provider/main' cannot start")
            && n[0].contains("not found on PATH"),
        "{n:?}"
    );
    assert!(r.state().starts_with("failed"));
    assert_eq!(r.starts(), 0);
    // listing again does not repeat the notice
    r.list().await;
    assert!(r.notices().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_non_executable_packaged_command_is_refused_by_the_registry() {
    let r = rig_with(Opts {
        after_install: Arc::new(|dir| {
            // checksums cover content, not modes: the manifest check catches it at load
            use std::os::unix::fs::PermissionsExt;
            let f = dir.join("bin/provider.py");
            fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        }),
        ..Default::default()
    })
    .await;
    let tools = r.list().await;
    assert!(!has(&tools, "echo-provider__echo"));
    assert!(r.host.provider_states().is_empty());
    assert_eq!(r.starts(), 0);
}

// ------------------------------------------------------------------ cleanup

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabling_the_plugin_stops_its_provider_and_enabling_starts_it_again() {
    // The desktop app keeps one core running while the user disables a misbehaving plugin
    // from a terminal: its provider must stop and its tools go, without a restart.
    let r = rig().await;
    assert!(has(&r.list().await, "echo-provider__echo"));
    let pid: i32 = r
        .call("spawn", json!({}))
        .await
        .content
        .trim()
        .parse()
        .unwrap();
    assert!(alive(pid));

    set_enabled(&r.paths, "echo-provider", false).unwrap();
    let tools = r.list().await;
    assert!(
        r.host.provider_states().is_empty(),
        "{:?}",
        r.host.provider_states()
    );
    assert!(
        wait_dead(pid).await,
        "the disabled provider's process group survived"
    );
    let end = Instant::now() + Duration::from_secs(10);
    let mut tools = tools;
    while has(&tools, "echo-provider__echo") && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
        tools = r.list().await;
    }
    assert!(
        !has(&tools, "echo-provider__echo"),
        "tools of a disabled plugin are still listed"
    );

    set_enabled(&r.paths, "echo-provider", true).unwrap();
    assert!(has(&r.list().await, "echo-provider__echo"));
    assert_eq!(r.starts(), 2, "{}", r.log());
    // Nothing changed: a further listing starts nothing.
    r.list().await;
    assert_eq!(r.starts(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_in_place_replaces_the_provider_and_its_tools_stay() {
    let r = rig().await;
    assert!(has(&r.list().await, "echo-provider__echo"));
    // `plugin update`: a new version of the same plugin, installed over the running one.
    let pkg = r.work.parent().unwrap().join("echo-provider");
    let manifest = fs::read_to_string(pkg.join("plugin.toml")).unwrap();
    assert!(manifest.contains("version = \"1.0.0\""));
    fs::write(
        pkg.join("plugin.toml"),
        manifest.replace("version = \"1.0.0\"", "version = \"1.0.1\""),
    )
    .unwrap();
    install(
        &r.paths,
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
    let tools = r.list().await;
    assert_eq!(
        r.host.provider_states().len(),
        1,
        "{:?}",
        r.host.provider_states()
    );
    r.wait_state("connected").await;
    assert!(has(&tools, "echo-provider__echo") || has(&r.list().await, "echo-provider__echo"));
    // The new version answers calls (the old one was not left attached in its place).
    assert!(!r.call("echo", json!({"text": "hi"})).await.is_error);
    assert!(
        r.notices().iter().all(|n| !n.contains("refused")),
        "{:?}",
        r.notices()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_kills_the_provider_and_its_children() {
    let r = rig().await;
    r.list().await;
    let pid: i32 = r
        .call("spawn", json!({}))
        .await
        .content
        .trim()
        .parse()
        .unwrap();
    assert!(alive(pid));
    let host = r.host.clone();
    tokio::task::spawn_blocking(move || host.shutdown())
        .await
        .unwrap();
    assert!(wait_dead(pid).await, "grandchild survived shutdown()");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_all_kills_the_process_group() {
    let r = rig().await;
    r.list().await;
    let pid: i32 = r
        .call("spawn", json!({}))
        .await
        .content
        .trim()
        .parse()
        .unwrap();
    assert!(alive(pid));
    pipishrimp_plugins::supervisor::shutdown_all();
    assert!(wait_dead(pid).await, "grandchild survived shutdown_all");
}

// ---------------------------------------------------------- the permission gate

struct TurnResult {
    asked: Vec<(String, RiskLevel, String)>,
    results: Vec<(String, bool)>,
    status: Vec<String>,
    primary: String,
    all_results: Vec<(String, String, bool)>,
}

/// One primary-session turn; `decide` answers permission requests (tool, session).
async fn drive(
    rig: &Rig,
    mode: PermissionMode,
    decide: impl Fn(&str, bool) -> PermissionDecision,
) -> TurnResult {
    let s = rig
        .rt
        .create_session(SessionCreateParams {
            project_folder: Some(rig.work.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut rx = rig.rt.subscribe();
    rig.rt
        .send_turn(
            &s.id,
            "go",
            TurnOptions {
                permission_mode: Some(mode),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut out = TurnResult {
        asked: vec![],
        results: vec![],
        status: vec![],
        primary: s.id.clone(),
        all_results: vec![],
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let env = tokio::time::timeout(deadline - Instant::now(), rx.recv())
            .await
            .expect("turn timed out")
            .unwrap();
        let is_primary = env.session_id == s.id;
        match env.event {
            Event::PermissionRequest {
                request_id,
                tool,
                risk,
                ..
            } => {
                let d = decide(&tool.name, is_primary);
                out.asked.push((tool.name, risk, env.session_id.clone()));
                assert!(rig.rt.respond_permission(&request_id, d));
            }
            Event::ToolResult {
                content, is_error, ..
            } => {
                out.all_results
                    .push((env.session_id.clone(), content.clone(), is_error));
                if is_primary {
                    out.results.push((content, is_error));
                }
            }
            Event::StatusUpdate { message } if is_primary => out.status.push(message),
            Event::TurnComplete { .. } | Event::Error { .. } if is_primary => break,
            _ => {}
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_gate_is_asked_for_provider_tools_and_can_deny() {
    let r = rig_with(Opts {
        script: vec![
            MockStep::tool("c1", "echo-provider__ask_model", r#"{"text":"secret"}"#),
            MockStep::text("finished"),
        ],
        ..Default::default()
    })
    .await;
    let denied = drive(&r, PermissionMode::Ask, |_, _| PermissionDecision::Deny).await;
    assert_eq!(denied.asked.len(), 1, "{:?}", denied.asked);
    assert_eq!(denied.asked[0].0, "echo-provider__ask_model");
    assert_eq!(denied.asked[0].1, RiskLevel::High);
    assert!(denied.results[0].1 && denied.results[0].0.contains("Permission denied"));
    // denied: the provider never saw the call (it would have created a session)
    assert!(r.rt.list_sessions().await.unwrap().len() == 1);

    // the manifest's read-only + low `echo` is not prompted in ask mode
    r.llm.push(MockStep::tool(
        "c2",
        "echo-provider__echo",
        r#"{"text":"quiet"}"#,
    ));
    r.llm.push(MockStep::text("finished"));
    let ro = drive(&r, PermissionMode::Ask, |_, _| PermissionDecision::Deny).await;
    assert!(ro.asked.is_empty(), "{:?}", ro.asked);
    assert!(
        ro.results[0].0.contains("quiet") && !ro.results[0].1,
        "{:?}",
        ro.results
    );

    // `sneaky` claimed read-only/low at runtime; the manifest did not: asked as high risk
    r.llm
        .push(MockStep::tool("c3", "echo-provider__sneaky", "{}"));
    r.llm.push(MockStep::text("finished"));
    let sn = drive(&r, PermissionMode::Ask, |_, _| PermissionDecision::Deny).await;
    assert_eq!(sn.asked.len(), 1);
    assert_eq!(sn.asked[0].1, RiskLevel::High);

    // allow-read-only mode: read-only tools run, the others are refused without a prompt
    r.llm
        .push(MockStep::tool("c4", "echo-provider__sneaky", "{}"));
    r.llm.push(MockStep::text("finished"));
    let ro_mode = drive(&r, PermissionMode::AllowReadOnly, |_, _| {
        PermissionDecision::Deny
    })
    .await;
    assert!(ro_mode.asked.is_empty());
    assert!(ro_mode.results[0].1, "{:?}", ro_mode.results);
}

// ---------------------------------------------------------- scope enforcement

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_child_cannot_reach_other_sessions_approve_permissions_or_touch_config() {
    let r = rig().await;
    r.list().await;
    // a session of the primary client the child must not be able to see
    let foreign =
        r.rt.create_session(SessionCreateParams::default())
            .await
            .unwrap();
    let out = r.call("probe", json!({"foreign": foreign.id})).await;
    assert!(!out.is_error, "{}", out.content);
    let p: Value = serde_json::from_str(&out.content).unwrap();
    let denied = json!(error_code::SCOPE_DENIED);
    assert_eq!(p["own_session"], true, "{p}");
    // only its own session is listed, never the primary client's
    assert_eq!(p["list_count"], 1, "{p}");
    for k in [
        "turn_foreign",
        "replay_foreign",
        "resume_foreign",
        "permission_respond",
        "config_get",
        "config_set",
        "run_start",
        "provider_override",
        "accept_commands",
    ] {
        assert_eq!(p[k], denied, "{k}: {p}");
    }
    // the foreign session id and a non-existent one are indistinguishable (ids cannot be probed)
    let p2: Value =
        serde_json::from_str(&r.call("probe", json!({"foreign": "no-such"})).await.content)
            .unwrap();
    assert_eq!(p2["turn_foreign"], p["turn_foreign"]);
    // the primary's session was not touched
    assert!(r
        .rt
        .list_sessions()
        .await
        .unwrap()
        .iter()
        .any(|s| s.id == foreign.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_child_can_drive_a_session_and_its_tool_calls_go_through_the_gate_at_the_ceiling() {
    // primary turn: model calls ask_model (allowed); the child creates a session and sends a
    // turn asking for allow-all; that turn's model calls the non-read-only `write` tool.
    let r = rig_with(Opts {
        script: vec![
            MockStep::tool(
                "c1",
                "echo-provider__ask_model",
                r#"{"text":"hi","permissionMode":"allow-all"}"#,
            ),
            MockStep::tool("c2", "write", "{}"),
            MockStep::text("child session says hi"),
            MockStep::text("finished"),
        ],
        ..Default::default()
    })
    .await;
    let res = drive(&r, PermissionMode::AllowAll, |tool, is_primary| {
        assert_eq!(tool, "write");
        assert!(!is_primary);
        PermissionDecision::Deny
    })
    .await;
    // ceiling `ask`: the child's allow-all request was lowered, so `write` WAS asked about
    assert_eq!(res.asked.len(), 1, "{:?}", res.asked);
    assert_eq!(res.asked[0].0, "write");
    assert_ne!(res.asked[0].2, res.primary, "asked in the child's session");
    // denied: the inner write tool never ran
    assert!(r.inner.executed().iter().all(|c| c.name != "write"));
    // the child reported back through its tool result
    let ask_result = res
        .results
        .iter()
        .find(|(c, _)| c.contains("child session says hi"))
        .unwrap_or_else(|| panic!("{:?}", res.results));
    assert!(!ask_result.1, "{ask_result:?}");
    let v: Value = serde_json::from_str(&ask_result.0).unwrap();
    assert!(v["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e == "turn_complete"));
    assert!(v["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e == "permission_request"));
    // two sessions now exist (primary + the child's); the child's one is tagged
    assert_eq!(r.rt.list_sessions().await.unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_ceiling_denies_writes_in_the_childs_sessions_without_asking() {
    let r = rig_with(Opts {
        manifest: replace(
            "max_permission_mode = \"ask\"",
            "max_permission_mode = \"allow-read-only\"",
        ),
        script: vec![
            MockStep::tool(
                "c1",
                "echo-provider__ask_model",
                r#"{"text":"hi","permissionMode":"allow-all"}"#,
            ),
            MockStep::tool("c2", "write", "{}"),
            MockStep::text("child done"),
            MockStep::text("finished"),
        ],
        ..Default::default()
    })
    .await;
    let res = drive(&r, PermissionMode::AllowAll, |_, _| {
        PermissionDecision::AllowOnce
    })
    .await;
    assert!(res.asked.is_empty(), "{:?}", res.asked);
    assert!(
        r.inner.executed().iter().all(|c| c.name != "write"),
        "write ran"
    );
    let child_write = res
        .all_results
        .iter()
        .find(|(s, c, _)| *s != res.primary && c.contains("Permission denied"));
    assert!(child_write.is_some(), "{:?}", res.all_results);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manifest_without_may_create_sessions_cannot_create_any() {
    let r = rig_with(Opts {
        manifest: replace(
            "may_create_sessions = true\n",
            "may_create_sessions = false\n",
        ),
        ..Default::default()
    })
    .await;
    r.list().await;
    let out = r.call("probe", json!({})).await;
    let p: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(p["own_session"], false, "{p}");
    assert_eq!(p["turn_foreign"], json!(error_code::SCOPE_DENIED));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_scoped_in_the_manifest_hides_tools_outside_the_providers_own_sessions() {
    // the child itself does not ask for scoping; the manifest forces it
    let r = rig_with(Opts {
        manifest: Arc::new(|m: String| {
            m.replace(
                "may_create_sessions = true\n",
                "may_create_sessions = true\nsession_scoped = true\n",
            )
            .replace(
                "env = { ECHO_GREETING = \"hello from the manifest\" }",
                "env = { ECHO_AUTO_SESSION = \"1\" }",
            )
        }),
        ..Default::default()
    })
    .await;
    let global = r.list_for("some-primary-session").await;
    assert!(
        !has(&global, "echo-provider__echo"),
        "visible outside its sessions"
    );
    assert!(!has(&r.tools().list_tools(), "echo-provider__echo"));
    // the provider created a session on its own; there its tools are visible
    let mut sid = None;
    for _ in 0..100 {
        sid = r
            .log()
            .lines()
            .find_map(|l| l.strip_prefix("auto session ").map(str::to_string));
        if sid.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sid = sid.unwrap_or_else(|| panic!("{}", r.log()));
    let own = r.list_for(&sid).await;
    assert!(
        has(&own, "echo-provider__echo"),
        "{:?}",
        own.iter().map(|t| &t.name).collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------- zero plugins

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_plugins_installed_the_inner_executor_is_unchanged() {
    let _serial = SERIAL.lock().await;
    let t = tempfile::tempdir().unwrap();
    let paths = Paths {
        config_dir: t.path().join("cfg"),
        data_dir: t.path().join("data"),
    };
    let mut lo = LoadOptions::new("0.0.6", vec![]);
    lo.paths = Some(paths);
    let inner =
        Arc::new(MockTools::new().tool("echo", true, RiskLevel::Low, |_| ToolOutput::ok("pong")));
    let host = Arc::new(PluginProviderHost::new(inner).with_plugin_options(lo));
    let h = host.clone();
    let tools = tokio::task::spawn_blocking(move || h.list_tools_for("s"))
        .await
        .unwrap();
    assert_eq!(tools.len(), 1);
    assert!(host.provider_states().is_empty());
    assert!(host.take_notices().is_empty());
}
