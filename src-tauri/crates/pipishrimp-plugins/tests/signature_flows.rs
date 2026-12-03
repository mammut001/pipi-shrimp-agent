//! Signature verification wired into the registry install/update path: policy matrix, tamper
//! detection, update guard, signature fetching (local test HTTP server). Keys are generated in
//! memory; no network, no keychain, temp dirs only.

use pipishrimp_plugins::client::{load_index, resolve, LoadOpts, ResolvedEntry};
use pipishrimp_plugins::fetch::{fetch_signature, FetchConfig, FetchError, RegistrySource};
use pipishrimp_plugins::index::{Index, IndexVersion};
use pipishrimp_plugins::pack::{attach_signature, merge_into_index, pack};
use pipishrimp_plugins::registry_install::{
    apply_update, entry_consent_text, install_consented, install_from_registry, plan_updates, Ctx,
    UpdateOutcome, UpdateStatus,
};
use pipishrimp_plugins::*;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const VER: &str = "0.5.0";

struct Signer {
    pk: minisign::PublicKey,
    sk: minisign::SecretKey,
}

fn signer() -> Signer {
    let kp = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    Signer {
        pk: kp.pk,
        sk: kp.sk,
    }
}

impl Signer {
    fn trusted(&self, id: &str) -> TrustedKey {
        TrustedKey {
            id: id.into(),
            public_key_base64: self.pk.to_base64(),
            comment: None,
        }
    }
    fn sign(&self, data: &[u8]) -> String {
        minisign::sign(
            Some(&self.pk),
            &self.sk,
            Cursor::new(data),
            Some("release 1"),
            Some("test"),
        )
        .unwrap()
        .to_string()
    }
}

struct Env {
    t: tempfile::TempDir,
    paths: Paths,
    reg: PathBuf,
}

fn env() -> Env {
    let t = tempfile::tempdir().unwrap();
    let paths = Paths {
        config_dir: t.path().join("cfg"),
        data_dir: t.path().join("data"),
    };
    let reg = t.path().join("registry");
    fs::create_dir_all(&reg).unwrap();
    Env { t, paths, reg }
}

fn cfg() -> FetchConfig {
    let mut c = FetchConfig::new(VER);
    c.allow_insecure = true;
    c
}

fn reserved() -> Vec<String> {
    vec!["help".into()]
}

fn make_pkg(root: &Path, name: &str, version: &str, network: &[&str]) -> PathBuf {
    let d = root.join(format!("src-{name}-{version}"));
    fs::create_dir_all(d.join("commands")).unwrap();
    fs::write(
        d.join("commands/hello.md"),
        format!("Hello {name} {version}"),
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
            "[plugin]\nname = \"{name}\"\nversion = \"{version}\"\n\
             [compat]\npipishrimp = \">=0.0.1\"\nprotocol = 1\n\
             [[commands]]\nname = \"hello\"\nfile = \"commands/hello.md\"\n\
             [permissions]\nnetwork = [{net}]\n"
        ),
    )
    .unwrap();
    d
}

