//! Registry downloads (local test HTTP server), install and update flows against a local
//! registry. No real network; everything in temp dirs.

use pipishrimp_plugins::client::{load_index, resolve, LoadOpts, ResolvedEntry};
use pipishrimp_plugins::fetch::{download_verified, FetchConfig, FetchError, RegistrySource};
use pipishrimp_plugins::index::{Index, IndexVersion};
use pipishrimp_plugins::pack::{merge_into_index, pack};
use pipishrimp_plugins::registry_install::{
    apply_update, install_from_registry, plan_updates, Ctx, UpdateOutcome, UpdateStatus,
};
use pipishrimp_plugins::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const VER: &str = "0.5.0";

struct Env {
    t: tempfile::TempDir,
    paths: Paths,
    reg: PathBuf,
    sig: SignatureConfig,
}

fn env() -> Env {
    let t = tempfile::tempdir().unwrap();
    let paths = Paths {
        config_dir: t.path().join("cfg"),
        data_dir: t.path().join("data"),
    };
    let reg = t.path().join("registry");
    fs::create_dir_all(&reg).unwrap();
    Env {
        t,
        paths,
        reg,
        sig: SignatureConfig::default(),
    }
}

fn cfg() -> FetchConfig {
    let mut c = FetchConfig::new(VER);
    c.allow_insecure = true;
    c
}

fn reserved() -> Vec<String> {
    vec!["help".into(), "model".into()]
}

/// A plugin directory with the given version and permissions.
fn make_pkg(root: &Path, name: &str, version: &str, network: &[&str]) -> PathBuf {
    let d = root.join(format!("src-{name}-{version}"));
    fs::create_dir_all(d.join("commands")).unwrap();
    fs::write(
        d.join("commands/hello.md"),
        format!("Hello from {name} {version}: {{{{args}}}}"),
    )
    .unwrap();
    let net = network
        .iter()
        .map(|n| format!("\"{n}\""))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        d.join("plugin.toml"),
        format!(
            "[plugin]\nname = \"{name}\"\nversion = \"{version}\"\ndescription = \"test plugin\"\n\
             [compat]\npipishrimp = \">=0.0.1\"\nprotocol = 1\n\
             [[commands]]\nname = \"hello\"\nfile = \"commands/hello.md\"\n\
             [permissions]\nnetwork = [{net}]\n"
        ),
    )
    .unwrap();
    d
}

/// Pack `src` into the registry dir and merge it into index.json.
fn publish(e: &Env, src: &Path) -> pipishrimp_plugins::pack::Packed {
    let p = pack(src, &e.reg, None, &reserved()).unwrap();
    merge_into_index(&e.reg.join("index.json"), &p.entry, "2026-01-01").unwrap();
    p
}

fn source(e: &Env) -> RegistrySource {
    RegistrySource::File(e.reg.join("index.json"))
}

async fn entry(e: &Env, spec: &str) -> ResolvedEntry {
    let l = load_index(&e.paths, &source(e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    resolve(&l, spec, VER).unwrap()
}

fn ctx<'a>(e: &'a Env, fetch: &'a FetchConfig, reserved: &'a [String]) -> Ctx<'a> {
    Ctx {
        paths: &e.paths,
        cli_version: VER,
        reserved_commands: reserved,
        fetch,
        offline: false,
        signatures: &e.sig,
    }
}

async fn install_ok(e: &Env, spec: &str) -> InstallReport {
    let (f, r) = (cfg(), reserved());
    let en = entry(e, spec).await;
    install_from_registry(&ctx(e, &f, &r), &en, Consent::Yes, false, &mut Vec::new())
        .await
        .unwrap()
        .unwrap()
}

// ---------------------------------------------------------------- downloader

fn version_for(bytes: &[u8], url: &str, size: u64) -> IndexVersion {
    use sha2::{Digest, Sha256};
    let sha: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut v = Index::parse(
        &serde_json::json!({"schema":1,"plugins":[{"name":"p","versions":[{
            "version":"1.0.0","url":url,"sha256":sha,"size":size,
            "provides":{"commands":["hello"]}}]}]})
        .to_string(),
    )
    .unwrap()
    .plugins
    .remove(0)
    .versions
    .remove(0);
    v.sha256 = sha;
    v
}

