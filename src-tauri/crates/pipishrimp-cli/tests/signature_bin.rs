//! Package signatures through the real `pipishrimp` binary against a local `file://` registry (and
//! an http test server for `signatureUrl`): trust management, install/update policy, tamper
//! detection, `plugin pack --signature` and the build script. Keys are generated in memory,
//! temp config/data dirs, fake API key, no network, no keychain.

use std::io::Cursor;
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

struct Key {
    pk: minisign::PublicKey,
    sk: minisign::SecretKey,
}

fn key() -> Key {
    let kp = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    Key {
        pk: kp.pk,
        sk: kp.sk,
    }
}

impl Key {
    fn b64(&self) -> String {
        self.pk.to_base64()
    }
    fn sign(&self, data: &[u8]) -> String {
        minisign::sign(
            Some(&self.pk),
            &self.sk,
            Cursor::new(data),
            Some("release"),
            None,
        )
        .unwrap()
        .to_string()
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
            .env_remove("PIPISHRIMP_PLUGIN_SIGNATURES")
            .env_remove("PIPISHRIMP_OFFLINE")
            .env_remove("PIPISHRIMP_ALLOW_INSECURE_PLUGIN_SOURCES")
            .env_remove("PIPISHRIMP_NO_PLUGINS")
            .env_remove("PIPISHRIMP_NO_CONTEXT_FILES")
            .stdin(Stdio::null());
        c
    }
    async fn run(&self, args: &[&str]) -> (i32, String, String) {
        let mut c = self.cmd();
        c.args(args);
        out(c).await
    }
    async fn run_env(&self, envs: &[(&str, &str)], args: &[&str]) -> (i32, String, String) {
        let mut c = self.cmd();
        c.args(args);
        for (k, v) in envs {
            c.env(k, v);
        }
        out(c).await
    }
    fn src(&self, name: &str, version: &str, network: &[&str]) -> PathBuf {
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
                "[plugin]\nname = \"{name}\"\nversion = \"{version}\"\n\
                 [compat]\npipishrimp = \">=0.0.1\"\nprotocol = 1\n\
                 [[commands]]\nname = \"hello\"\nfile = \"commands/hello.md\"\n\
                 [permissions]\nnetwork = [{net}]\n"
            ),
        )
        .unwrap();
        d
    }
    /// `plugin pack --out reg --index`; with a key, the signature goes next to the archive
    /// (`<archive>.minisig`, the default location). Returns the archive path.
    async fn publish(
        &self,
        name: &str,
        version: &str,
        network: &[&str],
        key: Option<&Key>,
    ) -> PathBuf {
        let d = self.src(name, version, network);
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
        let archive = self.reg.path().join(format!("{name}-{version}.tar.gz"));
        if let Some(k) = key {
            std::fs::write(
                sig_path(&archive),
                k.sign(&std::fs::read(&archive).unwrap()),
            )
            .unwrap();
        }
        archive
    }
    async fn trust(&self, id: &str, k: &Key) {
        let (code, o, e) = self
            .run(&["plugin", "trust", "add", id, &k.b64(), "--comment", "test"])
            .await;
        assert_eq!(code, 0, "{o}\n{e}");
    }
    fn installed_version(&self, name: &str) -> Option<String> {
        let t = std::fs::read_to_string(self.cfg.path().join("plugins.toml")).ok()?;
        let v: toml::Value = toml::from_str(&t).ok()?;
        v.get("plugins")?
            .get(name)?
            .get("version")?
            .as_str()
            .map(String::from)
    }
    fn lock(&self) -> String {
        std::fs::read_to_string(self.cfg.path().join("plugins.lock")).unwrap_or_default()
    }
    fn assert_nothing_installed(&self) {
        assert!(!self.cfg.path().join("plugins.toml").exists());
        assert!(!self.cfg.path().join("plugins.lock").exists());
        let plugins = self.data.path().join("plugins");
        if plugins.exists() {
            for e in std::fs::read_dir(&plugins).unwrap() {
                let p = e.unwrap().path();
                let hidden = p
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'));
                if p.is_dir() && !hidden {
                    assert!(
                        std::fs::read_dir(&p).unwrap().next().is_none(),
                        "{} is not empty",
                        p.display()
                    );
                }
            }
        }
    }
}

fn sig_path(archive: &Path) -> PathBuf {
    let mut s = archive.to_path_buf().into_os_string();
    s.push(".minisig");
    PathBuf::from(s)
}

