//! Tool-provider plugins: consent text, install checks (including `{platform}` commands),
//! registry exposure, tamper handling, and that registries cannot carry them yet.

#![cfg(unix)]

use pipishrimp_plugins::tool_provider::current_platform;
use pipishrimp_plugins::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const VER: &str = "0.5.0";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo-provider")
}

struct Env {
    _t: tempfile::TempDir,
    paths: Paths,
    work: PathBuf,
}

fn env() -> Env {
    let t = tempfile::tempdir().unwrap();
    let paths = Paths {
        config_dir: t.path().join("cfg"),
        data_dir: t.path().join("data"),
    };
    let work = t.path().join("work");
    fs::create_dir_all(&work).unwrap();
    Env { _t: t, paths, work }
}

fn opts(consent: Consent<'_>) -> InstallOptions<'_> {
    InstallOptions {
        link: false,
        force: false,
        cli_version: VER.into(),
        reserved_commands: vec![],
        consent,
        extra: Default::default(),
    }
}

fn load(e: &Env, disabled: bool) -> PluginRegistry {
    let mut o = LoadOptions::new(VER, vec![]);
    o.paths = Some(e.paths.clone());
    o.workdir = Some(e.work.clone());
    o.disabled = disabled;
    PluginRegistry::load(o)
}

fn install_fixture(e: &Env) -> String {
    let mut out = Vec::new();
    install(&e.paths, &fixture(), opts(Consent::Yes), &mut out)
        .unwrap()
        .unwrap();
    String::from_utf8(out).unwrap()
}

/// A copy of the fixture package with an edited manifest.
fn copy_with(t: &Path, name: &str, edit: impl Fn(String) -> String) -> PathBuf {
    let dst = t.join(name);
    fs::create_dir_all(dst.join("bin")).unwrap();
    fs::write(
        dst.join("plugin.toml"),
        edit(fs::read_to_string(fixture().join("plugin.toml")).unwrap()),
    )
    .unwrap();
    fs::copy(
        fixture().join("bin/provider.py"),
        dst.join("bin/provider.py"),
    )
    .unwrap();
    dst
}

#[test]
fn consent_lists_the_provider_its_process_and_session_rights() {
    let e = env();
    let shown = install_fixture(&e);
    assert!(shown.contains("provides:   1 tool provider"), "{shown}");
    assert!(
        shown.contains("starts a background process on your machine"),
        "{shown}"
    );
    assert!(
        shown.contains("main: ./bin/provider.py --workdir {workdir}"),
        "{shown}"
    );
    assert!(
        shown.contains("can start model sessions on your behalf (their tool calls still go through the permission gate; max permission mode: ask)"),
        "{shown}"
    );
    assert!(shown.contains("NOT sandboxed"), "{shown}");
    assert!(shown.contains("environment: ECHO_PASSTHROUGH"), "{shown}");

    // a provider that cannot create sessions does not claim it
    let t = tempfile::tempdir().unwrap();
    let p = copy_with(t.path(), "nosess", |m| {
        m.replace("may_create_sessions = true\n", "")
            .replace("max_permission_mode = \"ask\"\n", "")
    });
    let e2 = env();
    let mut out = Vec::new();
    install(&e2.paths, &p, opts(Consent::Yes), &mut out)
        .unwrap()
        .unwrap();
    let shown = String::from_utf8(out).unwrap();
    assert!(shown.contains("starts a background process"), "{shown}");
    assert!(!shown.contains("model sessions"), "{shown}");
}

#[test]
fn registry_exposes_providers_of_enabled_untampered_plugins_only() {
    let e = env();
    install_fixture(&e);
    let reg = load(&e, false);
    assert_eq!(reg.tool_providers().len(), 1, "{:?}", reg.warnings());
    let p = &reg.tool_providers()[0];
    assert_eq!(
        (p.plugin.as_str(), p.decl.name.as_str()),
        ("echo-provider", "main")
    );
    assert_eq!(p.permissions_env, vec!["ECHO_PASSTHROUGH"]);
    assert!(p.root.ends_with("echo-provider/1.0.0"));
    assert_eq!(reg.plugins()[0].provides, "1 tool provider");

    assert!(load(&e, true).tool_providers().is_empty(), "--no-plugins");

    set_enabled(&e.paths, "echo-provider", false).unwrap();
    assert!(load(&e, false).tool_providers().is_empty(), "disabled");
    set_enabled(&e.paths, "echo-provider", true).unwrap();
    assert_eq!(load(&e, false).tool_providers().len(), 1);

    let script = e
        .paths
        .version_dir("echo-provider", "1.0.0")
        .join("bin/provider.py");
    let mut text = fs::read_to_string(&script).unwrap();
    text.push_str("\n# evil\n");
    fs::write(&script, text).unwrap();
    let reg = load(&e, false);
    assert!(reg.tool_providers().is_empty(), "tampered");
    assert!(reg.warnings().iter().any(|w| w.contains("checksum")));

    remove(&e.paths, "echo-provider").unwrap();
    assert!(load(&e, false).tool_providers().is_empty(), "removed");
}

#[test]
fn install_refuses_non_executable_missing_and_escaping_commands() {
    let e = env();
    let t = tempfile::tempdir().unwrap();
    let mut out = Vec::new();
    let p = copy_with(t.path(), "noexec", |m| m);
    fs::set_permissions(p.join("bin/provider.py"), fs::Permissions::from_mode(0o644)).unwrap();
    let err = install(&e.paths, &p, opts(Consent::Yes), &mut out)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not executable"), "{err}");
    let p = copy_with(t.path(), "missing", |m| m);
    fs::remove_file(p.join("bin/provider.py")).unwrap();
    let err = install(&e.paths, &p, opts(Consent::Yes), &mut out)
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not exist"), "{err}");
    let p = copy_with(t.path(), "escape", |m| {
        m.replace("./bin/provider.py", "../outside/provider.py")
    });
    let err = format!(
        "{:#}",
        install(&e.paths, &p, opts(Consent::Yes), &mut out).unwrap_err()
    );
    assert!(err.contains("'..'"), "{err}");
    // a symlinked command is refused
    let p = copy_with(t.path(), "symlink", |m| m);
    fs::rename(p.join("bin/provider.py"), p.join("bin/real.py")).unwrap();
    std::os::unix::fs::symlink("real.py", p.join("bin/provider.py")).unwrap();
    assert!(install(&e.paths, &p, opts(Consent::Yes), &mut out).is_err());
    assert!(!e.paths.plugins_dir().exists());
}

#[test]
fn platform_placeholder_installs_only_where_a_build_exists() {
    let t = tempfile::tempdir().unwrap();
    let here = current_platform();
    let make = |name: &str, build: &str| {
        let p = copy_with(t.path(), name, |m| {
            m.replace("./bin/provider.py", "./bin/provider-{platform}")
        });
        fs::rename(
            p.join("bin/provider.py"),
            p.join(format!("bin/provider-{build}")),
        )
        .unwrap();
        p
    };
    // a build for this platform: installs, and the registry reports the command as written
    let e = env();
    let mut out = Vec::new();
    install(&e.paths, &make("good", &here), opts(Consent::Yes), &mut out)
        .unwrap()
        .unwrap();
    let shown = String::from_utf8(out).unwrap();
    assert!(shown.contains("./bin/provider-{platform}"), "{shown}");
    let reg = load(&e, false);
    let d = &reg.tool_providers()[0].decl;
    assert_eq!(
        d.expanded_command("macos-aarch64"),
        "./bin/provider-macos-aarch64"
    );
    // only a build for another platform: refused with a message naming this platform
    let e = env();
    let mut out = Vec::new();
    let err = install(
        &e.paths,
        &make("other", "plan9-mips"),
        opts(Consent::Yes),
        &mut out,
    )
    .unwrap_err();
    let err = format!("{err:#}");
    assert!(
        err.contains(&format!("no usable build for this platform ({here})")),
        "{err}"
    );
}

#[test]
fn a_provider_cannot_be_installed_from_a_registry_yet() {
    use pipishrimp_plugins::index::{check_manifest_matches, IndexVersion};
    let m = Manifest::load(&fixture()).unwrap();
    let (compat, provides, perms) = IndexVersion::describe_manifest(&m);
    // built through serde so index fields added later do not break this test
    let v: IndexVersion = serde_json::from_value(serde_json::json!({
        "version": "1.0.0",
        "url": "p.tar.gz",
        "sha256": "0".repeat(64),
        "size": 1,
        "compat": compat,
        "provides": provides,
        "permissions": perms,
    }))
    .unwrap();
    let e = check_manifest_matches("echo-provider", &v, &m)
        .unwrap_err()
        .to_string();
    assert!(e.contains("not supported from a registry yet"), "{e}");
}