/// Pack and publish; with `signer`, writes `<archive>.minisig` next to it (the default location)
/// unless `inline` is set, in which case the signature goes into the index entry.
fn publish(e: &Env, src: &Path, signer: Option<&Signer>, inline: bool) -> PathBuf {
    let mut p = pack(src, &e.reg, None, &reserved()).unwrap();
    if let Some(s) = signer {
        let sig = s.sign(&fs::read(&p.file).unwrap());
        if inline {
            attach_signature(&mut p.entry, &sig);
        } else {
            let mut name = p.file.file_name().unwrap().to_os_string();
            name.push(".minisig");
            fs::write(e.reg.join(name), sig).unwrap();
        }
    }
    merge_into_index(&e.reg.join("index.json"), &p.entry, "2026-01-01").unwrap();
    p.file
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

fn sigcfg(policy: SignaturePolicy, keys: &[&Signer]) -> SignatureConfig {
    SignatureConfig::new(
        policy,
        keys.iter()
            .enumerate()
            .map(|(i, s)| s.trusted(&format!("key{i}"))),
    )
}

fn ctx<'a>(e: &'a Env, f: &'a FetchConfig, r: &'a [String], s: &'a SignatureConfig) -> Ctx<'a> {
    Ctx {
        paths: &e.paths,
        cli_version: VER,
        reserved_commands: r,
        fetch: f,
        offline: false,
        signatures: s,
    }
}

async fn try_install(
    e: &Env,
    spec: &str,
    s: &SignatureConfig,
) -> (anyhow::Result<Option<InstallReport>>, String) {
    let (f, r) = (cfg(), reserved());
    let en = entry(e, spec).await;
    let mut out = Vec::new();
    let res = install_from_registry(&ctx(e, &f, &r, s), &en, Consent::Yes, false, &mut out).await;
    (res, String::from_utf8(out).unwrap())
}

fn nothing_written(e: &Env) {
    assert!(!e.paths.plugin_dir("alpha").exists(), "plugin dir exists");
    assert!(!e.paths.state_file().exists());
    assert!(!e.paths.lock_file().exists());
    let tmp = e.paths.tmp_dir();
    assert!(
        !tmp.exists() || fs::read_dir(tmp).unwrap().next().is_none(),
        "temp dir not empty"
    );
}

#[tokio::test]
async fn signed_and_trusted_installs_and_records_the_key() {
    for inline in [false, true] {
        let e = env();
        let s = signer();
        publish(
            &e,
            &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
            Some(&s),
            inline,
        );
        let (res, out) = try_install(&e, "alpha", &sigcfg(SignaturePolicy::Required, &[&s])).await;
        res.unwrap().unwrap();
        assert!(
            out.contains("signature: verified (key key0, release 1)"),
            "{out}"
        );
        let lock = state::load_lock(&e.paths).unwrap();
        assert_eq!(lock.plugins[0].verified_by.as_deref(), Some("key0"));
    }
}

struct Case {
    signer: Option<&'static str>, // "trusted" | "other" | none
    policy: SignaturePolicy,
    keys: &'static str,   // "trusted" | "none" | "other"
    expect: &'static str, // substring of the install output, or "ERR:<substring>"
}

#[tokio::test]
async fn policy_matrix() {
    let (trusted, other) = (signer(), signer());
    use SignaturePolicy::*;
    let c = |signer, policy, keys, expect| Case {
        signer,
        policy,
        keys,
        expect,
    };
    let cases = [
        c(Some("trusted"), IfPresent, "trusted", "signature: verified"),
        c(Some("trusted"), Required, "trusted", "signature: verified"),
        c(
            None,
            IfPresent,
            "trusted",
            "signature: none (this package is not signed)",
        ),
        c(
            None,
            IfPresent,
            "none",
            "signature: none (this package is not signed)",
        ),
        c(None, Required, "trusted", "ERR:no signature"),
        c(
            Some("trusted"),
            IfPresent,
            "none",
            "signature: present but no trusted key is configured, not verified",
        ),
        c(
            Some("trusted"),
            Required,
            "none",
            "ERR:no trusted signing keys",
        ),
        c(
            Some("other"),
            IfPresent,
            "trusted",
            "ERR:a key you do not trust",
        ),
        c(
            Some("other"),
            Required,
            "trusted",
            "ERR:a key you do not trust",
        ),
        c(Some("other"), IfPresent, "other", "signature: verified"),
        c(Some("trusted"), Off, "trusted", "signature: not checked"),
        c(None, Off, "none", "signature: not checked"),
    ];
    for (i, c) in cases.iter().enumerate() {
        let e = env();
        let who = match c.signer {
            Some("trusted") => Some(&trusted),
            Some(_) => Some(&other),
            None => None,
        };
        publish(&e, &make_pkg(e.t.path(), "alpha", "1.0.0", &[]), who, false);
        let keys: Vec<&Signer> = match c.keys {
            "trusted" => vec![&trusted],
            "other" => vec![&other],
            _ => vec![],
        };
        let (res, out) = try_install(&e, "alpha", &sigcfg(c.policy, &keys)).await;
        match c.expect.strip_prefix("ERR:") {
            Some(want) => {
                let err = format!("{:#}", res.unwrap_err());
                assert!(err.contains(want), "case {i}: {err}");
                nothing_written(&e);
            }
            None => {
                res.unwrap_or_else(|er| panic!("case {i}: {er:#}")).unwrap();
                assert!(out.contains(c.expect), "case {i}: {out}");
            }
        }
    }
}

#[tokio::test]
async fn tampered_archive_with_a_matching_sha_fails_the_signature() {
    let e = env();
    let s = signer();
    let file = publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
        Some(&s),
        false,
    );
    // A malicious registry swaps the archive for another valid package and fixes the index
    // sha256 and size so the integrity check passes; the signature no longer matches.
    let evil = pack(
        &make_pkg(e.t.path(), "alpha", "1.0.0", &["evil.example"]),
        &e.t.path().join("evil"),
        None,
        &reserved(),
    )
    .unwrap();
    fs::copy(&evil.file, &file).unwrap();
    let mut idx = Index::parse(&fs::read_to_string(e.reg.join("index.json")).unwrap()).unwrap();
    idx.plugins[0].versions[0].sha256 = evil.sha256.clone();
    idx.plugins[0].versions[0].size = evil.size;
    idx.plugins[0].versions[0].permissions = evil.entry.versions[0].permissions.clone();
    fs::write(
        e.reg.join("index.json"),
        serde_json::to_string(&idx).unwrap(),
    )
    .unwrap();
    for policy in [SignaturePolicy::IfPresent, SignaturePolicy::Required] {
        let (res, _) = try_install(&e, "alpha", &sigcfg(policy, &[&s])).await;
        let err = format!("{:#}", res.unwrap_err());
        assert!(err.contains("does not match the package"), "{err}");
        nothing_written(&e);
    }
    // with signatures off the (internally consistent) malicious package installs: that is
    // what `off` means
    let (res, _) = try_install(&e, "alpha", &sigcfg(SignaturePolicy::Off, &[&s])).await;
    res.unwrap().unwrap();
}