#[tokio::test]
async fn signed_and_trusted_installs_shows_verified_and_info_reports_it() {
    let e = env();
    let k = key();
    e.publish("alpha", "1.0.0", &[], Some(&k)).await;
    e.trust("team", &k).await;
    let (code, o, err) = e.run(&["plugin", "install", "alpha", "--yes"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(o.contains("signature: verified (key team, release)"), "{o}");
    assert!(e.lock().contains("verified_by = \"team\""), "{}", e.lock());
    let (code, o, _) = e.run(&["plugin", "info", "alpha"]).await;
    assert_eq!(code, 0);
    assert!(
        o.contains("signature: verified by trusted key 'team'")
            && o.contains("signature policy: if_present (1 trusted key(s))")
            && o.contains("none listed"),
        "{o}"
    );
    // the key text never appears in listings
    let (_, o, _) = e.run(&["plugin", "trust", "list"]).await;
    assert!(
        o.contains("team") && o.contains("test") && !o.contains(&k.b64()),
        "{o}"
    );
}

#[tokio::test]
async fn untrusted_key_follows_the_policy_matrix() {
    let e = env();
    let signer = key();
    e.publish("alpha", "1.0.0", &[], Some(&signer)).await;
    // empty store, if_present: skipped with a notice, installs
    let (code, o, err) = e
        .run(&["plugin", "install", "alpha", "--yes", "--force"])
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("signature: present but no trusted key is configured, not verified"),
        "{o}"
    );
    let (_, _, _) = e.run(&["plugin", "remove", "alpha"]).await;
    // a non-empty store with another key: the signature is from a key we do not trust -> error
    e.trust("someone-else", &key()).await;
    let (code, o, err) = e.run(&["plugin", "install", "alpha", "--yes"]).await;
    assert_eq!(code, 1, "{o}");
    assert!(err.contains("a key you do not trust"), "{err}");
    assert_eq!(e.installed_version("alpha"), None);
    // required with an empty store and a signature present: error too
    let (code, _, err) = e
        .run_env(
            &[("PIPISHRIMP_PLUGIN_SIGNATURES", "required")],
            &["plugin", "install", "alpha", "--yes"],
        )
        .await;
    assert_eq!(code, 1);
    assert!(err.contains("a key you do not trust"), "{err}");
}

#[tokio::test]
async fn tampered_archive_behind_a_valid_sha_and_a_malicious_index_is_refused() {
    let e = env();
    let k = key();
    let archive = e.publish("alpha", "1.0.0", &[], Some(&k)).await;
    e.trust("team", &k).await;
    // evil package with the same name/version but extra permissions
    let evil_out = e.work.path().join("evil");
    let d = e.src("alpha", "1.0.0", &["evil.example"]);
    let (code, o, err) = e
        .run(&[
            "plugin",
            "pack",
            d.to_str().unwrap(),
            "--out",
            evil_out.to_str().unwrap(),
        ])
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    let evil = evil_out.join("alpha-1.0.0.tar.gz");
    std::fs::copy(&evil, &archive).unwrap();
    // the malicious index matches the evil bytes (sha, size, permissions); the signature stays
    let mut idx: serde_json::Value =
        serde_json::from_slice(&std::fs::read(e.index()).unwrap()).unwrap();
    let bytes = std::fs::read(&archive).unwrap();
    use sha2::{Digest, Sha256};
    let sha: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let v = &mut idx["plugins"][0]["versions"][0];
    v["sha256"] = sha.into();
    v["size"] = bytes.len().into();
    v["permissions"]["network"] = serde_json::json!(["evil.example"]);
    std::fs::write(e.index(), idx.to_string()).unwrap();
    let (code, o, err) = e.run(&["plugin", "install", "alpha", "--yes"]).await;
    assert_eq!(code, 1, "{o}");
    assert!(
        err.contains("does not match the package") && !o.contains("Install plugin"),
        "{o}\n{err}"
    );
    e.assert_nothing_installed();
}

#[tokio::test]
async fn required_without_a_signature_refuses_before_anything_is_unpacked() {
    let e = env();
    e.publish("alpha", "1.0.0", &[], None).await;
    // via env
    let (code, o, err) = e
        .run_env(
            &[("PIPISHRIMP_PLUGIN_SIGNATURES", "required")],
            &["plugin", "install", "alpha", "--yes"],
        )
        .await;
    assert_eq!(code, 1, "{o}");
    assert!(
        err.contains("no signature") && err.contains("nothing was installed"),
        "{err}"
    );
    assert!(!o.contains("Install plugin"), "no consent summary: {o}");
    e.assert_nothing_installed();
    // via config.toml
    std::fs::write(
        e.cfg.path().join("config.toml"),
        "[plugins]\nsignatures = \"required\"\n",
    )
    .unwrap();
    let (code, _, err) = e.run(&["plugin", "install", "alpha", "--yes"]).await;
    assert_eq!(code, 1);
    assert!(err.contains("no signature"), "{err}");
    e.assert_nothing_installed();
    // the env override beats the config file
    let (code, o, err) = e
        .run_env(
            &[("PIPISHRIMP_PLUGIN_SIGNATURES", "if_present")],
            &["plugin", "install", "alpha", "--yes"],
        )
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("signature: none (this package is not signed)"),
        "{o}"
    );
    // an invalid value is an error, not a silent default
    let (code, _, err) = e
        .run_env(
            &[("PIPISHRIMP_PLUGIN_SIGNATURES", "sometimes")],
            &["plugin", "install", "alpha", "--yes", "--force"],
        )
        .await;
    assert_eq!(code, 1);
    assert!(err.contains("PIPISHRIMP_PLUGIN_SIGNATURES"), "{err}");
}

