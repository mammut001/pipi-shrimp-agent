//! Signature settings for plugins: resolving the policy and trusted keys from `config.toml` and
//! the environment, and the `pipishrimp plugin trust add|list|remove` commands that edit
//! `[plugins] trusted_keys`.
//!
//! Only public keys are handled. Output shows ids, comments and short fingerprints, never the key
//! text itself.

use std::io::Write;
use std::path::Path;

use pipishrimp_plugins::{
    key_fingerprint, parse_trusted_keys, SignatureConfig, SignaturePolicy, TrustStore, TrustedKey,
    DEFAULT_POLICY,
};

use crate::onboarding::config::{self, PluginSettings, TrustedKeyEntry};

/// Overrides `[plugins] signatures` (`off`, `if_present`, `required`).
pub const ENV_SIGNATURES: &str = "PIPISHRIMP_PLUGIN_SIGNATURES";

/// Largest `.pub` file accepted by `plugin trust add`.
const MAX_PUB_FILE_BYTES: u64 = 4096;

/// Policy: env override > `[plugins] signatures` > the default (`if_present`). An invalid value is
/// an error rather than a silent fallback to something weaker.
pub fn resolve_policy(
    settings: Option<&PluginSettings>,
    env: Option<&str>,
) -> Result<SignaturePolicy, String> {
    if let Some(v) = env.map(str::trim).filter(|v| !v.is_empty()) {
        return SignaturePolicy::parse(v).ok_or_else(|| {
            format!("invalid {ENV_SIGNATURES} value '{v}' (use off, if_present or required)")
        });
    }
    match settings.and_then(|s| s.signatures.as_deref()) {
        Some(v) => SignaturePolicy::parse(v).ok_or_else(|| {
            format!("invalid `[plugins] signatures = \"{v}\"` in config.toml (use off, if_present or required)")
        }),
        None => Ok(DEFAULT_POLICY),
    }
}

/// The user's `[plugins] trusted_keys`, validated (not including the embedded keys).
pub fn user_keys(settings: Option<&PluginSettings>) -> Result<Vec<TrustedKey>, String> {
    let entries: &[TrustedKeyEntry] = settings.map(|s| s.trusted_keys.as_slice()).unwrap_or(&[]);
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let json = serde_json::to_string(entries).map_err(|e| e.to_string())?;
    parse_trusted_keys(&json).map_err(|e| format!("invalid `[plugins] trusted_keys`: {e}"))
}

/// Policy plus a trust store built once: embedded keys extended with the user's.
pub fn resolve(
    settings: Option<&PluginSettings>,
    env: Option<&str>,
) -> Result<SignatureConfig, String> {
    Ok(SignatureConfig {
        policy: resolve_policy(settings, env)?,
        store: TrustStore::with_extra(user_keys(settings)?),
    })
}

/// [`resolve`] from this process: config.toml and `PIPISHRIMP_PLUGIN_SIGNATURES`. A config file
/// that cannot be read is an error (never silently the default policy).
pub fn from_process() -> Result<SignatureConfig, String> {
    let cfg = config::load().map_err(|e| format!("cannot read config.toml: {e}"))?;
    let env = std::env::var(ENV_SIGNATURES).ok();
    resolve(cfg.and_then(|c| c.plugins).as_ref(), env.as_deref())
}

/// A key as given on the command line: the base64 text, or a path to a minisign `.pub` file.
fn read_key_arg(arg: &str) -> Result<String, String> {
    let p = Path::new(arg);
    let text = if p.is_file() {
        let meta = std::fs::metadata(p).map_err(|e| format!("cannot read {arg}: {e}"))?;
        if meta.len() > MAX_PUB_FILE_BYTES {
            return Err(format!("{arg} is larger than {MAX_PUB_FILE_BYTES} bytes"));
        }
        std::fs::read_to_string(p).map_err(|e| format!("cannot read {arg}: {e}"))?
    } else {
        arg.to_string()
    };
    // A .pub file is "untrusted comment: ..." then the key line.
    let key = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("untrusted comment:"))
        .unwrap_or("");
    if key.is_empty() || key.chars().any(char::is_whitespace) {
        return Err(
            "expected a minisign public key (the base64 second line of minisign.pub) or the path of a .pub file"
                .into(),
        );
    }
    Ok(key.to_string())
}

fn fail(err: &mut dyn Write, msg: &str) -> i32 {
    let _ = writeln!(err, "error: {msg}");
    1
}

fn load(cfg_path: &Path) -> Result<config::Config, String> {
    config::load_from(cfg_path)
        .map(Option::unwrap_or_default)
        .map_err(|e| format!("cannot read {}: {e}", cfg_path.display()))
}

fn save(cfg_path: &Path, cfg: &config::Config) -> Result<(), String> {
    config::save_to(cfg_path, cfg).map_err(|e| format!("cannot write {}: {e}", cfg_path.display()))
}