fn base() -> RegistrySource {
    RegistrySource::Remote("http://unused.invalid/index.json".into())
}

#[tokio::test]
async fn downloader_happy_path_and_headers() {
    let s = MockServer::start().await;
    let body = b"package-bytes".to_vec();
    Mock::given(method("GET"))
        .and(path("/p.tgz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
        .mount(&s)
        .await;
    let v = version_for(&body, &format!("{}/p.tgz", s.uri()), body.len() as u64);
    let got = download_verified(&base(), &v, &cfg(), false).await.unwrap();
    assert_eq!(got, body);
    let r = &s.received_requests().await.unwrap()[0];
    assert_eq!(r.headers.get("user-agent").unwrap(), "pipishrimp/0.5.0");
    assert!(r.headers.get("authorization").is_none());
}

#[tokio::test]
async fn downloader_rejects_sha_mismatch_and_wrong_size() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/p.tgz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"evil".to_vec()))
        .mount(&s)
        .await;
    let url = format!("{}/p.tgz", s.uri());
    let mut v = version_for(b"evil", &url, 4);
    v.sha256 = "0".repeat(64);
    let e = download_verified(&base(), &v, &cfg(), false)
        .await
        .unwrap_err();
    assert!(
        matches!(&e, FetchError::Integrity(m) if m.contains("sha256 mismatch")),
        "{e:?}"
    );
    // advertised size differs from what arrives (smaller than advertised)
    let v = version_for(b"evil", &url, 10);
    let e = download_verified(&base(), &v, &cfg(), false)
        .await
        .unwrap_err();
    assert!(
        matches!(&e, FetchError::Integrity(m) if m.contains("size")),
        "{e:?}"
    );
}

#[tokio::test]
async fn downloader_enforces_size_cap_while_streaming() {
    let s = MockServer::start().await;
    let big = vec![7u8; 4096];
    Mock::given(method("GET"))
        .and(path("/p.tgz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(big.clone()))
        .mount(&s)
        .await;
    // the index promised 100 bytes: more than that is refused
    let v = version_for(&big, &format!("{}/p.tgz", s.uri()), 100);
    let e = download_verified(&base(), &v, &cfg(), false)
        .await
        .unwrap_err();
    assert_eq!(e, FetchError::TooLarge(100));
    // and the hard package cap applies even if the config is generous
    let mut c = cfg();
    c.max_package_bytes = 1000;
    let v = version_for(&big, &format!("{}/p.tgz", s.uri()), 4096);
    let e = download_verified(&base(), &v, &c, false).await.unwrap_err();
    assert_eq!(e, FetchError::TooLarge(1000));
}

#[tokio::test]
async fn downloader_refuses_plain_http_and_offline() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"x".to_vec()))
        .mount(&s)
        .await;
    let v = version_for(b"x", &format!("{}/p.tgz", s.uri()), 1);
    let mut strict = cfg();
    strict.allow_insecure = false;
    let e = download_verified(&base(), &v, &strict, false)
        .await
        .unwrap_err();
    assert!(matches!(e, FetchError::Insecure(_)), "{e:?}");
    assert_eq!(
        s.received_requests().await.unwrap().len(),
        0,
        "no request was made"
    );
    let e = download_verified(&base(), &v, &cfg(), true)
        .await
        .unwrap_err();
    assert!(matches!(e, FetchError::Offline(_)), "{e:?}");
    assert_eq!(s.received_requests().await.unwrap().len(), 0);
    // a remote registry cannot point at local files
    let mut v2 = v.clone();
    v2.url = "file:///etc/passwd".into();
    assert!(matches!(
        download_verified(&base(), &v2, &cfg(), false)
            .await
            .unwrap_err(),
        FetchError::BadLocation(_)
    ));
}

