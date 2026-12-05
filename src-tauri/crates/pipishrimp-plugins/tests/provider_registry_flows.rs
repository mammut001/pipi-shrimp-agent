//! Tool-provider plugins through a local (file) registry: pre-download consent, index/manifest
//! cross-checks, install, and updates that change provider rights. No network.

#![cfg(unix)]

use pipishrimp_plugins::client::{load_index, resolve, LoadOpts, ResolvedEntry};
use pipishrimp_plugins::fetch::{FetchConfig, RegistrySource};
use pipishrimp_plugins::pack::{merge_into_index, pack};
use pipishrimp_plugins::registry_install::{
    apply_update, entry_consent_text, install_from_registry, plan_updates, Ctx, UpdateOutcome,
    UpdateStatus,
};
use pipishrimp_plugins::*;
use std::fs;
use std::path::{Path, PathBuf};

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

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// A copy of a fixture package with an edited manifest (bin/ files keep their modes).
fn copy_with(e: &Env, fixture_name: &str, dir: &str, edit: impl Fn(String) -> String) -> PathBuf {
    let src = fixture(fixture_name);
    let dst = e.t.path().join(dir);
    fs::create_dir_all(dst.join("bin")).unwrap();
    fs::write(
        dst.join("plugin.toml"),
        edit(fs::read_to_string(src.join("plugin.toml")).unwrap()),
    )
    .unwrap();
    for f in fs::read_dir(src.join("bin")).unwrap() {
        let f = f.unwrap();
        fs::copy(f.path(), dst.join("bin").join(f.file_name())).unwrap();
    }
    dst
}

fn publish(e: &Env, src: &Path) {
    let p = pack(src, &e.reg, None, &[]).unwrap();
    merge_into_index(&e.reg.join("index.json"), &p.entry, "2026-01-01").unwrap();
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

fn ctx<'a>(e: &'a Env, f: &'a FetchConfig, r: &'a [String]) -> Ctx<'a> {
    Ctx {
        paths: &e.paths,
        cli_version: VER,
        reserved_commands: r,
        fetch: f,
        offline: false,
        signatures: &e.sig,
    }
}

fn text(e: &ResolvedEntry) -> String {
    entry_consent_text(e, &SignatureConfig::default())
}

#[tokio::test]
async fn pre_download_consent_for_mcp_only_provider_only_and_mixed_packages() {
    let e = env();
    publish(&e, &fixture("echo-mcp"));
    publish(&e, &fixture("echo-provider"));
    let mixed = copy_with(&e, "echo-provider", "mixed-src", |m| {
        m.replace("echo-provider", "mixed").to_string()
            + "\n[[mcp_servers]]\nname = \"srv\"\ncommand = \"python3\"\nargs = [\"-V\"]\n"
    });
    publish(&e, &mixed);

    let mcp = text(&entry(&e, "echo-mcp").await);
    assert!(mcp.contains("1 MCP server"), "{mcp}");
    assert!(
        mcp.contains("mcp servers (each starts a background process on your machine)"),
        "{mcp}"
    );
    assert!(!mcp.contains("tool providers (each"), "{mcp}");
    assert!(!mcp.contains("model sessions"), "{mcp}");

    let prov = text(&entry(&e, "echo-provider").await);
    assert!(prov.contains("provides:   1 tool provider"), "{prov}");
    assert!(
        prov.contains("each starts a background process on your machine"),
        "{prov}"
    );
    assert!(
        prov.contains("main (command and arguments are shown once the package is downloaded)"),
        "{prov}"
    );
    assert!(
        prov.contains("can start model sessions on your behalf (max permission mode: ask) (as advertised by the registry)"),
        "{prov}"
    );
    assert!(
        prov.contains("tool providers may start model sessions on your behalf; the exact limits are shown after download"),
        "{prov}"
    );
    assert!(prov.contains("NOT sandboxed"), "{prov}");
    // never the command line before the download
    assert!(!prov.contains("provider.py"), "{prov}");
    assert!(!prov.contains("prompt text only"), "{prov}");

    let mix = text(&entry(&e, "mixed").await);
    assert!(mix.contains("1 MCP server, 1 tool provider"), "{mix}");
    assert!(mix.contains("mcp servers (each starts"), "{mix}");
    assert!(mix.contains("tool providers (each starts"), "{mix}");
    assert!(mix.contains("srv (command and arguments"), "{mix}");
    assert!(mix.contains("main (command and arguments"), "{mix}");

    // a provider that cannot start sessions says so
    let nos = copy_with(&e, "echo-provider", "nosess-src", |m| {
        m.replace("echo-provider", "nosess")
            .replace("may_create_sessions = true\n", "")
    });
    publish(&e, &nos);
    let t = text(&entry(&e, "nosess").await);
    assert!(t.contains("cannot start model sessions"), "{t}");
}

#[tokio::test]
async fn install_from_a_local_registry_records_the_provider_and_shows_full_consent() {
    let e = env();
    publish(&e, &fixture("echo-provider"));
    let (f, r) = (cfg(), vec![]);
    let en = entry(&e, "echo-provider").await;
    let mut out = Vec::new();
    install_from_registry(&ctx(&e, &f, &r), &en, Consent::Yes, false, &mut out)
        .await
        .unwrap()
        .unwrap();
    // the post-download consent comes from the manifest: command line and exact limits
    let shown = String::from_utf8(out).unwrap();
    assert!(
        shown.contains("main: ./bin/provider.py --workdir {workdir}"),
        "{shown}"
    );
    assert!(shown.contains("max permission mode: ask"), "{shown}");
    let mut o = LoadOptions::new(VER, vec![]);
    o.paths = Some(e.paths.clone());
    o.workdir = Some(e.t.path().to_path_buf());
    let reg = PluginRegistry::load(o);
    assert_eq!(reg.tool_providers().len(), 1, "{:?}", reg.warnings());
}