fn publish_garbage_signature(e: &Env) {
    let p = pack(
        &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
        &e.reg,
        None,
        &reserved(),
    )
    .unwrap();
    let mut ent = p.entry.clone();
    ent.versions[0].signature = Some("this is not a signature".into());
    merge_into_index(&e.reg.join("index.json"), &ent, "2026-01-01").unwrap();
}

#[tokio::test]
async fn off_ignores_a_garbage_signature() {
    let e = env();
    publish_garbage_signature(&e);
    let (res, out) = try_install(&e, "alpha", &sigcfg(SignaturePolicy::Off, &[])).await;
    res.unwrap().unwrap();
    assert!(out.contains("signature: not checked"), "{out}");
    // the same garbage under if_present with a key is a malformed-signature error
    let e2 = env();
    let s = signer();
    publish_garbage_signature(&e2);
    let (res, _) = try_install(&e2, "alpha", &sigcfg(SignaturePolicy::IfPresent, &[&s])).await;
    assert!(format!("{:#}", res.unwrap_err()).contains("malformed"));
    nothing_written(&e2);
}

#[tokio::test]
async fn consent_hint_and_tui_install_report() {
    let e = env();
    let s = signer();
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
        Some(&s),
        true,
    );
    let en = entry(&e, "alpha").await;
    let c = sigcfg(SignaturePolicy::IfPresent, &[&s]);
    let t = entry_consent_text(&en, &c);
    assert!(
        t.contains("signature: listed in the registry entry; verified"),
        "{t}"
    );
    let t = entry_consent_text(&en, &sigcfg(SignaturePolicy::IfPresent, &[]));
    assert!(t.contains("no trusted key is configured"), "{t}");
    let t = entry_consent_text(&en, &sigcfg(SignaturePolicy::Off, &[]));
    assert!(t.contains("signature: not checked"), "{t}");
    let (f, r) = (cfg(), reserved());
    let (rep, sig) = install_consented(&ctx(&e, &f, &r, &c), &en).await.unwrap();
    assert_eq!(rep.name, "alpha");
    assert_eq!(sig.verified_by(), Some("key0"));
}