#[tokio::test]
async fn off_ignores_a_garbage_signature() {
    let e = env();
    e.publish("alpha", "1.0.0", &[], None).await;
    let mut idx: serde_json::Value =
        serde_json::from_slice(&std::fs::read(e.index()).unwrap()).unwrap();
    idx["plugins"][0]["versions"][0]["signature"] = "garbage, not a minisig".into();
    std::fs::write(e.index(), idx.to_string()).unwrap();
    std::fs::write(
        sig_path(&e.reg.path().join("alpha-1.0.0.tar.gz")),
        "more garbage",
    )
    .unwrap();
    let (code, o, err) = e
        .run_env(
            &[("PIPISHRIMP_PLUGIN_SIGNATURES", "off")],
            &["plugin", "install", "alpha", "--yes"],
        )
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(o.contains("signature: not checked"), "{o}");
    // with a key configured and the policy on, the same entry is a malformed-signature error
    e.trust("team", &key()).await;
    let (code, _, err) = e
        .run(&["plugin", "install", "alpha", "--yes", "--force"])
        .await;
    assert_eq!(code, 1);
    assert!(err.contains("malformed"), "{err}");
}

#[tokio::test]
async fn update_that_loses_its_signature_is_refused_even_with_yes() {
    let e = env();
    let k = key();
    e.publish("alpha", "1.0.0", &[], Some(&k)).await;
    e.trust("team", &k).await;
    let (code, o, err) = e.run(&["plugin", "install", "alpha", "--yes"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    // 1.1.0: same permissions (the "silent" fast path) but unsigned
    e.publish("alpha", "1.1.0", &[], None).await;
    let lock_before = e.lock();
    for args in [
        &["plugin", "update", "--yes"][..],
        &["plugin", "update"][..],
    ] {
        let (code, o, err) = e.run(args).await;
        assert_eq!(code, 2, "{o}\n{err}");
        assert!(
            err.contains("refusing to update alpha")
                && err.contains("verified with key team")
                && o.contains("WARNING"),
            "{o}\n{err}"
        );
        assert_eq!(e.installed_version("alpha").as_deref(), Some("1.0.0"));
        assert_eq!(e.lock(), lock_before);
    }
    // a signed 1.2.0 by the same key updates without a question
    e.publish("alpha", "1.2.0", &[], Some(&k)).await;
    let (code, o, err) = e.run(&["plugin", "update"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("alpha 1.0.0 -> 1.2.0") && o.contains("signature: verified (key team"),
        "{o}"
    );
    assert_eq!(e.installed_version("alpha").as_deref(), Some("1.2.0"));
    assert!(e.lock().contains("verified_by = \"team\""));
}

#[tokio::test]
async fn trust_roundtrip_preserves_the_rest_of_the_config() {
    let e = env();
    std::fs::write(
        e.cfg.path().join("config.toml"),
        "provider = \"openai\"\nmodel = \"gpt-x\"\n[orchestrator]\nenabled = true\n[plugins]\nregistry = \"/somewhere/index.json\"\nsignatures = \"required\"\n",
    )
    .unwrap();
    let k = key();
    let (code, o, err) = e
        .run(&[
            "plugin",
            "trust",
            "add",
            "team",
            &k.b64(),
            "--comment",
            "ours",
        ])
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    // a .pub file works as the argument
    let pubfile = e.work.path().join("other.pub");
    let k2 = key();
    std::fs::write(
        &pubfile,
        format!("untrusted comment: minisign public key\n{}\n", k2.b64()),
    )
    .unwrap();
    let (code, o, err) = e
        .run(&[
            "plugin",
            "trust",
            "add",
            "second",
            pubfile.to_str().unwrap(),
        ])
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    // garbage and duplicates fail without touching the file
    let before = std::fs::read_to_string(e.cfg.path().join("config.toml")).unwrap();
    for args in [
        vec!["plugin", "trust", "add", "bad", "not-a-key"],
        vec!["plugin", "trust", "add", "", "RWQxyz"],
        vec!["plugin", "trust", "remove", "nobody"],
    ] {
        let (code, _, err) = e.run(&args).await;
        assert_eq!(code, 1, "{args:?}: {err}");
        assert!(!err.contains("panicked"), "{err}");
    }
    assert_eq!(
        before,
        std::fs::read_to_string(e.cfg.path().join("config.toml")).unwrap()
    );
    let (code, o, _) = e.run(&["plugin", "trust", "list"]).await;
    assert_eq!(code, 0);
    assert!(
        o.contains("signature policy: required")
            && o.contains("team")
            && o.contains("ours")
            && o.contains("second")
            && !o.contains(&k.b64())
            && !o.contains(&k2.b64()),
        "{o}"
    );
    let (code, o, err) = e.run(&["plugin", "trust", "remove", "team"]).await;
    assert_eq!(code, 0, "{o}\n{err}");
    let cfg: toml::Value =
        toml::from_str(&std::fs::read_to_string(e.cfg.path().join("config.toml")).unwrap())
            .unwrap();
    assert_eq!(cfg["provider"].as_str(), Some("openai"));
    assert_eq!(cfg["orchestrator"]["enabled"].as_bool(), Some(true));
    assert_eq!(
        cfg["plugins"]["registry"].as_str(),
        Some("/somewhere/index.json")
    );
    assert_eq!(cfg["plugins"]["signatures"].as_str(), Some("required"));
    let keys = cfg["plugins"]["trusted_keys"].as_array().unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0]["id"].as_str(), Some("second"));
}

#[tokio::test]
async fn pack_signature_roundtrip() {
    let e = env();
    let k = key();
    let d = e.src("alpha", "1.0.0", &[]);
    let args = |extra: &[&str]| {
        let mut v = vec![
            "plugin".to_string(),
            "pack".into(),
            d.to_str().unwrap().into(),
            "--out".into(),
            e.reg.path().to_str().unwrap().into(),
            "--index".into(),
            e.index().to_str().unwrap().into(),
        ];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let run = |extra: Vec<String>| {
        let e = &e;
        async move {
            let refs: Vec<&str> = extra.iter().map(String::as_str).collect();
            e.run(&refs).await
        }
    };
    // unsigned: prints how to sign
    let (code, o, err) = run(args(&[])).await;
    assert_eq!(code, 0, "{o}\n{err}");
    let archive = e.reg.path().join("alpha-1.0.0.tar.gz");
    assert!(
        o.contains("unsigned. To sign: minisign -S -m")
            && o.contains(&format!("--signature {}.minisig", archive.display())),
        "{o}"
    );
    // sign (outside the CLI) and embed
    let sigfile = e.work.path().join("alpha.minisig");
    std::fs::write(&sigfile, k.sign(&std::fs::read(&archive).unwrap())).unwrap();
    let (code, o, err) = run(args(&["--signature", sigfile.to_str().unwrap()])).await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("well-formed but was not checked") && o.contains("embedded in the entry"),
        "no trusted key yet: {o}"
    );
    let idx: serde_json::Value =
        serde_json::from_slice(&std::fs::read(e.index()).unwrap()).unwrap();
    assert_eq!(
        idx["plugins"][0]["versions"][0]["signature"].as_str(),
        Some(std::fs::read_to_string(&sigfile).unwrap().as_str())
    );
    // with the key trusted, pack verifies it against the archive
    e.trust("team", &k).await;
    let (code, o, err) = run(args(&["--signature", sigfile.to_str().unwrap()])).await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("signature verified with trusted key 'team'"),
        "{o}"
    );
    // re-packing without --signature keeps the signature of the same bytes
    let (code, _, _) = run(args(&[])).await;
    assert_eq!(code, 0);
    let idx: serde_json::Value =
        serde_json::from_slice(&std::fs::read(e.index()).unwrap()).unwrap();
    assert!(idx["plugins"][0]["versions"][0]["signature"].is_string());
    // and the result installs under `required`
    let (code, o, err) = e
        .run_env(
            &[("PIPISHRIMP_PLUGIN_SIGNATURES", "required")],
            &["plugin", "install", "alpha", "--yes"],
        )
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(o.contains("signature: verified (key team"), "{o}");
    // a signature of other bytes is refused (the key is trusted so it can be checked)
    let stale = e.work.path().join("stale.minisig");
    std::fs::write(&stale, k.sign(b"some older archive")).unwrap();
    let (code, _, err) = run(args(&["--signature", stale.to_str().unwrap()])).await;
    assert_eq!(code, 1);
    assert!(err.contains("does not match"), "{err}");
    // malformed and oversize signature files are clean errors
    let junk = e.work.path().join("junk.minisig");
    std::fs::write(&junk, "not a signature").unwrap();
    let (code, _, err) = run(args(&["--signature", junk.to_str().unwrap()])).await;
    assert_eq!(code, 1);
    assert!(err.contains("not a valid minisign signature"), "{err}");
    std::fs::write(&junk, vec![b'x'; 10_000]).unwrap();
    let (code, _, err) = run(args(&["--signature", junk.to_str().unwrap()])).await;
    assert_eq!(code, 1);
    assert!(
        err.contains("larger than") && !err.contains("panicked"),
        "{err}"
    );
    let (code, _, err) = run(args(&["--signature", "/nonexistent/x.minisig"])).await;
    assert_eq!(code, 1);
    assert!(err.contains("error:"), "{err}");
}