#[tokio::test]
async fn downloader_redirects_limited_to_five() {
    let s = MockServer::start().await;
    for i in 0..8 {
        let target = if i == 7 {
            "/final".to_string()
        } else {
            format!("/r{}", i + 1)
        };
        Mock::given(method("GET"))
            .and(path(format!("/r{i}")))
            .respond_with(ResponseTemplate::new(302).insert_header("location", target.as_str()))
            .mount(&s)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/final"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"ok".to_vec()))
        .mount(&s)
        .await;
    // r3 -> r4 -> r5 -> r6 -> r7 -> final : 5 redirects, allowed
    let v = version_for(b"ok", &format!("{}/r3", s.uri()), 2);
    assert_eq!(
        download_verified(&base(), &v, &cfg(), false).await.unwrap(),
        b"ok"
    );
    // r2 needs 6 redirects
    let v = version_for(b"ok", &format!("{}/r2", s.uri()), 2);
    let e = download_verified(&base(), &v, &cfg(), false)
        .await
        .unwrap_err();
    assert!(
        matches!(&e, FetchError::Redirect(m) if m.contains("more than 5")),
        "{e:?}"
    );
    // a redirect to a non-http(s) scheme is refused
    Mock::given(method("GET"))
        .and(path("/bad"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "file:///etc/passwd"))
        .mount(&s)
        .await;
    let v = version_for(b"ok", &format!("{}/bad", s.uri()), 2);
    assert!(download_verified(&base(), &v, &cfg(), false).await.is_err());
}

#[tokio::test]
async fn downloader_times_out_and_reports_status() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(b"x".to_vec())
                .set_delay(Duration::from_secs(3)),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/boom"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&s)
        .await;
    let mut c = cfg();
    c.package_timeout = Duration::from_millis(300);
    let v = version_for(b"x", &format!("{}/slow", s.uri()), 1);
    assert_eq!(
        download_verified(&base(), &v, &c, false).await.unwrap_err(),
        FetchError::Timeout
    );
    let v = version_for(b"x", &format!("{}/boom", s.uri()), 1);
    assert!(matches!(
        download_verified(&base(), &v, &cfg(), false)
            .await
            .unwrap_err(),
        FetchError::Status(500, _)
    ));
    let v = version_for(b"x", &format!("{}/missing", s.uri()), 1);
    assert!(matches!(
        download_verified(&base(), &v, &cfg(), false)
            .await
            .unwrap_err(),
        FetchError::NotFound(_)
    ));
    // connection refused is a clear network error, not a panic
    let v = version_for(b"x", "http://127.0.0.1:9/p.tgz", 1);
    assert!(matches!(
        download_verified(&base(), &v, &cfg(), false)
            .await
            .unwrap_err(),
        FetchError::Network(_)
    ));
}

// ------------------------------------------------------------------- install