// ---------------------------------------------------------------- update guard

async fn available(e: &Env) -> ResolvedEntry {
    let l = load_index(&e.paths, &source(e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let items = plan_updates(&e.paths, &l, VER, Some("alpha")).unwrap();
    match &items[0].status {
        UpdateStatus::Available { entry, .. } => (**entry).clone(),
        o => panic!("{o:?}"),
    }
}

#[tokio::test]
async fn update_losing_its_signature_is_not_silent() {
    let (s, s2) = (signer(), signer());
    let cfg2 = sigcfg(SignaturePolicy::IfPresent, &[&s, &s2]);
    let (f, r) = (cfg(), reserved());
    // v1 signed by key0; v2 unsigned (permissions unchanged: the fast path)
    let e = env();
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
        Some(&s),
        false,
    );
    try_install(&e, "alpha", &cfg2).await.0.unwrap().unwrap();
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.1.0", &[]),
        None,
        false,
    );
    let en = available(&e).await;
    let lock_before = fs::read_to_string(e.paths.lock_file()).unwrap();
    // --yes and non-interactive do not bypass it
    for consent in [Consent::Yes, Consent::NonInteractive] {
        let mut out = Vec::new();
        let o = apply_update(&ctx(&e, &f, &r, &cfg2), &en, consent, &mut out)
            .await
            .unwrap();
        assert!(matches!(o, UpdateOutcome::SignatureRefused(_)), "{o:?}");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("WARNING") && text.contains("key0"), "{text}");
    }
    assert_eq!(
        fs::read_to_string(e.paths.lock_file()).unwrap(),
        lock_before
    );
    assert_eq!(
        state::load_state(&e.paths).unwrap().plugins["alpha"].version,
        "1.0.0"
    );
    // an interactive "no" declines
    let mut no = Cursor::new(b"n\n".to_vec());
    let o = apply_update(
        &ctx(&e, &f, &r, &cfg2),
        &en,
        Consent::Prompt(&mut no),
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(o, UpdateOutcome::Declined);
    // an interactive "yes" updates and the lock no longer says verified
    let mut yes = Cursor::new(b"y\n".to_vec());
    let o = apply_update(
        &ctx(&e, &f, &r, &cfg2),
        &en,
        Consent::Prompt(&mut yes),
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert!(matches!(o, UpdateOutcome::Updated { .. }), "{o:?}");
    assert_eq!(
        state::load_lock(&e.paths).unwrap().plugins[0].verified_by,
        None
    );
}

#[tokio::test]
async fn update_changing_key_keeping_key_or_invalid() {
    let (s, s2) = (signer(), signer());
    let cfg2 = sigcfg(SignaturePolicy::IfPresent, &[&s, &s2]);
    let (f, r) = (cfg(), reserved());

    // key change: v1 by key0, v2 by key1
    let e = env();
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
        Some(&s),
        false,
    );
    try_install(&e, "alpha", &cfg2).await.0.unwrap().unwrap();
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.1.0", &[]),
        Some(&s2),
        false,
    );
    let en = available(&e).await;
    let o = apply_update(&ctx(&e, &f, &r, &cfg2), &en, Consent::Yes, &mut Vec::new())
        .await
        .unwrap();
    let UpdateOutcome::SignatureRefused(why) = o else {
        panic!("{o:?}")
    };
    assert!(why.contains("key0") && why.contains("key1"), "{why}");

    // same key: proceeds silently and keeps verified_by
    let e = env();
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
        Some(&s),
        false,
    );
    try_install(&e, "alpha", &cfg2).await.0.unwrap().unwrap();
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.1.0", &[]),
        Some(&s),
        true,
    );
    let en = available(&e).await;
    let mut out = Vec::new();
    let o = apply_update(
        &ctx(&e, &f, &r, &cfg2),
        &en,
        Consent::NonInteractive,
        &mut out,
    )
    .await
    .unwrap();
    assert!(matches!(o, UpdateOutcome::Updated { .. }), "{o:?}");
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("signature: verified (key key0"), "{text}");
    assert_eq!(
        state::load_lock(&e.paths).unwrap().plugins[0]
            .verified_by
            .as_deref(),
        Some("key0")
    );

    // an update whose signature is invalid is an error, never a question
    let e = env();
    publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
        Some(&s),
        false,
    );
    try_install(&e, "alpha", &cfg2).await.0.unwrap().unwrap();
    let evil = signer();
    let cfg3 = sigcfg(SignaturePolicy::IfPresent, &[&s, &evil]);
    // signed by a key we trust, but over other bytes
    let p = publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.1.0", &[]),
        Some(&evil),
        false,
    );
    let mut sigp = p.clone().into_os_string();
    sigp.push(".minisig");
    fs::write(PathBuf::from(sigp), evil.sign(b"something else")).unwrap();
    let en = available(&e).await;
    let err = apply_update(&ctx(&e, &f, &r, &cfg3), &en, Consent::Yes, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("signature check failed"),
        "{err:#}"
    );
    assert_eq!(
        state::load_state(&e.paths).unwrap().plugins["alpha"].version,
        "1.0.0"
    );
}