#[tokio::test]
async fn a_package_that_differs_from_its_index_entry_is_refused() {
    let e = env();
    publish(&e, &fixture("echo-provider"));
    let (f, r) = (cfg(), vec![]);
    let idx_path = e.reg.join("index.json");
    let original: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&idx_path).unwrap()).unwrap();
    let with = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut d = original.clone();
        f(&mut d["plugins"][0]["versions"][0]["provides"]);
        d.to_string()
    };
    let edits: [(&str, String); 3] = [
        // rights lie
        (
            "rights",
            with(&|p| p["provider_rights"]["main"]["may_create_sessions"] = false.into()),
        ),
        (
            "rights",
            with(&|p| p["provider_rights"]["main"]["max_permission_mode"] = "deny".into()),
        ),
        // name lie
        (
            "tool providers",
            with(&|p| {
                p["tool_providers"] = serde_json::json!(["x"]);
                let r = p["provider_rights"]["main"].take();
                p["provider_rights"] = serde_json::json!({ "x": r });
            }),
        ),
    ];
    for (what, doc) in edits {
        fs::write(&idx_path, doc).unwrap();
        let en = entry(&e, "echo-provider").await;
        let err =
            install_from_registry(&ctx(&e, &f, &r), &en, Consent::Yes, false, &mut Vec::new())
                .await
                .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("package mismatch") && err.contains(what),
            "{what}: {err}"
        );
        assert!(load_state_empty(&e));
    }
}

fn load_state_empty(e: &Env) -> bool {
    state::load_state(&e.paths).unwrap().plugins.is_empty()
}

fn bump(e: &Env, version: &str, edit: impl Fn(String) -> String) -> PathBuf {
    copy_with(e, "echo-provider", &format!("src-{version}"), |m| {
        edit(m.replace("version = \"1.0.0\"", &format!("version = \"{version}\"")))
    })
}

#[tokio::test]
async fn update_that_changes_provider_rights_asks_even_if_permissions_are_equal() {
    let e = env();
    publish(&e, &fixture("echo-provider"));
    let (f, r) = (cfg(), vec![]);
    let en = entry(&e, "echo-provider").await;
    install_from_registry(&ctx(&e, &f, &r), &en, Consent::Yes, false, &mut Vec::new())
        .await
        .unwrap()
        .unwrap();

    // 1.1.0: same provider, same rights, same permissions: no question
    publish(&e, &bump(&e, "1.1.0", |m| m));
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let items = plan_updates(&e.paths, &l, VER, None).unwrap();
    let UpdateStatus::Available {
        entry: en,
        permissions_changed,
    } = &items[0].status
    else {
        panic!("{items:?}")
    };
    assert!(!permissions_changed);
    let mut out = Vec::new();
    let res = apply_update(&ctx(&e, &f, &r), en, Consent::NonInteractive, &mut out)
        .await
        .unwrap();
    assert!(matches!(
        res,
        UpdateOutcome::Updated {
            permissions_changed: false,
            ..
        }
    ));

    // 1.2.0: only max_permission_mode changes -> permissions changed, asks
    publish(
        &e,
        &bump(&e, "1.2.0", |m| {
            m.replace(
                "max_permission_mode = \"ask\"",
                "max_permission_mode = \"allow-all\"",
            )
        }),
    );
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let items = plan_updates(&e.paths, &l, VER, None).unwrap();
    let UpdateStatus::Available {
        entry: en,
        permissions_changed,
    } = &items[0].status
    else {
        panic!("{items:?}")
    };
    assert!(permissions_changed, "rights change must count as a change");
    let mut out = Vec::new();
    let res = apply_update(&ctx(&e, &f, &r), en, Consent::NonInteractive, &mut out)
        .await
        .unwrap();
    assert_eq!(res, UpdateOutcome::NeedsConfirmation);
    let shown = String::from_utf8(out).unwrap();
    assert!(
        shown.contains("~ tool provider main") && shown.contains("allow-all"),
        "{shown}"
    );
    assert_eq!(
        state::load_state(&e.paths).unwrap().plugins["echo-provider"].version,
        "1.1.0"
    );
    let mut no: &[u8] = b"n\n";
    let res = apply_update(
        &ctx(&e, &f, &r),
        en,
        Consent::Prompt(&mut no),
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(res, UpdateOutcome::Declined);
    let mut yes: &[u8] = b"y\n";
    let res = apply_update(
        &ctx(&e, &f, &r),
        en,
        Consent::Prompt(&mut yes),
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert!(matches!(
        res,
        UpdateOutcome::Updated {
            permissions_changed: true,
            ..
        }
    ));

    // 1.3.0: may_create_sessions turned off -> still a change (diff shows it)
    publish(
        &e,
        &bump(&e, "1.3.0", |m| {
            m.replace("may_create_sessions = true\n", "")
                .replace("max_permission_mode = \"ask\"\n", "")
        }),
    );
    let l = load_index(&e.paths, &source(&e), &cfg(), &LoadOpts::default())
        .await
        .unwrap();
    let items = plan_updates(&e.paths, &l, VER, None).unwrap();
    let UpdateStatus::Available {
        permissions_changed,
        ..
    } = &items[0].status
    else {
        panic!("{items:?}")
    };
    assert!(permissions_changed);
}
