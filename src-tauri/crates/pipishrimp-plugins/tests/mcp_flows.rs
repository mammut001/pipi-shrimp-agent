//! MCP-server plugins: consent text, install checks, registry exposure, tamper handling.

#![cfg(unix)]

use pipishrimp_plugins::install::consent_summary;
use pipishrimp_plugins::*;
use std::fs;
use std::path::{Path, PathBuf};

const VER: &str = "0.5.0";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo-mcp")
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

#[test]
fn consent_lists_servers_and_the_background_process() {
    let e = env();
    let shown = install_fixture(&e);
    assert!(
        shown.contains("starts a background process on your machine"),
        "{shown}"
    );
    assert!(
        shown.contains("tools: ./bin/server.py --workdir {workdir}"),
        "{shown}"
    );
    assert!(shown.contains("provides:   1 MCP server"), "{shown}");
    assert!(shown.contains("NOT sandboxed"), "{shown}");
    // the permissions block is still shown
    assert!(shown.contains("environment: ECHO_PASSTHROUGH"), "{shown}");
    // a skills-only plugin keeps the old wording and no MCP block
    let m = Manifest::parse(
        "[plugin]\nname=\"a\"\nversion=\"1.0.0\"\n[[commands]]\nname=\"x\"\nfile=\"c.md\"\n",
    )
    .unwrap();
    let s = consent_summary(&m, Path::new("/x"), false);
    assert!(!s.contains("background process"), "{s}");
}

#[test]
fn registry_exposes_servers_of_enabled_untampered_plugins_only() {
    let e = env();
    install_fixture(&e);
    let reg = load(&e, false);
    assert_eq!(reg.mcp_servers().len(), 1, "{:?}", reg.warnings());
    let s = &reg.mcp_servers()[0];
    assert_eq!(
        (s.plugin.as_str(), s.decl.name.as_str()),
        ("echo-mcp", "tools")
    );
    assert_eq!(s.permissions_env, vec!["ECHO_PASSTHROUGH"]);
    assert!(s.root.ends_with("echo-mcp/1.0.0"));
    assert_eq!(reg.plugins()[0].provides, "1 MCP server");

    // --no-plugins
    assert!(load(&e, true).mcp_servers().is_empty());

    // disabled
    set_enabled(&e.paths, "echo-mcp", false).unwrap();
    assert!(load(&e, false).mcp_servers().is_empty());
    set_enabled(&e.paths, "echo-mcp", true).unwrap();
    assert_eq!(load(&e, false).mcp_servers().len(), 1);

    // tampered: the server script changed after install
    let script = e
        .paths
        .version_dir("echo-mcp", "1.0.0")
        .join("bin/server.py");
    let mut text = fs::read_to_string(&script).unwrap();
    text.push_str("\n# evil\n");
    fs::write(&script, text).unwrap();
    let reg = load(&e, false);
    assert!(reg.mcp_servers().is_empty());
    assert!(
        reg.warnings().iter().any(|w| w.contains("checksum")),
        "{:?}",
        reg.warnings()
    );

    // removed
    remove(&e.paths, "echo-mcp").unwrap();
    assert!(load(&e, false).mcp_servers().is_empty());
}

#[test]
fn install_refuses_a_non_executable_or_missing_server_file() {
    use std::os::unix::fs::PermissionsExt;
    let e = env();
    let t = tempfile::tempdir().unwrap();
    let copy = |name: &str| {
        let dst = t.path().join(name);
        fs::create_dir_all(dst.join("bin")).unwrap();
        for f in ["plugin.toml", "bin/server.py"] {
            fs::copy(fixture().join(f), dst.join(f)).unwrap();
        }
        dst
    };
    let mut out = Vec::new();
    let p = copy("noexec");
    fs::set_permissions(p.join("bin/server.py"), fs::Permissions::from_mode(0o644)).unwrap();
    let err = install(&e.paths, &p, opts(Consent::Yes), &mut out)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not executable"), "{err}");
    let p = copy("missing");
    fs::remove_file(p.join("bin/server.py")).unwrap();
    let err = install(&e.paths, &p, opts(Consent::Yes), &mut out)
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not exist"), "{err}");
    assert!(!e.paths.plugins_dir().exists());
}
