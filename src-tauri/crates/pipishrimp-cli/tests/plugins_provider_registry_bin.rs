//! A tool-provider plugin installed from a local `file://` registry through the real `pipishrimp`
//! binary: `plugin pack --index`, info, install by name, `plugin info`, a headless run that
//! calls the provider's tool against a local wiremock model, and the refusal of a package that
//! does not match its index entry. Temp dirs, fake key, no network.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../pipishrimp-plugins/tests/fixtures/echo-provider")
}

struct Env {
    cfg: tempfile::TempDir,
    data: tempfile::TempDir,
    work: tempfile::TempDir,
    reg: tempfile::TempDir,
}

fn env() -> Env {
    Env {
        cfg: tempfile::tempdir().unwrap(),
        data: tempfile::tempdir().unwrap(),
        work: tempfile::tempdir().unwrap(),
        reg: tempfile::tempdir().unwrap(),
    }
}

impl Env {
    fn index(&self) -> PathBuf {
        self.reg.path().join("index.json")
    }
    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_pipishrimp"));
        c.current_dir(self.work.path())
            .env("HOME", self.data.path())
            .env("PIPISHRIMP_CONFIG_DIR", self.cfg.path())
            .env("PIPI_SHRIMP_DATA_DIR", self.data.path())
            .env(
                "PIPISHRIMP_PLUGIN_INDEX",
                format!("file://{}", self.index().display()),
            )
            .env("OPENAI_API_KEY", "sk-fake")
            .env_remove("PIPISHRIMP_OFFLINE")
            .env_remove("PIPISHRIMP_ALLOW_INSECURE_PLUGIN_SOURCES")
            .env_remove("PIPISHRIMP_NO_PLUGINS")
            .env_remove("PIPISHRIMP_NO_CONTEXT_FILES")
            .env_remove("PIPISHRIMP_VERBOSE")
            .env_remove("PIPISHRIMP_QUIET")
            .env_remove("PIPISHRIMP_CORE_CMD")
            .stdin(Stdio::null());
        c
    }
    async fn run(&self, args: &[&str]) -> (i32, String, String) {
        let mut c = self.cmd();
        c.args(args);
        let o = c.output().await.unwrap();
        (
            o.status.code().unwrap(),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    }
    async fn pack_fixture(&self) {
        let f = fixture();
        let (code, o, e) = self
            .run(&[
                "plugin",
                "pack",
                f.to_str().unwrap(),
                "--out",
                self.reg.path().to_str().unwrap(),
                "--index",
                self.index().to_str().unwrap(),
            ])
            .await;
        assert_eq!(code, 0, "{o}\n{e}");
        // pack fills tool_providers and the rights from the manifest
        assert!(o.contains("\"tool_providers\""), "{o}");
        assert!(o.contains("\"provider_rights\""), "{o}");
    }
    fn provider_log(&self) -> String {
        std::fs::read_to_string(self.data.path().join("plugins/echo-provider/logs/main.log"))
            .unwrap_or_default()
    }
}

fn sse(lines: &[&str]) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(lines.iter().map(|l| format!("{l}\n\n")).collect::<String>())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pack_install_info_and_run_a_provider_plugin_from_a_registry() {
    let e = env();
    e.pack_fixture().await;
    let idx: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(e.index()).unwrap()).unwrap();
    let prov = &idx["plugins"][0]["versions"][0]["provides"];
    assert_eq!(prov["tool_providers"][0], "main");
    assert_eq!(prov["provider_rights"]["main"]["may_create_sessions"], true);
    assert_eq!(
        prov["provider_rights"]["main"]["max_permission_mode"],
        "ask"
    );

    // registry info shows the provider and its advertised rights before installing
    let (code, o, err) = e.run(&["plugin", "info", "echo-provider"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("tool provider: main (starts a background process; can start model sessions"),
        "{o}"
    );

    // without --yes and without a terminal the install is refused, nothing installed
    let (code, _, err) = e.run(&["plugin", "install", "echo-provider"]).await;
    assert_ne!(code, 0, "{err}");

    // install by name: full consent from the downloaded manifest
    let (code, o, err) = e
        .run(&["plugin", "install", "echo-provider", "--yes"])
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(o.contains("./bin/provider.py"), "{o}");
    assert!(o.contains("max permission mode: ask"), "{o}");
    assert!(
        o.contains("starts a background process on your machine"),
        "{o}"
    );

    let (code, o, err) = e.run(&["plugin", "info", "echo-provider"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(o.contains("provides: 1 tool provider"), "{o}");
    assert!(
        o.contains("tool provider: main -> ./bin/provider.py"),
        "{o}"
    );
    assert!(o.contains("max permission mode: ask"), "{o}");

    // headless run calls the provider's tool
    let server = MockServer::start().await;
    let call = r#"data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"echo-provider__echo","arguments":"{\"text\":\"ping\"}"}}]}}]}"#;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse(&[
            r#"data: {"id":"1","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"Calling."}}]}"#,
            call,
            r#"data: {"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
            "data: [DONE]",
        ]))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse(&[
            r#"data: {"id":"2","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"All done."}}]}"#,
            r#"data: {"id":"2","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":3}}"#,
            "data: [DONE]",
        ]))
        .mount(&server)
        .await;
    std::fs::write(
        e.cfg.path().join("config.toml"),
        format!(
            "provider = \"openai\"\nbase_url = \"{}/v1\"\nmodel = \"fake-model\"\n",
            server.uri()
        ),
    )
    .unwrap();
    let (code, _, err) = e.run(&["run", "use the echo tool"]).await;
    assert_eq!(code, 0, "{err}\n{}", e.provider_log());
    let bodies: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert_eq!(bodies.len(), 2, "{err}\n{}", e.provider_log());
    assert!(bodies[0].contains("echo-provider__echo"), "{}", bodies[0]);
    assert!(
        bodies[1].contains("hello from the manifest: ping"),
        "{}",
        bodies[1]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_package_whose_rights_differ_from_the_index_is_refused() {
    let e = env();
    e.pack_fixture().await;
    let mut idx: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(e.index()).unwrap()).unwrap();
    idx["plugins"][0]["versions"][0]["provides"]["provider_rights"]["main"]
        ["may_create_sessions"] = false.into();
    std::fs::write(e.index(), idx.to_string()).unwrap();
    let (code, _, err) = e
        .run(&["plugin", "install", "echo-provider", "--yes"])
        .await;
    assert_ne!(code, 0);
    assert!(
        err.contains("package mismatch") && err.contains("rights"),
        "{err}"
    );
    assert!(!e.data.path().join("plugins/echo-provider").exists());
}
