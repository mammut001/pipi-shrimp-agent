//! Registry plugin flows through the real `pipishrimp` binary against a local `file://` registry:
//! pack, search, info, install, update (identical / changed permissions), rollback, offline.
//! Temp config/data dirs, fake key, no network, no keychain.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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
        out(c).await
    }
    /// Write a plugin source dir and publish it into the registry with `plugin pack --index`.
    async fn publish(&self, name: &str, version: &str, network: &[&str]) -> PathBuf {
        let d = self.work.path().join(format!("src-{name}-{version}"));
        std::fs::create_dir_all(d.join("commands")).unwrap();
        std::fs::write(
            d.join("commands/hello.md"),
            format!("Hello from {name} {version}: {{{{args}}}}"),
        )
        .unwrap();
        let net = network
            .iter()
            .map(|n| format!("\"{n}\""))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            d.join("plugin.toml"),
            format!(
                "[plugin]\nname = \"{name}\"\nversion = \"{version}\"\ndescription = \"the {name} plugin\"\n\
                 [compat]\npipishrimp = \">=0.0.1\"\nprotocol = 1\n\
                 [[commands]]\nname = \"hello\"\nfile = \"commands/hello.md\"\n\
                 [permissions]\nnetwork = [{net}]\n"
            ),
        )
        .unwrap();
        let (code, o, e) = self
            .run(&[
                "plugin",
                "pack",
                d.to_str().unwrap(),
                "--out",
                self.reg.path().to_str().unwrap(),
                "--index",
                self.index().to_str().unwrap(),
            ])
            .await;
        assert_eq!(code, 0, "{o}\n{e}");
        self.reg.path().join(format!("{name}-{version}.tar.gz"))
    }
    fn installed_version(&self, name: &str) -> Option<String> {
        let t = std::fs::read_to_string(self.cfg.path().join("plugins.toml")).ok()?;
        let v: toml::Value = toml::from_str(&t).ok()?;
        v["plugins"][name]["version"].as_str().map(String::from)
    }
}