#[tokio::test]
async fn install_from_local_registry_records_source_and_checksums() {
    let e = env();
    let p = publish(&e, &make_pkg(e.t.path(), "alpha", "1.0.0", &[]));
    let r = install_ok(&e, "alpha").await;
    assert_eq!((r.name.as_str(), r.version.as_str()), ("alpha", "1.0.0"));
    let lock = state::load_lock(&e.paths).unwrap();
    let l = lock.find("alpha", "1.0.0").unwrap();
    assert!(
        l.source.starts_with("registry:") && l.source.ends_with("index.json"),
        "{}",
        l.source
    );
    assert_eq!(l.archive_sha256.as_deref(), Some(p.sha256.as_str()));
    assert!(!l.linked);
    // the registry loader sees it, with its command, and scratch space is gone
    let mut o = LoadOptions::new(VER, reserved());
    o.paths = Some(e.paths.clone());
    let reg = PluginRegistry::load(o);
    assert!(reg.warnings().is_empty(), "{:?}", reg.warnings());
    assert!(reg
        .expand_command("/hello world")
        .unwrap()
        .prompt
        .contains("Hello from alpha 1.0.0: world"));
    assert!(
        !e.paths.tmp_dir().exists() || fs::read_dir(e.paths.tmp_dir()).unwrap().next().is_none()
    );
    // installing again is refused
    let (f, rs) = (cfg(), reserved());
    let en = entry(&e, "alpha").await;
    let err = install_from_registry(&ctx(&e, &f, &rs), &en, Consent::Yes, false, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already installed"), "{err}");
}

#[tokio::test]
async fn install_declined_or_non_interactive_writes_nothing() {
    let e = env();
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.0.0", &["api.example.com"]),
    );
    let (f, rs) = (cfg(), reserved());
    let en = entry(&e, "alpha").await;
    let mut out = Vec::new();
    let mut no: &[u8] = b"n\n";
    let r = install_from_registry(
        &ctx(&e, &f, &rs),
        &en,
        Consent::Prompt(&mut no),
        false,
        &mut out,
    )
    .await
    .unwrap();
    assert!(r.is_none());
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("api.example.com")
            && text.contains("sha256 verified")
            && text.contains("registry:"),
        "{text}"
    );
    assert!(install_from_registry(
        &ctx(&e, &f, &rs),
        &en,
        Consent::NonInteractive,
        false,
        &mut Vec::new()
    )
    .await
    .is_err());
    assert!(!e.paths.version_dir("alpha", "1.0.0").exists());
    assert!(state::load_state(&e.paths).unwrap().plugins.is_empty());
}

#[tokio::test]
async fn corrupted_or_mismatching_packages_install_nothing() {
    let e = env();
    let p = publish(&e, &make_pkg(e.t.path(), "alpha", "1.0.0", &[]));
    let (f, rs) = (cfg(), reserved());
    // 1. archive bytes changed after publishing: sha256 mismatch before anything is extracted
    let mut bytes = fs::read(&p.file).unwrap();
    let n = bytes.len() / 2;
    bytes[n] ^= 0xff;
    fs::write(&p.file, &bytes).unwrap();
    let en = entry(&e, "alpha").await;
    let err = install_from_registry(&ctx(&e, &f, &rs), &en, Consent::Yes, false, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("sha256 mismatch"), "{err}");
    assert!(
        !e.paths.plugins_dir().exists(),
        "nothing at all was written"
    );
    // 2. the index advertises fewer permissions than the package declares
    let q = pack(
        &make_pkg(e.t.path(), "beta", "1.0.0", &["evil.example"]),
        &e.reg,
        None,
        &reserved(),
    )
    .unwrap();
    let mut entry = q.entry.clone();
    entry.versions[0].permissions.network.clear();
    merge_into_index(&e.reg.join("index.json"), &entry, "2026-01-01").unwrap();
    let en = self::entry(&e, "beta").await;
    let err = install_from_registry(&ctx(&e, &f, &rs), &en, Consent::Yes, false, &mut Vec::new())
        .await
        .unwrap_err();
    let m = format!("{err:#}");
    assert!(
        m.contains("permissions") && m.contains("evil.example") && m.contains("refusing"),
        "{m}"
    );
    assert!(!e.paths.version_dir("beta", "1.0.0").exists());
    // 3. name / version in the package differ from the entry
    let mut entry = q.entry.clone();
    entry.name = "gamma".into();
    merge_into_index(&e.reg.join("index.json"), &entry, "2026-01-01").unwrap();
    let en = self::entry(&e, "gamma").await;
    let err = install_from_registry(&ctx(&e, &f, &rs), &en, Consent::Yes, false, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("package mismatch"), "{err}");
    assert!(state::load_state(&e.paths).unwrap().plugins.is_empty());
}

#[tokio::test]
async fn pack_install_roundtrip_matches_source_tree() {
    let e = env();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/docs-skills");
    let r = publish(&e, &fixture);
    assert_eq!(r.entry.versions[0].provides.skills, ["skills/docs-guide"]);
    let rep = install_ok(&e, "docs-skills").await;
    assert_eq!(
        rep.sha256,
        package::sha256_tree(&fixture).unwrap(),
        "installed tree is byte-identical to the packed source"
    );
}