/// `plugin trust add <id> <public-key-or-file> [--comment ..]`
pub fn trust_add(
    cfg_path: &Path,
    id: &str,
    key_arg: &str,
    comment: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let key = match read_key_arg(key_arg) {
        Ok(k) => k,
        Err(e) => return fail(err, &e),
    };
    let entry = TrustedKeyEntry {
        id: id.trim().to_string(),
        public_key: key,
        comment: comment
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty()),
    };
    let parsed = match serde_json::to_string(&[&entry])
        .map_err(|e| e.to_string())
        .and_then(|j| parse_trusted_keys(&j).map_err(|e| e.to_string()))
    {
        Ok(mut v) => v.remove(0),
        Err(e) => return fail(err, &format!("not a valid trusted key: {e}")),
    };
    if TrustStore::embedded()
        .keys()
        .iter()
        .any(|k| k.id == entry.id)
    {
        return fail(
            err,
            &format!(
                "'{}' is the id of a built-in key; choose another id",
                entry.id
            ),
        );
    }
    let mut cfg = match load(cfg_path) {
        Ok(c) => c,
        Err(e) => return fail(err, &e),
    };
    let mut plugins = cfg.plugins.take().unwrap_or_default();
    if let Some(existing) = plugins.trusted_keys.iter().find(|k| k.id == entry.id) {
        if existing.public_key == entry.public_key {
            let _ = writeln!(
                out,
                "'{}' is already trusted (same key); nothing changed",
                entry.id
            );
            return 0;
        }
        return fail(
            err,
            &format!(
                "a different key is already trusted as '{}'; run `pipishrimp plugin trust remove {}` first",
                entry.id, entry.id
            ),
        );
    }
    plugins.trusted_keys.push(entry);
    cfg.plugins = Some(plugins);
    if let Err(e) = save(cfg_path, &cfg) {
        return fail(err, &e);
    }
    let _ = writeln!(
        out,
        "trusted key '{}' added (fingerprint {}); packages signed with it now verify",
        parsed.id,
        key_fingerprint(&parsed)
    );
    0
}

/// `plugin trust list`
pub fn trust_list(cfg_path: &Path, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let cfg = match load(cfg_path) {
        Ok(c) => c,
        Err(e) => return fail(err, &e),
    };
    let env = std::env::var(ENV_SIGNATURES).ok();
    let policy = match resolve_policy(cfg.plugins.as_ref(), env.as_deref()) {
        Ok(p) => policy_label(p).to_string(),
        Err(e) => format!("invalid ({e})"),
    };
    let keys = match user_keys(cfg.plugins.as_ref()) {
        Ok(k) => k,
        Err(e) => return fail(err, &e),
    };
    let _ = writeln!(out, "signature policy: {policy}");
    let mut rows: Vec<(String, String, &str, String)> = Vec::new();
    for k in TrustStore::embedded().keys() {
        rows.push((
            k.id.clone(),
            key_fingerprint(k),
            "built-in",
            k.comment.clone().unwrap_or_default(),
        ));
    }
    for k in &keys {
        rows.push((
            k.id.clone(),
            key_fingerprint(k),
            "config",
            k.comment.clone().unwrap_or_default(),
        ));
    }
    if rows.is_empty() {
        let _ = writeln!(
            out,
            "no trusted keys (add one with `pipishrimp plugin trust add <id> <public-key-or-file>`)"
        );
        return 0;
    }
    let w = rows
        .iter()
        .map(|r| r.0.chars().count())
        .max()
        .unwrap_or(2)
        .max(2);
    let _ = writeln!(
        out,
        "{:<w$}  {:<16}  {:<8}  COMMENT",
        "ID", "FINGERPRINT", "SOURCE"
    );
    for (id, fp, src, c) in rows {
        let _ = writeln!(out, "{id:<w$}  {fp:<16}  {src:<8}  {}", one_line(&c));
    }
    0
}

/// The config spelling of a policy.
pub fn policy_label(p: SignaturePolicy) -> &'static str {
    match p {
        SignaturePolicy::Off => "off",
        SignaturePolicy::IfPresent => "if_present",
        SignaturePolicy::Required => "required",
    }
}

fn one_line(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(80).collect()
}

