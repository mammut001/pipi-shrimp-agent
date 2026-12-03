//! Network and file access for the registry: index and package download.
//!
//! Rules (see docs/design/plugins.md "Phase 2 as built"): nothing here runs unless a command or an
//! accepted offer calls it; https only (plain http needs `PIPISHRIMP_ALLOW_INSECURE_PLUGIN_SOURCES=1`);
//! redirects limited to 5 and https-only; bodies are size-capped while streaming; a generic
//! `User-Agent`, no cookies and no auth headers.

use reqwest::redirect::{Attempt, Policy};
use reqwest::Url;
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::index::{IndexVersion, MAX_INDEX_BYTES};
use crate::MAX_PACKAGE_BYTES;

pub const DEFAULT_REGISTRY: &str =
    "https://raw.githubusercontent.com/mammut001/pipishrimp-plugins/main/index.json";
/// Overrides the registry location (https URL, file path or `file://` URL).
pub const ENV_INDEX: &str = "PIPISHRIMP_PLUGIN_INDEX";
/// `1`: use the cache only, never touch the network.
pub const ENV_OFFLINE: &str = "PIPISHRIMP_OFFLINE";
/// `1`: allow plain `http://` registries and packages (testing only).
pub const ENV_INSECURE: &str = "PIPISHRIMP_ALLOW_INSECURE_PLUGIN_SOURCES";
pub const MAX_REDIRECTS: usize = 5;

/// Where the registry index lives.
#[derive(Debug, Clone, PartialEq)]
pub enum RegistrySource {
    Remote(String),
    File(PathBuf),
}

impl RegistrySource {
    /// `https://...` / `http://...` (policy is applied at fetch time), `file:///path`, or a path.
    pub fn parse(s: &str) -> Result<RegistrySource, String> {
        let s = s.trim();
        if s.is_empty() {
            return Err("empty registry location".into());
        }
        if let Some(rest) = s.strip_prefix("file://") {
            // file:///abs/path (host part must be empty or localhost)
            let path = rest.strip_prefix("localhost").unwrap_or(rest);
            if !path.starts_with('/') {
                return Err(format!(
                    "invalid file URL '{s}' (use file:///absolute/path)"
                ));
            }
            return Ok(RegistrySource::File(PathBuf::from(percent_decode(path))));
        }
        if s.starts_with("https://") || s.starts_with("http://") {
            Url::parse(s).map_err(|e| format!("invalid registry URL '{s}': {e}"))?;
            return Ok(RegistrySource::Remote(s.to_string()));
        }
        if s.contains("://") {
            return Err(format!(
                "unsupported registry location '{s}' (use an https URL, a file path or file://)"
            ));
        }
        Ok(RegistrySource::File(PathBuf::from(s)))
    }