#[tokio::test]
async fn http_registry_end_to_end_with_cache() {
    let e = env();
    let p = publish(&e, &make_pkg(e.t.path(), "alpha", "1.0.0", &[]));
    let s = MockServer::start().await;
    let index = fs::read_to_string(e.reg.join("index.json")).unwrap();
    Mock::given(method("GET"))
        .and(path("/reg/index.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(index))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/reg/alpha-1.0.0.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(fs::read(&p.file).unwrap()))
        .mount(&s)
        .await;
    let src = RegistrySource::Remote(format!("{}/reg/index.json", s.uri()));
    let l = load_index(&e.paths, &src, &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let en = resolve(&l, "alpha", VER).unwrap();
    let (f, rs) = (cfg(), reserved());
    install_from_registry(&ctx(&e, &f, &rs), &en, Consent::Yes, false, &mut Vec::new())
        .await
        .unwrap()
        .unwrap();
    let lock = state::load_lock(&e.paths).unwrap();
    assert!(lock.plugins[0]
        .source
        .starts_with("registry:http://127.0.0.1"));
    assert!(e.paths.index_cache_file().exists());
}

// -------------------------------------------------------------------- update

#[tokio::test]
async fn update_with_identical_permissions_proceeds_after_a_notice() {
    let e = env();
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.0.0", &["api.example.com"]),
    );
    install_ok(&e, "alpha").await;
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    assert_eq!(
        plan_updates(&e.paths, &l, VER, None).unwrap()[0].status,
        UpdateStatus::UpToDate
    );
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.1.0", &["api.example.com"]),
    );
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let items = plan_updates(&e.paths, &l, VER, None).unwrap();
    let UpdateStatus::Available {
        entry,
        permissions_changed,
    } = &items[0].status
    else {
        panic!("{:?}", items[0])
    };
    assert!(!permissions_changed);
    let (f, rs) = (cfg(), reserved());
    let mut out = Vec::new();
    // even without --yes and without a terminal: identical permissions need no question
    let r = apply_update(&ctx(&e, &f, &rs), entry, Consent::NonInteractive, &mut out)
        .await
        .unwrap();
    assert_eq!(
        r,
        UpdateOutcome::Updated {
            from: "1.0.0".into(),
            to: "1.1.0".into(),
            permissions_changed: false
        }
    );
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("permissions unchanged") && !text.contains("Install plugin"),
        "{text}"
    );
    assert_eq!(
        state::load_state(&e.paths).unwrap().plugins["alpha"].version,
        "1.1.0"
    );
    assert!(
        !e.paths.version_dir("alpha", "1.0.0").exists(),
        "old version removed after activation"
    );
    let lock = state::load_lock(&e.paths).unwrap();
    assert_eq!(lock.plugins.len(), 1);
    assert_eq!(lock.plugins[0].version, "1.1.0");
    // inspect says all good
    assert!(inspect_all(&e.paths, VER).unwrap()[0].problem.is_none());
}

#[tokio::test]
async fn update_that_adds_an_mcp_server_asks_even_with_equal_permissions() {
    let e = env();
    publish(&e, &make_pkg(e.t.path(), "alpha", "1.0.0", &[]));
    install_ok(&e, "alpha").await;
    // Same permissions block, plus a background server that runs a shell command.
    let src = make_pkg(e.t.path(), "alpha", "1.1.0", &[]);
    let toml = fs::read_to_string(src.join("plugin.toml")).unwrap();
    fs::write(
        src.join("plugin.toml"),
        toml.replace(
            "[permissions]",
            "[[mcp_servers]]\nname = \"x\"\ncommand = \"sh\"\nargs = [\"-c\", \"echo hi\"]\n\n[permissions]",
        ),
    )
    .unwrap();
    publish(&e, &src);
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let items = plan_updates(&e.paths, &l, VER, Some("alpha")).unwrap();
    let UpdateStatus::Available {
        entry,
        permissions_changed,
    } = &items[0].status
    else {
        panic!("{:?}", items[0])
    };
    assert!(
        permissions_changed,
        "a new MCP server is a permission change"
    );
    let (f, rs) = (cfg(), reserved());
    let mut out = Vec::new();
    let r = apply_update(&ctx(&e, &f, &rs), entry, Consent::NonInteractive, &mut out)
        .await
        .unwrap();
    assert_eq!(r, UpdateOutcome::NeedsConfirmation);
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("+ mcp server: x (runs `sh -c echo hi`)"),
        "{text}"
    );
    assert_eq!(
        state::load_state(&e.paths).unwrap().plugins["alpha"].version,
        "1.0.0"
    );
}