async fn out(mut c: Command) -> (i32, String, String) {
    let o = c.output().await.unwrap();
    (
        o.status.code().unwrap(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[tokio::test]
async fn search_info_install_and_list_from_a_local_registry() {
    let e = env();
    e.publish("alpha", "1.0.0", &[]).await;
    e.publish("beta", "0.2.0", &["api.example.com"]).await;

    let (code, o, err) = e.run(&["plugin", "search"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        o.contains("NAME")
            && o.contains("alpha")
            && o.contains("beta")
            && o.contains("the beta plugin"),
        "{o}"
    );
    let (_, o, _) = e.run(&["plugin", "search", "BET"]).await;
    assert!(o.contains("beta") && !o.contains("alpha"), "{o}");
    let (code, o, _) = e.run(&["plugin", "search", "zzz"]).await;
    assert_eq!(code, 0);
    assert!(o.contains("no plugins match"), "{o}");

    // info for a registry-only plugin
    let (code, o, err) = e.run(&["plugin", "info", "beta"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        o.contains("0.2.0")
            && o.contains("compatible")
            && o.contains("/hello")
            && o.contains("api.example.com")
            && o.contains("installed: no"),
        "{o}"
    );
    let (code, _, err) = e.run(&["plugin", "info", "nosuch"]).await;
    assert_eq!(code, 1);
    assert!(
        err.contains("neither installed nor in the registry"),
        "{err}"
    );

    // install: refuses to ask on a non-interactive stdin, writes nothing
    let (code, o, err) = e.run(&["plugin", "install", "beta"]).await;
    assert_eq!(code, 2, "{o}\n{err}");
    assert!(
        o.contains("api.example.com") && o.contains("sha256 verified") && err.contains("--yes"),
        "{o}\n{err}"
    );
    assert!(e.installed_version("beta").is_none());
    assert!(!e.data.path().join("plugins/beta").exists());

    let (code, o, err) = e.run(&["plugin", "install", "beta", "--yes"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(o.contains("installed beta 0.2.0"), "{o}");
    let (_, o, _) = e.run(&["plugin", "list"]).await;
    assert!(o.contains("beta") && o.contains("registry:"), "{o}");
    let (_, o, _) = e.run(&["plugin", "search"]).await;
    let beta = o.lines().find(|l| l.starts_with("beta")).unwrap();
    assert!(
        beta.contains("0.2.0"),
        "installed column shows the version: {o}"
    );
    let (code, o, _) = e.run(&["plugin", "info", "beta"]).await;
    assert_eq!(code, 0);
    assert!(
        o.contains("registry") && o.contains("installed: yes"),
        "{o}"
    );

    // same version again, unknown name, bad version, odd source
    let (code, _, err) = e.run(&["plugin", "install", "beta", "--yes"]).await;
    assert_eq!(code, 1);
    assert!(err.contains("already installed"), "{err}");
    let (code, _, err) = e.run(&["plugin", "install", "nosuch", "--yes"]).await;
    assert_eq!(code, 1);
    assert!(err.contains("not in the registry"), "{err}");
    let (code, _, err) = e.run(&["plugin", "install", "alpha@9.9.9", "--yes"]).await;
    assert_eq!(code, 1);
    assert!(err.contains("no version 9.9.9"), "{err}");
    let (code, _, err) = e.run(&["plugin", "install", "Not A Name!", "--yes"]).await;
    assert_eq!(code, 2);
    assert!(err.contains("not a directory"), "{err}");
    let (code, _, err) = e
        .run(&["plugin", "install", "alpha", "--link", "--yes"])
        .await;
    assert_eq!(code, 2, "{err}");
}

#[tokio::test]
async fn an_existing_directory_keeps_the_local_install() {
    let e = env();
    e.publish("alpha", "1.0.0", &[]).await; // the registry also has "alpha"
    let local = e.work.path().join("alpha");
    std::fs::create_dir_all(local.join("commands")).unwrap();
    std::fs::write(local.join("commands/x.md"), "x").unwrap();
    std::fs::write(
        local.join("plugin.toml"),
        "[plugin]\nname = \"alpha\"\nversion = \"7.7.7\"\n[[commands]]\nname = \"x\"\nfile = \"commands/x.md\"\n",
    )
    .unwrap();
    let (code, o, err) = e.run(&["plugin", "install", "alpha", "--yes"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("alpha 7.7.7") && err.contains("is a directory"),
        "{o}\n{err}"
    );
}

#[tokio::test]
async fn update_flow_identical_changed_permissions_and_rollback() {
    let e = env();
    e.publish("alpha", "1.0.0", &["api.example.com"]).await;
    let (code, o, err) = e.run(&["plugin", "install", "alpha", "--yes"]).await;
    assert_eq!(code, 0, "{o}\n{err}");

    let (code, o, _) = e.run(&["plugin", "update", "--check"]).await;
    assert_eq!(code, 0);
    assert!(o.contains("alpha 1.0.0: up to date"), "{o}");

    // 1.1.0: identical permissions -> proceeds after a one-line notice, even non-interactive
    e.publish("alpha", "1.1.0", &["api.example.com"]).await;
    let (code, o, _) = e.run(&["plugin", "update", "--check"]).await;
    assert_eq!(code, 0);
    assert!(
        o.contains("alpha 1.0.0 -> 1.1.0") && o.contains("permissions unchanged"),
        "{o}"
    );
    assert_eq!(
        e.installed_version("alpha").as_deref(),
        Some("1.0.0"),
        "--check changes nothing"
    );
    let (code, o, err) = e.run(&["plugin", "update"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("updating alpha 1.0.0 -> 1.1.0 (permissions unchanged)")
            && o.contains("updated alpha 1.0.0 -> 1.1.0"),
        "{o}"
    );
    assert!(
        !o.contains("Install plugin"),
        "no consent summary for an unchanged update: {o}"
    );
    assert_eq!(e.installed_version("alpha").as_deref(), Some("1.1.0"));
    assert!(!e.data.path().join("plugins/alpha/1.0.0").exists());
    let (code, o, _) = e.run(&["plugin", "update"]).await;
    assert_eq!(code, 0);
    assert!(o.contains("up to date"), "{o}");

    // 2.0.0: changed permissions -> refused without --yes (exit 2), accepted with it
    e.publish("alpha", "2.0.0", &["api.example.com", "tracker.example"])
        .await;
    let (code, o, err) = e.run(&["plugin", "update", "alpha"]).await;
    assert_eq!(code, 2, "{o}\n{err}");
    assert!(
        o.contains("+ network: tracker.example") && err.contains("--yes"),
        "{o}\n{err}"
    );
    assert_eq!(e.installed_version("alpha").as_deref(), Some("1.1.0"));
    assert!(e.data.path().join("plugins/alpha/1.1.0").is_dir());
    assert!(!e.data.path().join("plugins/alpha/2.0.0").exists());
    let (code, o, err) = e.run(&["plugin", "update", "--yes"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("+ network: tracker.example") && o.contains("updated alpha 1.1.0 -> 2.0.0"),
        "{o}"
    );
    assert_eq!(e.installed_version("alpha").as_deref(), Some("2.0.0"));

    // 3.0.0 with a corrupted archive: the update fails, 2.0.0 stays active and intact
    let tgz = e
        .publish("alpha", "3.0.0", &["api.example.com", "tracker.example"])
        .await;
    let mut bytes = std::fs::read(&tgz).unwrap();
    let n = bytes.len() / 2;
    bytes[n] ^= 0xff;
    std::fs::write(&tgz, bytes).unwrap();
    let before = std::fs::read_to_string(e.cfg.path().join("plugins.lock")).unwrap();
    let (code, o, err) = e.run(&["plugin", "update", "--yes"]).await;
    assert_eq!(code, 1, "{o}\n{err}");
    assert!(err.contains("sha256 mismatch"), "{err}");
    assert_eq!(e.installed_version("alpha").as_deref(), Some("2.0.0"));
    assert_eq!(
        std::fs::read_to_string(e.cfg.path().join("plugins.lock")).unwrap(),
        before
    );
    assert!(e.data.path().join("plugins/alpha/2.0.0").is_dir());
    assert!(!e.data.path().join("plugins/alpha/3.0.0").exists());
    let (code, o, _) = e.run(&["plugin", "list"]).await;
    assert_eq!(code, 0);
    assert!(!o.contains('!'), "no problems reported: {o}");
}

#[tokio::test]
async fn pack_output_and_roundtrip() {
    let e = env();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
    let (code, o, err) = e
        .run(&[
            "plugin",
            "pack",
            fixture.to_str().unwrap(),
            "--out",
            e.reg.path().to_str().unwrap(),
            "--base-url",
            "https://example.org/dl",
        ])
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("packed docs-skills 1.0.0") && o.contains("sha256 "),
        "{o}"
    );
    let json: String = o
        .lines()
        .skip_while(|l| !l.starts_with('{'))
        .collect::<Vec<_>>()
        .join("\n");
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let ver = &v["versions"][0];
    assert_eq!(v["name"], "docs-skills");
    assert_eq!(
        ver["url"],
        "https://example.org/dl/docs-skills-1.0.0.tar.gz"
    );
    assert_eq!(ver["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(ver["provides"]["commands"][0], "review");
    assert_eq!(ver["permissions"]["fs_read"][0], "{workdir}");
    let size = std::fs::metadata(e.reg.path().join("docs-skills-1.0.0.tar.gz"))
        .unwrap()
        .len();
    assert_eq!(ver["size"].as_u64().unwrap(), size);
    // packing twice gives the same bytes
    let a = std::fs::read(e.reg.path().join("docs-skills-1.0.0.tar.gz")).unwrap();
    let out2 = e.work.path().join("again");
    let (code, _, _) = e
        .run(&[
            "plugin",
            "pack",
            fixture.to_str().unwrap(),
            "--out",
            out2.to_str().unwrap(),
        ])
        .await;
    assert_eq!(code, 0);
    assert_eq!(
        a,
        std::fs::read(out2.join("docs-skills-1.0.0.tar.gz")).unwrap()
    );
    // a bad plugin directory is a clean error
    let (code, _, err) = e
        .run(&["plugin", "pack", e.work.path().to_str().unwrap()])
        .await;
    assert_eq!(code, 1);
    assert!(err.contains("error:") && !err.contains("panicked"), "{err}");
}

#[tokio::test]
async fn pack_install_roundtrip_through_the_binary() {
    let e = env();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
    let (code, o, err) = e
        .run(&[
            "plugin",
            "pack",
            fixture.to_str().unwrap(),
            "--out",
            e.reg.path().to_str().unwrap(),
            "--index",
            e.index().to_str().unwrap(),
        ])
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    let (code, o, err) = e.run(&["plugin", "install", "docs-skills", "--yes"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    let (code, o, _) = e.run(&["plugin", "list"]).await;
    assert_eq!(code, 0);
    assert!(
        o.contains("docs-skills") && o.contains("1 skill, 1 command"),
        "{o}"
    );
}

#[tokio::test]
async fn refresh_offline_and_unreachable_registries_are_clean_messages() {
    let e = env();
    e.publish("alpha", "1.0.0", &[]).await;
    let (code, o, err) = e.run(&["plugin", "refresh"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(o.contains("1 plugin(s)") && o.contains("not cached"), "{o}");
    // --offline works for a local registry (no network involved)
    let (code, o, _) = e.run(&["--offline", "plugin", "search"]).await;
    assert_eq!(code, 0);
    assert!(o.contains("alpha"), "{o}");

    // default registry, offline, nothing cached: says so, no network was needed to say it
    let mut c = e.cmd();
    c.env_remove("PIPISHRIMP_PLUGIN_INDEX")
        .args(["--offline", "plugin", "search"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 1);
    assert!(
        err.contains("offline") && err.contains("plugin refresh") && !err.contains("panicked"),
        "{err}"
    );

    // unreachable remote registry (nothing listens on port 1): plain-http refusal first
    let mut c = e.cmd();
    c.env("PIPISHRIMP_PLUGIN_INDEX", "http://127.0.0.1:1/index.json")
        .args(["plugin", "search"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 1);
    assert!(
        err.contains("plain http") && err.contains("PIPISHRIMP_ALLOW_INSECURE_PLUGIN_SOURCES"),
        "{err}"
    );
    let mut c = e.cmd();
    c.env("PIPISHRIMP_PLUGIN_INDEX", "http://127.0.0.1:1/index.json")
        .env("PIPISHRIMP_ALLOW_INSECURE_PLUGIN_SOURCES", "1")
        .args(["plugin", "search"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 1);
    assert!(
        err.contains("cannot load the plugin registry") && err.contains("PIPISHRIMP_PLUGIN_INDEX"),
        "{err}"
    );
    // a garbage registry location
    let mut c = e.cmd();
    c.env("PIPISHRIMP_PLUGIN_INDEX", "ftp://x/y")
        .args(["plugin", "search"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 1);
    assert!(err.contains("unsupported registry location"), "{err}");
    // a missing local registry file
    let mut c = e.cmd();
    c.env("PIPISHRIMP_PLUGIN_INDEX", e.work.path().join("nope.json"))
        .args(["plugin", "search"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 1);
    assert!(err.contains("cannot read"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_registry_install_with_cache_and_offline_reuse() {
    let e = env();
    let tgz = e.publish("alpha", "1.0.0", &[]).await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/index.json"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(std::fs::read_to_string(e.index()).unwrap()),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/alpha-1.0.0.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(std::fs::read(&tgz).unwrap()))
        .mount(&server)
        .await;
    let url = format!("{}/index.json", server.uri());
    let remote = |args: &[&str], offline: bool| {
        let mut c = e.cmd();
        c.env("PIPISHRIMP_PLUGIN_INDEX", &url)
            .env("PIPISHRIMP_ALLOW_INSECURE_PLUGIN_SOURCES", "1")
            .args(args);
        if offline {
            c.env("PIPISHRIMP_OFFLINE", "1");
        }
        c
    };
    // before anything is fetched explicitly there is no cache and offline says so
    let (code, _, err) = out(remote(&["plugin", "search"], true)).await;
    assert_eq!(code, 1);
    assert!(err.contains("offline"), "{err}");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    let (code, o, err) = out(remote(&["plugin", "refresh"], false)).await;
    assert_eq!(code, 0, "{o}\n{err}");
    // now offline search works from the cache
    let (code, o, err) = out(remote(&["plugin", "search"], true)).await;
    assert_eq!(code, 0, "{err}");
    assert!(o.contains("alpha"), "{o}");
    // offline install: the package cannot be downloaded
    let (code, _, err) = out(remote(&["plugin", "install", "alpha", "--yes"], true)).await;
    assert_eq!(code, 1);
    assert!(err.contains("offline"), "{err}");
    let (code, o, err) = out(remote(&["plugin", "install", "alpha", "--yes"], false)).await;
    assert_eq!(code, 0, "{o}\n{err}");
    let (_, o, _) = e.run(&["plugin", "list"]).await;
    assert!(o.contains("registry:http://127.0.0.1"), "{o}");
}

fn sse_final() -> ResponseTemplate {
    let body = [
        r#"data: {"id":"2","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"All done."}}]}"#,
        r#"data: {"id":"2","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":3}}"#,
        "data: [DONE]",
    ]
    .iter()
    .map(|l| format!("{l}\n\n"))
    .collect::<String>();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plugin_expand_names_the_plugin_behind_an_unknown_command() {
    // The desktop asks `plugin expand` for every slash command it does not know.
    let e = env();
    let expand = |input: &str| {
        let mut c = e.cmd();
        c.args(["plugin", "expand", input]);
        c
    };
    let (code, o, err) = out(expand("/browse the docs site")).await;
    assert_eq!(code, 1, "{o}\n{err}");
    let v: serde_json::Value = serde_json::from_str(o.trim()).unwrap();
    assert_eq!(
        v["hint"],
        "hint: /browse is provided by the \"browser\" plugin: pipishrimp plugin install browser"
    );
    assert_eq!(v["plugin"], "browser", "the desktop offers to install it");
    let (code, o, _) = out(expand("/nothing special")).await;
    assert_eq!((code, o.trim()), (1, ""));
}

#[tokio::test]
async fn plugin_commands_lists_published_commands_before_they_are_installed() {
    // So `/browse` and `/chrome` can be found in the desktop's command menu; sending one offers
    // the install.
    let e = env();
    let list = |e: &Env, no_plugins: bool| {
        let mut c = e.cmd();
        c.args(["plugin", "commands"]);
        if no_plugins {
            c.env("PIPISHRIMP_NO_PLUGINS", "1");
        }
        c
    };
    let (code, o, err) = out(list(&e, false)).await;
    assert_eq!(code, 0, "{err}");
    let v: Vec<serde_json::Value> = serde_json::from_str(o.trim()).unwrap();
    let names: Vec<(&str, &str)> = v
        .iter()
        .map(|c| (c["plugin"].as_str().unwrap(), c["name"].as_str().unwrap()))
        .collect();
    assert_eq!(
        names,
        [
            ("docs-skills", "review"),
            ("browser", "browse"),
            ("chrome", "chrome")
        ]
    );
    assert!(v.iter().all(|c| c["installed"] == false));
    assert!(
        v[1]["description"]
            .as_str()
            .unwrap()
            .ends_with("(\"browser\" plugin, not installed: asks first)"),
        "{}",
        v[1]
    );
    // A dismissed plugin is not listed, and nothing is with plugins off.
    std::fs::write(
        e.cfg.path().join("plugins.toml"),
        "[suggestions]\ndismissed = [\"chrome\"]\n",
    )
    .unwrap();
    let (_, o, _) = out(list(&e, false)).await;
    assert!(!o.contains("\"chrome\""), "{o}");
    let (_, o, _) = out(list(&e, true)).await;
    assert_eq!(o.trim(), "[]");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_hint_for_an_uninstalled_suggested_command() {
    let e = env();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_final())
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
    let run = |prompt: &str, extra: &[&str]| {
        let mut c = e.cmd();
        c.arg("run").arg(prompt).args(extra);
        c
    };
    let hint = "hint: /review is provided by the \"docs-skills\" plugin: pipishrimp plugin install docs-skills";
    let (code, _, err) = out(run("/review the auth module", &[])).await;
    assert_eq!(code, 0, "{err}");
    assert!(err.lines().any(|l| l == hint), "{err}");
    // the text is sent unchanged and nothing was installed or fetched
    let bodies: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert!(
        bodies.iter().all(|b| b.contains("/review the auth module")),
        "{bodies:?}"
    );
    assert!(!e.data.path().join("plugins").exists());
    // no hint for unknown commands nobody provides, with --quiet, or with --no-plugins
    let (_, _, err) = out(run("/nothing special", &[])).await;
    assert!(!err.contains("hint:"), "{err}");
    let (_, _, err) = out(run("/review x", &["--quiet"])).await;
    assert!(!err.contains("hint:"), "{err}");
    let (_, _, err) = out(run("/review x", &["--no-plugins"])).await;
    assert!(!err.contains("hint:"), "{err}");
    // once the plugin is installed the command expands and there is no hint
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
    let (code, o, err) = e
        .run(&["plugin", "install", fixture.to_str().unwrap(), "--yes"])
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    let (_, _, err) = out(run("/review x", &[])).await;
    assert!(
        !err.contains("hint:") && err.contains("command: /review (plugin docs-skills)"),
        "{err}"
    );
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type().unwrap().is_dir() {
            copy_dir(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

/// The starter registry under packaging/plugin-registry/ stays installable, matches its sources,
/// and `tools/build-plugin-index.sh` reproduces it (under whatever /bin/sh is, e.g. dash on CI).
#[tokio::test]
async fn starter_registry_installs_and_the_build_script_reproduces_it() {
    let starter = repo_root().join("packaging/plugin-registry");
    let e = env();
    // 1. install straight from the committed starter index (relative package url)
    let mut c = e.cmd();
    c.env("PIPISHRIMP_PLUGIN_INDEX", starter.join("index.json"))
        .args(["plugin", "install", "docs-skills", "--yes"]);
    let (code, o, err) = out(c).await;
    assert_eq!(code, 0, "{o}\n{err}");
    let fixture =
        repo_root().join("src-tauri/crates/pipishrimp-plugins/tests/fixtures/docs-skills");
    let mut c = e.cmd();
    c.args(["plugin", "list"]);
    let (_, o, _) = out(c).await;
    assert!(o.contains("docs-skills") && o.contains("registry:"), "{o}");
    // the starter's source copy is the same plugin as the test fixture
    let a = std::fs::read(starter.join("plugins/docs-skills/plugin.toml")).unwrap();
    assert_eq!(a, std::fs::read(fixture.join("plugin.toml")).unwrap());

    // 2. rebuild a copy with the script: same packages, same index apart from the date
    let work = tempfile::tempdir().unwrap();
    let copy = work.path().join("registry");
    copy_dir(&starter, &copy);
    let before: serde_json::Value =
        serde_json::from_slice(&std::fs::read(copy.join("index.json")).unwrap()).unwrap();
    let pkg_before = std::fs::read(copy.join("packages/docs-skills-1.0.0.tar.gz")).unwrap();
    let script = repo_root().join("tools/build-plugin-index.sh");
    let o = Command::new("sh")
        .arg(&script)
        .arg(&copy)
        .env("PIPISHRIMP_BIN", env!("CARGO_BIN_EXE_pipishrimp"))
        .env("PIPISHRIMP_CONFIG_DIR", e.cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", e.data.path())
        .output()
        .await
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let mut after: serde_json::Value =
        serde_json::from_slice(&std::fs::read(copy.join("index.json")).unwrap()).unwrap();
    assert_eq!(
        pkg_before,
        std::fs::read(copy.join("packages/docs-skills-1.0.0.tar.gz")).unwrap()
    );
    after["updated"] = before["updated"].clone();
    assert_eq!(
        before, after,
        "the committed index is what the script produces"
    );
    let hint = |name: &str| {
        before["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .unwrap()["suggest"]["commands"][0]
            .clone()
    };
    assert_eq!(hint("docs-skills"), "review", "hand-edited hints survive");
    assert_eq!(hint("browser"), "browse", "hand-edited hints survive");

    // 3. changing a published version's contents without a version bump is refused
    std::fs::write(
        copy.join("plugins/docs-skills/commands/review.md"),
        "changed",
    )
    .unwrap();
    let o = Command::new("sh")
        .arg(&script)
        .arg(&copy)
        .env("PIPISHRIMP_BIN", env!("CARGO_BIN_EXE_pipishrimp"))
        .output()
        .await
        .unwrap();
    assert!(!o.status.success());
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("already published with different contents")
    );
}