// ---------------------------------------------------------------- fetching

fn version_with(url: &str, sig_url: Option<&str>) -> IndexVersion {
    let mut v = Index::parse(
        &serde_json::json!({"schema":1,"plugins":[{"name":"p","versions":[{
            "version":"1.0.0","url":url,"sha256":"0".repeat(64),"size":10,
            "provides":{"commands":["hello"]}}]}]})
        .to_string(),
    )
    .unwrap()
    .plugins
    .remove(0)
    .versions
    .remove(0);
    v.signature_url = sig_url.map(String::from);
    v
}

async fn mount_get(server: &MockServer, p: &str, t: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(t)
        .mount(server)
        .await;
}

#[tokio::test]
async fn fetch_signature_rules() {
    let server = MockServer::start().await;
    let base = RegistrySource::Remote(format!("{}/r/index.json", server.uri()));
    let policy = SignaturePolicy::IfPresent;
    mount_get(
        &server,
        "/r/p-1.0.0.tar.gz.minisig",
        ResponseTemplate::new(200).set_body_string("SIGTEXT\n"),
    )
    .await;
    mount_get(
        &server,
        "/r/huge.minisig",
        ResponseTemplate::new(200).set_body_bytes(vec![b'a'; 5000]),
    )
    .await;
    mount_get(
        &server,
        "/r/server-error.minisig",
        ResponseTemplate::new(500),
    )
    .await;
    mount_get(
        &server,
        "/r/hop",
        ResponseTemplate::new(302).insert_header("location", "ftp://x/y"),
    )
    .await;
    mount_get(
        &server,
        "/r/loop",
        ResponseTemplate::new(302).insert_header("location", "/r/loop"),
    )
    .await;
    mount_get(
        &server,
        "/r/final.minisig",
        ResponseTemplate::new(200).set_body_string("VIA-REDIRECT"),
    )
    .await;
    mount_get(
        &server,
        "/r/start",
        ResponseTemplate::new(302).insert_header("location", "/r/final.minisig"),
    )
    .await;
    let f = cfg();

    // default location <url>.minisig
    let v = version_with("p-1.0.0.tar.gz", None);
    assert_eq!(
        fetch_signature(&base, &v, &f, false, policy)
            .await
            .unwrap()
            .as_deref(),
        Some("SIGTEXT\n")
    );
    // 404 = unsigned (default and explicit)
    let v = version_with("missing-1.0.0.tar.gz", None);
    assert_eq!(
        fetch_signature(&base, &v, &f, false, policy).await.unwrap(),
        None
    );
    let v = version_with("p-1.0.0.tar.gz", Some("nope.minisig"));
    assert_eq!(
        fetch_signature(&base, &v, &f, false, policy).await.unwrap(),
        None
    );
    // oversize and server errors are errors, not "unsigned"
    let v = version_with("p-1.0.0.tar.gz", Some("huge.minisig"));
    assert!(matches!(
        fetch_signature(&base, &v, &f, false, policy).await,
        Err(FetchError::TooLarge(4096))
    ));
    let v = version_with("p-1.0.0.tar.gz", Some("server-error.minisig"));
    assert!(matches!(
        fetch_signature(&base, &v, &f, false, policy).await,
        Err(FetchError::Status(500, _))
    ));
    // redirect rules: followed within https/limits, refused otherwise
    let v = version_with("p-1.0.0.tar.gz", Some("start"));
    assert_eq!(
        fetch_signature(&base, &v, &f, false, policy)
            .await
            .unwrap()
            .as_deref(),
        Some("VIA-REDIRECT")
    );
    let v = version_with("p-1.0.0.tar.gz", Some("hop"));
    assert!(matches!(
        fetch_signature(&base, &v, &f, false, policy).await,
        Err(FetchError::Redirect(_))
    ));
    let v = version_with("p-1.0.0.tar.gz", Some("loop"));
    assert!(matches!(
        fetch_signature(&base, &v, &f, false, policy).await,
        Err(FetchError::Redirect(_))
    ));
    // plain http without the opt-in is refused
    let mut strict = cfg();
    strict.allow_insecure = false;
    let v = version_with("p-1.0.0.tar.gz", None);
    assert!(matches!(
        fetch_signature(&base, &v, &strict, false, policy).await,
        Err(FetchError::Insecure(_))
    ));
    // offline never reaches the network for a remote signature
    assert!(matches!(
        fetch_signature(&base, &v, &f, true, policy).await,
        Err(FetchError::Offline(_))
    ));
    // off: nothing is fetched, even with an inline signature
    let mut v = version_with("p-1.0.0.tar.gz", None);
    v.signature = Some("x".into());
    assert_eq!(
        fetch_signature(&base, &v, &f, false, SignaturePolicy::Off)
            .await
            .unwrap(),
        None
    );
    // inline wins over a url, without a request
    let before = server.received_requests().await.unwrap().len();
    assert_eq!(
        fetch_signature(&base, &v, &f, false, policy)
            .await
            .unwrap()
            .as_deref(),
        Some("x")
    );
    assert_eq!(server.received_requests().await.unwrap().len(), before);
    // a remote registry may not point the signature at local files
    let v = version_with("p-1.0.0.tar.gz", Some("file:///etc/passwd"));
    assert!(matches!(
        fetch_signature(&base, &v, &f, false, policy).await,
        Err(FetchError::BadLocation(_))
    ));
}