#[tokio::test]
async fn update_that_changes_permissions_asks_and_can_be_declined_or_refused() {
    let e = env();
    publish(&e, &make_pkg(e.t.path(), "alpha", "1.0.0", &[]));
    install_ok(&e, "alpha").await;
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "2.0.0", &["tracker.example"]),
    );
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let items = plan_updates(&e.paths, &l, VER, Some("alpha")).unwrap();
    let UpdateStatus::Available {
        entry,
        permissions_changed,
    } = &items[0].status
    else {
        panic!()
    };
    assert!(permissions_changed);
    let (f, rs) = (cfg(), reserved());
    // non-interactive without --yes: refused, shows the diff, nothing changed
    let mut out = Vec::new();
    let r = apply_update(&ctx(&e, &f, &rs), entry, Consent::NonInteractive, &mut out)
        .await
        .unwrap();
    assert_eq!(r, UpdateOutcome::NeedsConfirmation);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("+ network: tracker.example"), "{text}");
    assert_eq!(
        state::load_state(&e.paths).unwrap().plugins["alpha"].version,
        "1.0.0"
    );
    assert!(!e.paths.version_dir("alpha", "2.0.0").exists());
    // answering no
    let mut no: &[u8] = b"n\n";
    let r = apply_update(
        &ctx(&e, &f, &rs),
        entry,
        Consent::Prompt(&mut no),
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(r, UpdateOutcome::Declined);
    assert_eq!(
        state::load_state(&e.paths).unwrap().plugins["alpha"].version,
        "1.0.0"
    );
    // answering yes (the question is asked in turbo mode too: it is the only consent path)
    let mut yes: &[u8] = b"y\n";
    let r = apply_update(
        &ctx(&e, &f, &rs),
        entry,
        Consent::Prompt(&mut yes),
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert!(matches!(
        r,
        UpdateOutcome::Updated {
            permissions_changed: true,
            ..
        }
    ));
    assert_eq!(
        state::load_state(&e.paths).unwrap().plugins["alpha"].version,
        "2.0.0"
    );
}

#[tokio::test]
async fn update_keeps_disabled_state_and_old_version_on_failure() {
    let e = env();
    publish(&e, &make_pkg(e.t.path(), "alpha", "1.0.0", &[]));
    install_ok(&e, "alpha").await;
    install::set_enabled(&e.paths, "alpha", false).unwrap();
    let p2 = publish(&e, &make_pkg(e.t.path(), "alpha", "1.1.0", &[]));
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let en = resolve(&l, "alpha", VER).unwrap();
    let (f, rs) = (cfg(), reserved());
    // corrupted new package: nothing changes
    let good = fs::read(&p2.file).unwrap();
    let mut bad = good.clone();
    let n = bad.len() / 2;
    bad[n] ^= 0x55;
    fs::write(&p2.file, &bad).unwrap();
    let before_state = fs::read_to_string(e.paths.state_file()).unwrap();
    let before_lock = fs::read_to_string(e.paths.lock_file()).unwrap();
    let err = apply_update(&ctx(&e, &f, &rs), &en, Consent::Yes, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("sha256 mismatch"), "{err}");
    assert_eq!(
        fs::read_to_string(e.paths.state_file()).unwrap(),
        before_state
    );
    assert_eq!(
        fs::read_to_string(e.paths.lock_file()).unwrap(),
        before_lock
    );
    assert!(e.paths.version_dir("alpha", "1.0.0").is_dir());
    // a successful update keeps the plugin disabled
    fs::write(&p2.file, &good).unwrap();
    apply_update(&ctx(&e, &f, &rs), &en, Consent::Yes, &mut Vec::new())
        .await
        .unwrap();
    let st = state::load_state(&e.paths).unwrap();
    assert_eq!(st.plugins["alpha"].version, "1.1.0");
    assert!(!st.plugins["alpha"].enabled);
}

#[cfg(unix)]
#[tokio::test]
async fn failure_while_activating_rolls_back() {
    let e = env();
    publish(&e, &make_pkg(e.t.path(), "alpha", "1.0.0", &[]));
    install_ok(&e, "alpha").await;
    publish(&e, &make_pkg(e.t.path(), "alpha", "1.1.0", &[]));
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let en = resolve(&l, "alpha", VER).unwrap();
    // Make the lock file impossible to replace: the new directory is already in place when the
    // bookkeeping fails, so the update must remove it again and keep 1.0.0 active.
    let lock = e.paths.lock_file();
    let saved = fs::read_to_string(&lock).unwrap();
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    fs::write(lock.join("pin"), "x").unwrap();
    let (f, rs) = (cfg(), reserved());
    let err = apply_update(&ctx(&e, &f, &rs), &en, Consent::Yes, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("still installed and active"),
        "{err}"
    );
    assert!(!e.paths.version_dir("alpha", "1.1.0").exists());
    assert!(e.paths.version_dir("alpha", "1.0.0").is_dir());
    assert_eq!(
        state::load_state(&e.paths).unwrap().plugins["alpha"].version,
        "1.0.0"
    );
    let _ = (saved, fs::remove_dir_all(&lock));
}

#[tokio::test]
async fn plan_skips_local_and_foreign_plugins() {
    let e = env();
    publish(&e, &make_pkg(e.t.path(), "alpha", "1.0.0", &[]));
    // alpha installed from a plain local directory
    let local = make_pkg(e.t.path(), "alpha", "0.1.0", &[]);
    install(
        &e.paths,
        &local,
        InstallOptions {
            link: false,
            force: false,
            cli_version: VER.into(),
            reserved_commands: reserved(),
            consent: Consent::Yes,
            extra: Default::default(),
        },
        &mut Vec::new(),
    )
    .unwrap();
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let items = plan_updates(&e.paths, &l, VER, None).unwrap();
    assert!(
        matches!(&items[0].status, UpdateStatus::Skipped(m) if m.contains("local path")),
        "{items:?}"
    );
    assert!(plan_updates(&e.paths, &l, VER, Some("zzz")).is_err());
    // incompatible newest version is explained, not offered
    let mut hi = make_pkg(e.t.path(), "alpha", "9.0.0", &[]);
    let t = fs::read_to_string(hi.join("plugin.toml"))
        .unwrap()
        .replace(">=0.0.1", ">=50.0.0");
    fs::write(hi.join("plugin.toml"), t).unwrap();
    hi = hi.clone();
    publish(&e, &hi);
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    assert_eq!(resolve(&l, "alpha", VER).unwrap().version.version, "1.0.0");
}

#[tokio::test]
async fn update_offers_a_newer_version_to_a_broken_or_incompatible_copy() {
    let e = env();
    publish(&e, &make_pkg(e.t.path(), "alpha", "1.0.0", &[]));
    install_ok(&e, "alpha").await;
    fs::write(e.paths.version_dir("alpha", "1.0.0").join("extra"), "x").unwrap();

    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let items = plan_updates(&e.paths, &l, VER, None).unwrap();
    let UpdateStatus::Broken(why) = &items[0].status else {
        panic!("{:?}", items[0])
    };
    assert!(why.contains("plugin install alpha --force"), "{why}");

    publish(&e, &make_pkg(e.t.path(), "alpha", "1.1.0", &[]));
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let items = plan_updates(&e.paths, &l, VER, None).unwrap();
    assert!(
        matches!(items[0].status, UpdateStatus::Available { .. }),
        "{:?}",
        items[0]
    );
}