#[tokio::test]
async fn signature_url_over_http_404_is_unsigned_oversize_is_rejected() {
    let e = env();
    let k = key();
    let archive = e.publish("alpha", "1.0.0", &[], Some(&k)).await;
    e.trust("team", &k).await;
    let server = MockServer::start().await;
    let bytes = std::fs::read(&archive).unwrap();
    let sig = std::fs::read(sig_path(&archive)).unwrap();
    let get = |p: &str, t: ResponseTemplate| {
        Mock::given(method("GET"))
            .and(path(p.to_string()))
            .respond_with(t)
    };
    get(
        "/alpha-1.0.0.tar.gz",
        ResponseTemplate::new(200).set_body_bytes(bytes),
    )
    .mount(&server)
    .await;
    get(
        "/good.minisig",
        ResponseTemplate::new(200).set_body_bytes(sig),
    )
    .mount(&server)
    .await;
    get(
        "/huge.minisig",
        ResponseTemplate::new(200).set_body_bytes(vec![b'a'; 9000]),
    )
    .mount(&server)
    .await;
    get(
        "/old",
        ResponseTemplate::new(302).insert_header("location", "/good.minisig"),
    )
    .mount(&server)
    .await;
    // an http registry whose index points at the mock server
    let mut idx: serde_json::Value =
        serde_json::from_slice(&std::fs::read(e.index()).unwrap()).unwrap();
    idx["plugins"][0]["versions"][0]["url"] = format!("{}/alpha-1.0.0.tar.gz", server.uri()).into();
    let serve_index = |sig_url: Option<&str>| {
        let mut i = idx.clone();
        if let Some(u) = sig_url {
            i["plugins"][0]["versions"][0]["signatureUrl"] = u.into();
        }
        i.to_string()
    };
    for (p, body) in [
        ("/idx-good.json", serve_index(Some("/good.minisig"))),
        ("/idx-redirect.json", serve_index(Some("/old"))),
        ("/idx-huge.json", serve_index(Some("/huge.minisig"))),
        ("/idx-missing.json", serve_index(Some("/missing.minisig"))),
        ("/idx-default.json", serve_index(None)),
    ] {
        get(p, ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
    }
    let try_it = |index: &'static str, policy: &'static str| {
        let (e, uri) = (&e, server.uri());
        async move {
            e.run_env(
                &[
                    ("PIPISHRIMP_PLUGIN_INDEX", &format!("{uri}/{index}")),
                    ("PIPISHRIMP_ALLOW_INSECURE_PLUGIN_SOURCES", "1"),
                    ("PIPISHRIMP_PLUGIN_SIGNATURES", policy),
                ],
                &["plugin", "install", "alpha", "--yes", "--force"],
            )
            .await
        }
    };
    let (code, o, err) = try_it("idx-huge.json", "if_present").await;
    assert_eq!(code, 1, "{o}");
    assert!(
        err.contains("could not obtain the package signature") && err.contains("larger than"),
        "{err}"
    );
    e.assert_nothing_installed();
    // 404 on the explicit url and on the default location = unsigned: fine for if_present,
    // refused for required
    for idx in ["idx-missing.json", "idx-default.json"] {
        let (code, _, err) = try_it(idx, "required").await;
        assert_eq!(code, 1, "{idx}");
        assert!(err.contains("no signature"), "{idx}: {err}");
        e.assert_nothing_installed();
    }
    let (code, o, err) = try_it("idx-missing.json", "if_present").await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(
        o.contains("signature: none (this package is not signed)"),
        "{o}"
    );
    let _ = e.run(&["plugin", "remove", "alpha"]).await;
    // good url, and a redirect to it
    for idx in ["idx-good.json", "idx-redirect.json"] {
        let (code, o, err) = try_it(idx, "required").await;
        assert_eq!(code, 0, "{idx}: {o}\n{err}");
        assert!(o.contains("signature: verified (key team"), "{idx}: {o}");
        let _ = e.run(&["plugin", "remove", "alpha"]).await;
    }
    // plain http without the opt-in is refused for the package already
    let (code, _, err) = e
        .run_env(
            &[(
                "PIPISHRIMP_PLUGIN_INDEX",
                &format!("{}/idx-good.json", server.uri()),
            )],
            &["plugin", "install", "alpha", "--yes"],
        )
        .await;
    assert_eq!(code, 1);
    assert!(err.contains("plain http"), "{err}");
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

/// `tools/build-plugin-index.sh` embeds an existing `<archive>.minisig` and keeps it on later runs.
#[tokio::test]
async fn build_script_picks_up_a_signature_next_to_the_archive() {
    let e = env();
    let k = key();
    let copy = e.work.path().join("registry");
    copy_dir(&repo_root().join("packaging/plugin-registry"), &copy);
    let archive = copy.join("packages/docs-skills-1.0.0.tar.gz");
    let sig = k.sign(&std::fs::read(&archive).unwrap());
    std::fs::write(sig_path(&archive), &sig).unwrap();
    let script = repo_root().join("tools/build-plugin-index.sh");
    let shells: Vec<&str> = if Path::new("/bin/dash").exists() {
        vec!["sh", "/bin/dash"]
    } else {
        vec!["sh"]
    };
    for shell in shells {
        let o = Command::new(shell)
            .arg(&script)
            .arg(&copy)
            .env("PIPISHRIMP_BIN", env!("CARGO_BIN_EXE_pipishrimp"))
            .env("PIPISHRIMP_CONFIG_DIR", e.cfg.path())
            .env("PIPI_SHRIMP_DATA_DIR", e.data.path())
            .output()
            .await
            .unwrap();
        assert!(
            o.status.success(),
            "{shell}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        let idx: serde_json::Value =
            serde_json::from_slice(&std::fs::read(copy.join("index.json")).unwrap()).unwrap();
        let docs = idx["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "docs-skills")
            .unwrap();
        assert_eq!(
            docs["versions"][0]["signature"].as_str(),
            Some(sig.as_str()),
            "{shell}"
        );
    }
    // installing from that registry with the key trusted verifies the embedded signature
    e.trust("team", &k).await;
    let (code, o, err) = e
        .run_env(
            &[
                (
                    "PIPISHRIMP_PLUGIN_INDEX",
                    copy.join("index.json").to_str().unwrap(),
                ),
                ("PIPISHRIMP_PLUGIN_SIGNATURES", "required"),
            ],
            &["plugin", "install", "docs-skills", "--yes"],
        )
        .await;
    assert_eq!(code, 0, "{o}\n{err}");
    assert!(o.contains("signature: verified (key team"), "{o}");
    // a stale signature (for other bytes) of a trusted key stops the script
    std::fs::write(sig_path(&archive), k.sign(b"other bytes")).unwrap();
    let o = Command::new("sh")
        .arg(&script)
        .arg(&copy)
        .env("PIPISHRIMP_BIN", env!("CARGO_BIN_EXE_pipishrimp"))
        .env("PIPISHRIMP_CONFIG_DIR", e.cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", e.data.path())
        .output()
        .await
        .unwrap();
    assert!(!o.status.success());
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("does not match"),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
}