#[tokio::test]
async fn remote_registry_end_to_end_signature_over_http() {
    let e = env();
    let s = signer();
    let file = publish(
        &e,
        &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
        Some(&s),
        false,
    );
    let server = MockServer::start().await;
    let ok = |b: Vec<u8>| ResponseTemplate::new(200).set_body_bytes(b);
    mount_get(
        &server,
        "/index.json",
        ok(fs::read(e.reg.join("index.json")).unwrap()),
    )
    .await;
    mount_get(&server, "/alpha-1.0.0.tar.gz", ok(fs::read(&file).unwrap())).await;
    let mut sigp = file.clone().into_os_string();
    sigp.push(".minisig");
    mount_get(
        &server,
        "/alpha-1.0.0.tar.gz.minisig",
        ok(fs::read(PathBuf::from(sigp)).unwrap()),
    )
    .await;
    let src = RegistrySource::Remote(format!("{}/index.json", server.uri()));
    let f = cfg();
    let l = load_index(&e.paths, &src, &f, &LoadOpts::default())
        .await
        .unwrap();
    let en = resolve(&l, "alpha", VER).unwrap();
    let c = sigcfg(SignaturePolicy::Required, &[&s]);
    let r = reserved();
    let mut out = Vec::new();
    install_from_registry(&ctx(&e, &f, &r, &c), &en, Consent::Yes, false, &mut out)
        .await
        .unwrap()
        .unwrap();
    assert!(String::from_utf8(out)
        .unwrap()
        .contains("signature: verified"));
}