/// `plugin trust remove <id>`
pub fn trust_remove(cfg_path: &Path, id: &str, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut cfg = match load(cfg_path) {
        Ok(c) => c,
        Err(e) => return fail(err, &e),
    };
    let Some(plugins) = cfg.plugins.as_mut() else {
        return fail(err, &format!("no trusted key '{id}'"));
    };
    let before = plugins.trusted_keys.len();
    plugins.trusted_keys.retain(|k| k.id != id);
    if plugins.trusted_keys.len() == before {
        let hint = if TrustStore::embedded().keys().iter().any(|k| k.id == id) {
            " (it is a built-in key and cannot be removed)"
        } else {
            ""
        };
        return fail(err, &format!("no trusted key '{id}' in config.toml{hint}"));
    }
    if let Err(e) = save(cfg_path, &cfg) {
        return fail(err, &e);
    }
    let _ = writeln!(
        out,
        "removed trusted key '{id}'; packages signed only with it no longer verify (installed plugins are not touched)"
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> String {
        minisign::KeyPair::generate_unencrypted_keypair()
            .unwrap()
            .pk
            .to_base64()
    }

    #[test]
    fn policy_precedence_and_invalid_values() {
        let s = PluginSettings {
            signatures: Some("required".into()),
            ..Default::default()
        };
        assert_eq!(resolve_policy(None, None).unwrap(), DEFAULT_POLICY);
        assert_eq!(
            resolve_policy(Some(&s), None).unwrap(),
            SignaturePolicy::Required
        );
        assert_eq!(
            resolve_policy(Some(&s), Some("off")).unwrap(),
            SignaturePolicy::Off
        );
        assert_eq!(
            resolve_policy(Some(&s), Some("  ")).unwrap(),
            SignaturePolicy::Required
        );
        assert!(resolve_policy(Some(&s), Some("sometimes")).is_err());
        let bad = PluginSettings {
            signatures: Some("nope".into()),
            ..Default::default()
        };
        assert!(resolve_policy(Some(&bad), None).is_err());
    }

    #[test]
    fn resolve_builds_the_store_once_with_user_keys() {
        let k = key();
        let s = PluginSettings {
            trusted_keys: vec![TrustedKeyEntry {
                id: "me".into(),
                public_key: k,
                comment: Some("c".into()),
            }],
            ..Default::default()
        };
        let c = resolve(Some(&s), None).unwrap();
        assert!(c.store.keys().iter().any(|k| k.id == "me"));
        let bad = PluginSettings {
            trusted_keys: vec![TrustedKeyEntry {
                id: "me".into(),
                public_key: "garbage".into(),
                comment: None,
            }],
            ..Default::default()
        };
        assert!(resolve(Some(&bad), None).is_err());
    }

    #[test]
    fn add_list_remove_roundtrip_keeps_other_settings() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::fs::write(
            &p,
            "provider = \"openai\"\nmodel = \"m\"\n[orchestrator]\nenabled = true\n[plugins]\nregistry = \"/r/index.json\"\nsignatures = \"required\"\n",
        )
        .unwrap();
        let k = key();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            trust_add(&p, "team", &k, Some("our team"), &mut out, &mut err),
            0
        );
        let o = String::from_utf8(out).unwrap();
        assert!(o.contains("'team'") && o.contains("fingerprint"), "{o}");
        assert!(!o.contains(&k), "the key text is never printed");
        // a .pub file works too, adding the same key under the same id is a no-op
        let pubfile = d.path().join("m.pub");
        std::fs::write(
            &pubfile,
            format!("untrusted comment: minisign public key\n{k}\n"),
        )
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            trust_add(
                &p,
                "team",
                pubfile.to_str().unwrap(),
                None,
                &mut out,
                &mut err
            ),
            0
        );
        assert!(String::from_utf8(out).unwrap().contains("already trusted"));
        // a different key under the same id is refused
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(trust_add(&p, "team", &key(), None, &mut out, &mut err), 1);
        assert!(String::from_utf8(err)
            .unwrap()
            .contains("trust remove team"));
        // invalid keys and ids
        for (id, v) in [("x", "not-a-key"), ("", "RWQ"), ("x", "two words")] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(
                trust_add(&p, id, v, None, &mut out, &mut err),
                1,
                "{id} {v}"
            );
        }
        // list never prints the key
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(trust_list(&p, &mut out, &mut err), 0);
        let o = String::from_utf8(out).unwrap();
        assert!(
            o.contains("team") && o.contains("our team") && o.contains("config") && !o.contains(&k),
            "{o}"
        );
        // everything else survived the edits
        let cfg = config::load_from(&p).unwrap().unwrap();
        assert_eq!(cfg.provider.as_deref(), Some("openai"));
        assert!(cfg.orchestrator.unwrap().enabled);
        let pl = cfg.plugins.unwrap();
        assert_eq!(pl.registry.as_deref(), Some("/r/index.json"));
        assert_eq!(pl.signatures.as_deref(), Some("required"));
        assert_eq!(pl.trusted_keys.len(), 1);
        // remove
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(trust_remove(&p, "team", &mut out, &mut err), 0);
        assert_eq!(trust_remove(&p, "team", &mut out, &mut err), 1);
        let cfg = config::load_from(&p).unwrap().unwrap();
        assert!(cfg.plugins.unwrap().trusted_keys.is_empty());
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("trusted_keys"), "{text}");
    }

    #[test]
    fn add_creates_a_config_and_a_corrupt_one_is_not_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sub").join("config.toml");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(trust_add(&p, "a", &key(), None, &mut out, &mut err), 0);
        assert!(p.exists());
        std::fs::write(&p, "this is = = not toml").unwrap();
        assert_eq!(trust_add(&p, "b", &key(), None, &mut out, &mut err), 1);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "this is = = not toml");
    }
}