    pub fn is_default(&self) -> bool {
        matches!(self, RegistrySource::Remote(u) if u == DEFAULT_REGISTRY)
    }
    pub fn is_remote(&self) -> bool {
        matches!(self, RegistrySource::Remote(_))
    }
    /// Text for lock files and messages.
    pub fn label(&self) -> String {
        match self {
            RegistrySource::Remote(u) => u.clone(),
            RegistrySource::File(p) => p.display().to_string(),
        }
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 3 <= b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Debug, Clone, PartialEq)]
pub enum FetchError {
    /// Plain http without the opt-in.
    Insecure(String),
    /// `--offline` / `PIPISHRIMP_OFFLINE=1` and no usable local copy.
    Offline(String),
    NotFound(String),
    Status(u16, String),
    TooLarge(u64),
    Timeout,
    /// Bad redirect (too many, or to a non-https URL).
    Redirect(String),
    Network(String),
    Local(String),
    BadLocation(String),
    /// sha256/size mismatch.
    Integrity(String),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FetchError::Insecure(u) => write!(
                f,
                "refusing to use plain http ({u}): plugin sources must be https (set {ENV_INSECURE}=1 only for local testing)"
            ),
            FetchError::Offline(w) => write!(f, "offline: {w}"),
            FetchError::NotFound(u) => write!(f, "not found (404): {u}"),
            FetchError::Status(c, u) => write!(f, "server answered HTTP {c} for {u}"),
            FetchError::TooLarge(n) => {
                write!(f, "response is larger than the allowed {} bytes", n)
            }
            FetchError::Timeout => write!(f, "the request timed out"),
            FetchError::Redirect(m) => write!(f, "redirect refused: {m}"),
            FetchError::Network(m) => write!(f, "network error: {m}"),
            FetchError::Local(m) => write!(f, "{m}"),
            FetchError::BadLocation(m) => write!(f, "{m}"),
            FetchError::Integrity(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for FetchError {}

#[derive(Debug, Clone)]
pub struct FetchConfig {
    pub allow_insecure: bool,
    pub connect_timeout: Duration,
    /// Whole-request timeout for the index.
    pub index_timeout: Duration,
    /// Whole-request timeout for a package (including the body).
    pub package_timeout: Duration,
    pub max_index_bytes: u64,
    pub max_package_bytes: u64,
    pub max_redirects: usize,
    pub user_agent: String,
}

impl FetchConfig {
    pub fn new(cli_version: &str) -> Self {
        FetchConfig {
            allow_insecure: false,
            connect_timeout: Duration::from_secs(10),
            index_timeout: Duration::from_secs(20),
            package_timeout: Duration::from_secs(60),
            max_index_bytes: MAX_INDEX_BYTES,
            max_package_bytes: MAX_PACKAGE_BYTES,
            max_redirects: MAX_REDIRECTS,
            user_agent: format!("pipishrimp/{cli_version}"),
        }
    }

    pub fn from_env(cli_version: &str) -> Self {
        let mut c = Self::new(cli_version);
        c.allow_insecure = crate::truthy(std::env::var(ENV_INSECURE).ok().as_deref());
        c
    }
}

/// True when `PIPISHRIMP_OFFLINE` is set.
pub fn offline_from_env() -> bool {
    crate::truthy(std::env::var(ENV_OFFLINE).ok().as_deref())
}

/// `Ok` when the URL may be requested (or followed as a redirect).
pub fn check_scheme(url: &Url, allow_insecure: bool) -> Result<(), FetchError> {
    match url.scheme() {
        "https" => Ok(()),
        "http" if allow_insecure => Ok(()),
        _ => Err(FetchError::Insecure(url.to_string())),
    }
}

/// The redirect decision, separated from reqwest so it can be unit-tested: `followed` is the
/// number of redirects already followed.
pub fn redirect_decision(
    followed: usize,
    next: &Url,
    allow_insecure: bool,
    max: usize,
) -> Result<(), FetchError> {
    if followed >= max {
        return Err(FetchError::Redirect(format!("more than {max} redirects")));
    }
    check_scheme(next, allow_insecure).map_err(|_| {
        FetchError::Redirect(format!(
            "{next} is not https (redirects must stay on https)"
        ))
    })
}

fn client(cfg: &FetchConfig, total: Duration) -> Result<reqwest::Client, FetchError> {
    let (allow, max) = (cfg.allow_insecure, cfg.max_redirects);
    let policy = Policy::custom(move |a: Attempt<'_>| {
        // `previous()` holds the original URL plus every redirect followed so far.
        match redirect_decision(a.previous().len().saturating_sub(1), a.url(), allow, max) {
            Ok(()) => a.follow(),
            Err(e) => a.error(e),
        }
    });
    reqwest::Client::builder()
        .user_agent(cfg.user_agent.clone())
        .connect_timeout(cfg.connect_timeout)
        .timeout(total)
        .redirect(policy)
        .build()
        .map_err(|e| FetchError::Network(e.to_string()))
}

fn map_err(e: reqwest::Error, url: &str) -> FetchError {
    if e.is_timeout() {
        return FetchError::Timeout;
    }
    // A redirect policy error is reported as a redirect error whose source is our FetchError.
    let mut src: Option<&(dyn std::error::Error + 'static)> = Some(&e);
    while let Some(s) = src {
        if let Some(fe) = s.downcast_ref::<FetchError>() {
            return fe.clone();
        }
        src = s.source();
    }
    if e.is_redirect() {
        return FetchError::Redirect(e.to_string());
    }
    let msg = e.without_url().to_string();
    let _ = url;
    FetchError::Network(msg)
}

/// GET `url` with a hard cap on the body size, enforced while streaming.
pub async fn http_get(
    url: &str,
    max_bytes: u64,
    total: Duration,
    cfg: &FetchConfig,
) -> Result<Vec<u8>, FetchError> {
    let parsed = Url::parse(url)
        .map_err(|e| FetchError::BadLocation(format!("invalid URL '{url}': {e}")))?;
    check_scheme(&parsed, cfg.allow_insecure)?;
    let c = client(cfg, total)?;
    let mut resp = c.get(parsed).send().await.map_err(|e| map_err(e, url))?;
    let status = resp.status();
    if status.as_u16() == 404 {
        return Err(FetchError::NotFound(url.to_string()));
    }
    if !status.is_success() {
        return Err(FetchError::Status(status.as_u16(), url.to_string()));
    }
    if resp.content_length().is_some_and(|n| n > max_bytes) {
        return Err(FetchError::TooLarge(max_bytes));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| map_err(e, url))? {
        if body.len() as u64 + chunk.len() as u64 > max_bytes {
            return Err(FetchError::TooLarge(max_bytes));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Read a local file with a size cap (a registry or package in a directory).
pub fn read_local(path: &Path, max_bytes: u64) -> Result<Vec<u8>, FetchError> {
    let f = std::fs::File::open(path)
        .map_err(|e| FetchError::Local(format!("cannot read {}: {e}", path.display())))?;
    let mut buf = Vec::new();
    f.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| FetchError::Local(format!("cannot read {}: {e}", path.display())))?;
    if buf.len() as u64 > max_bytes {
        return Err(FetchError::TooLarge(max_bytes));
    }
    Ok(buf)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Location {
    Remote(String),
    File(PathBuf),
}

/// Resolve a package `url` from an index: absolute https (or http, policy checked later),
/// `file://` only when the index itself is local, otherwise relative to the index location.
pub fn resolve_location(base: &RegistrySource, url: &str) -> Result<Location, FetchError> {
    if url.starts_with("https://") || url.starts_with("http://") {
        return Ok(Location::Remote(url.to_string()));
    }
    if url.starts_with("file://") {
        return match base {
            RegistrySource::File(_) => match RegistrySource::parse(url) {
                Ok(RegistrySource::File(p)) => Ok(Location::File(p)),
                _ => Err(FetchError::BadLocation(format!("invalid file URL '{url}'"))),
            },
            RegistrySource::Remote(_) => Err(FetchError::BadLocation(
                "a remote registry may not point at local files (file:// package URL refused)"
                    .into(),
            )),
        };
    }
    if url.contains("://") {
        return Err(FetchError::BadLocation(format!(
            "unsupported package URL scheme in '{url}'"
        )));
    }
    match base {
        RegistrySource::Remote(b) => {
            let b = Url::parse(b).map_err(|e| FetchError::BadLocation(e.to_string()))?;
            let u = b.join(url).map_err(|e| {
                FetchError::BadLocation(format!("invalid package URL '{url}': {e}"))
            })?;
            Ok(Location::Remote(u.to_string()))
        }
        RegistrySource::File(p) => {
            let dir = p.parent().unwrap_or_else(|| Path::new("."));
            Ok(Location::File(dir.join(url)))
        }
    }
}

/// Download (or read) a package, enforce the advertised size and sha256, and return the bytes.
/// Nothing is written anywhere.
pub async fn download_verified(
    base: &RegistrySource,
    v: &IndexVersion,
    cfg: &FetchConfig,
    offline: bool,
) -> Result<Vec<u8>, FetchError> {
    let cap = v.size.min(cfg.max_package_bytes);
    let bytes = match resolve_location(base, &v.url)? {
        Location::Remote(u) => {
            if offline {
                return Err(FetchError::Offline(format!(
                    "cannot download {u} without network access"
                )));
            }
            http_get(&u, cap, cfg.package_timeout, cfg).await?
        }
        Location::File(p) => read_local(&p, cap)?,
    };
    if bytes.len() as u64 != v.size {
        return Err(FetchError::Integrity(format!(
            "package size {} differs from the {} bytes the registry advertised",
            bytes.len(),
            v.size
        )));
    }
    let got: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if got != v.sha256 {
        return Err(FetchError::Integrity(format!(
            "sha256 mismatch: the registry advertised {} but the download hashes to {got}; nothing was installed",
            v.sha256
        )));
    }
    Ok(bytes)
}

/// Obtain the detached signature text for a registry version under `policy`.
///
/// `Ok(None)` means "unsigned": policy `off` (nothing is looked at, not even an inline
/// signature), or no inline `signature`, no `signatureUrl` and no `<url>.minisig` (a 404, or a
/// missing local file). Any other failure (network, redirect, oversize, bad encoding) is an
/// error, so that stripping or blocking a signature can never pass for "unsigned". The same
/// https, redirect, timeout and size rules as for the index apply (cap: 4 KiB).
pub async fn fetch_signature(
    base: &RegistrySource,
    v: &IndexVersion,
    cfg: &FetchConfig,
    offline: bool,
    policy: crate::signature::SignaturePolicy,
) -> Result<Option<String>, FetchError> {
    use crate::signature::{signature_url_for, SignaturePolicy, MAX_SIGNATURE_BYTES};
    if policy == SignaturePolicy::Off {
        return Ok(None);
    }
    if let Some(s) = &v.signature {
        return Ok(Some(s.clone()));
    }
    let wanted = v
        .signature_url
        .clone()
        .unwrap_or_else(|| signature_url_for(&v.url));
    let cap = MAX_SIGNATURE_BYTES as u64;
    let bytes = match resolve_location(base, &wanted)? {
        Location::Remote(u) => {
            if offline {
                return Err(FetchError::Offline(format!(
                    "cannot fetch the signature {u} without network access"
                )));
            }
            match http_get(&u, cap, cfg.index_timeout, cfg).await {
                Ok(b) => b,
                Err(FetchError::NotFound(_)) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Location::File(p) => {
            if std::fs::symlink_metadata(&p).is_err() {
                return Ok(None);
            }
            read_local(&p, cap)?
        }
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| FetchError::Local("the signature file is not valid UTF-8 text".into()))
}

/// Message for the user when the registry cannot be loaded.
pub fn describe_registry_error(e: &FetchError, source: &RegistrySource) -> String {
    let how = format!(
        "point pipishrimp at another registry with {ENV_INDEX}=<https url or file path> or `[plugins] registry = \"...\"` in config.toml"
    );
    match (e, source) {
        (FetchError::NotFound(_) | FetchError::Network(_) | FetchError::Timeout, s)
            if s.is_default() =>
        {
            format!(
                "the plugin registry is not published yet ({}: {e}); {how}",
                source.label()
            )
        }
        (FetchError::Offline(_), _) => format!("{e}; run `pipishrimp plugin refresh` when online"),
        (FetchError::Insecure(_), _) => e.to_string(),
        (FetchError::Local(m), _) => format!("cannot load the plugin registry: {m}; {how}"),
        _ => format!(
            "cannot load the plugin registry {}: {e}; {how}",
            source.label()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sources() {
        assert_eq!(
            RegistrySource::parse("https://x.example/i.json").unwrap(),
            RegistrySource::Remote("https://x.example/i.json".into())
        );
        assert_eq!(
            RegistrySource::parse("/tmp/r/index.json").unwrap(),
            RegistrySource::File("/tmp/r/index.json".into())
        );
        assert_eq!(
            RegistrySource::parse("file:///tmp/r%20x/index.json").unwrap(),
            RegistrySource::File("/tmp/r x/index.json".into())
        );
        assert_eq!(
            RegistrySource::parse("./rel.json").unwrap(),
            RegistrySource::File("./rel.json".into())
        );
        assert!(RegistrySource::parse("ftp://x/y").is_err());
        assert!(RegistrySource::parse("file://host/x").is_err());
        assert!(RegistrySource::parse("").is_err());
        assert!(RegistrySource::parse(DEFAULT_REGISTRY)
            .unwrap()
            .is_default());
    }

    #[test]
    fn redirect_rules() {
        let https = Url::parse("https://a.example/x").unwrap();
        let http = Url::parse("http://a.example/x").unwrap();
        assert!(redirect_decision(0, &https, false, 5).is_ok());
        assert!(redirect_decision(4, &https, false, 5).is_ok());
        assert!(matches!(
            redirect_decision(5, &https, false, 5),
            Err(FetchError::Redirect(m)) if m.contains("more than 5")
        ));
        assert!(matches!(
            redirect_decision(0, &http, false, 5),
            Err(FetchError::Redirect(m)) if m.contains("not https")
        ));
        assert!(redirect_decision(0, &http, true, 5).is_ok());
        let ftp = Url::parse("ftp://a.example/x").unwrap();
        assert!(redirect_decision(0, &ftp, true, 5).is_err());
    }

    #[test]
    fn scheme_policy() {
        assert!(check_scheme(&Url::parse("https://a/b").unwrap(), false).is_ok());
        assert!(matches!(
            check_scheme(&Url::parse("http://a/b").unwrap(), false),
            Err(FetchError::Insecure(_))
        ));
        assert!(check_scheme(&Url::parse("http://a/b").unwrap(), true).is_ok());
        assert!(check_scheme(&Url::parse("file:///etc/passwd").unwrap(), true).is_err());
    }

    #[test]
    fn locations() {
        let remote = RegistrySource::Remote("https://r.example/p/index.json".into());
        assert_eq!(
            resolve_location(&remote, "a/b.tgz").unwrap(),
            Location::Remote("https://r.example/p/a/b.tgz".into())
        );
        assert_eq!(
            resolve_location(&remote, "https://cdn.example/b.tgz").unwrap(),
            Location::Remote("https://cdn.example/b.tgz".into())
        );
        // a remote registry must never make us read local files
        assert!(resolve_location(&remote, "file:///etc/passwd").is_err());
        assert!(resolve_location(&remote, "ftp://x/y").is_err());
        let local = RegistrySource::File("/r/index.json".into());
        assert_eq!(
            resolve_location(&local, "x.tgz").unwrap(),
            Location::File("/r/x.tgz".into())
        );
        assert_eq!(
            resolve_location(&local, "file:///o/x.tgz").unwrap(),
            Location::File("/o/x.tgz".into())
        );
    }

    #[test]
    fn default_registry_error_says_not_published() {
        let d = RegistrySource::parse(DEFAULT_REGISTRY).unwrap();
        let m = describe_registry_error(&FetchError::NotFound(DEFAULT_REGISTRY.into()), &d);
        assert!(
            m.contains("not published yet") && m.contains(ENV_INDEX),
            "{m}"
        );
        let m = describe_registry_error(&FetchError::Network("dns".into()), &d);
        assert!(m.contains("not published yet"), "{m}");
        let other = RegistrySource::parse("https://other.example/i.json").unwrap();
        let m = describe_registry_error(&FetchError::NotFound("u".into()), &other);
        assert!(
            !m.contains("not published yet") && m.contains("other.example"),
            "{m}"
        );
    }
}