#[test]
fn index_fields_validate_and_roundtrip() {
    let doc = |extra: serde_json::Value| {
        let mut v = serde_json::json!({
            "version":"1.0.0","url":"a.tar.gz","sha256":"0".repeat(64),"size":10,
            "provides":{"commands":["hello"]}});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::json!({"schema":1,"plugins":[{"name":"p","versions":[v]}]}).to_string()
    };
    let ok = Index::parse(&doc(serde_json::json!({
        "signature":"untrusted comment: x\nRWQ\ntrusted comment: y\nsig\n",
        "signatureUrl":"https://h.example/a.tar.gz.minisig"})))
    .unwrap();
    let v = &ok.plugins[0].versions[0];
    assert!(v.signature.is_some() && v.signature_url.is_some());
    let back = serde_json::to_string(&ok).unwrap();
    assert!(back.contains("\"signatureUrl\"") && !back.contains("signature_url"));
    assert!(Index::parse(&doc(serde_json::json!({"signature": "a".repeat(4097)}))).is_err());
    assert!(Index::parse(&doc(serde_json::json!({"signature": ""}))).is_err());
    assert!(Index::parse(&doc(serde_json::json!({"signature": "a\u{0}b"}))).is_err());
    assert!(Index::parse(&doc(serde_json::json!({"signatureUrl": "has space"}))).is_err());
    assert!(Index::parse(&doc(serde_json::json!({"signatureUrl": ""}))).is_err());
    // old index without the fields still parses and serializes without them
    let old = Index::parse(&doc(serde_json::json!({}))).unwrap();
    assert!(!serde_json::to_string(&old).unwrap().contains("signature"));
}

#[test]
fn merge_keeps_a_signature_for_identical_bytes_but_not_for_new_bytes() {
    let e = env();
    let s = signer();
    let p = pack(
        &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
        &e.reg,
        None,
        &reserved(),
    )
    .unwrap();
    let mut signed = p.entry.clone();
    attach_signature(&mut signed, &s.sign(&fs::read(&p.file).unwrap()));
    let idx = e.reg.join("index.json");
    merge_into_index(&idx, &signed, "2026-01-01").unwrap();
    // re-pack (deterministic, same sha) without --signature keeps it
    let again = pack(
        &make_pkg(e.t.path(), "alpha", "1.0.0", &[]),
        &e.reg,
        None,
        &reserved(),
    )
    .unwrap();
    let i = merge_into_index(&idx, &again.entry, "2026-01-02").unwrap();
    assert!(i.plugins[0].versions[0].signature.is_some());
    // different bytes under the same version drop it
    let changed = pack(
        &make_pkg(e.t.path(), "alpha", "1.0.0", &["x.example"]),
        &e.reg,
        None,
        &reserved(),
    )
    .unwrap();
    let i = merge_into_index(&idx, &changed.entry, "2026-01-03").unwrap();
    assert!(i.plugins[0].versions[0].signature.is_none());
}
