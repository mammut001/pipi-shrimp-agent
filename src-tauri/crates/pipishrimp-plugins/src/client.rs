//! Registry index client with an on-disk cache.
//!
//! Fetches happen only when a caller asks (`plugin search|install|update|refresh`, or an accepted
//! offer): this module never schedules anything. Remote indexes are cached at
//! `<data dir>/plugins/.cache/index.json` with their fetch time; the TTL is 24 hours. A local file
//! registry is read directly every time and not cached.

use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fetch::{
    describe_registry_error, http_get, read_local, FetchConfig, FetchError, RegistrySource,
};
use crate::index::{Index, IndexPlugin, IndexVersion};
use crate::state::{atomic_write, Paths};

pub const CACHE_TTL_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, Default)]
pub struct LoadOpts {
    /// Cache only; never use the network.
    pub offline: bool,
    /// Ignore a fresh cache and fetch (`plugin refresh`).
    pub force_refresh: bool,
    /// Override the clock (tests), seconds since the epoch.
    pub now_unix: Option<u64>,
    /// Override the TTL (tests); default [`CACHE_TTL_SECS`].
    pub ttl_secs: Option<u64>,
}

impl LoadOpts {
    fn now(&self) -> u64 {
        self.now_unix.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        })
    }
    fn ttl(&self) -> u64 {
        self.ttl_secs.unwrap_or(CACHE_TTL_SECS)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum IndexOrigin {
    /// A local registry file, read directly.
    Local,
    /// Just downloaded (and cached).
    Fetched,
    /// A cache entry younger than the TTL.
    Cache { age_secs: u64 },
    /// An expired cache entry used because the network was off or failed.
    Stale { age_secs: u64, reason: String },
}

#[derive(Debug, Clone)]
pub struct LoadedIndex {
    pub index: Index,
    pub source: RegistrySource,
    pub origin: IndexOrigin,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IndexError {
    Fetch(FetchError),
    /// Downloaded or cached text is not a valid index.
    Invalid(String),
}

impl IndexError {
    /// Human text including how to point at another registry.
    pub fn describe(&self, source: &RegistrySource) -> String {
        match self {
            IndexError::Fetch(e) => describe_registry_error(e, source),
            IndexError::Invalid(m) => format!("the registry {} is unusable: {m}", source.label()),
        }
    }
}

impl LoadedIndex {
    /// One-line note for the user when the data is not fresh, else `None`.
    pub fn notice(&self) -> Option<String> {
        match &self.origin {
            IndexOrigin::Stale { age_secs, reason } => Some(format!(
                "using the cached registry index from {} ago ({reason})",
                human_age(*age_secs)
            )),
            _ => None,
        }
    }
}

pub fn human_age(secs: u64) -> String {
    match secs {
        s if s < 90 => format!("{s}s"),
        s if s < 90 * 60 => format!("{}m", s / 60),
        s if s < 48 * 3600 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

#[derive(Serialize, Deserialize)]
struct CacheFile {
    source: String,
    fetched_at: u64,
    /// The raw index document.
    body: String,
}

fn read_cache(paths: &Paths, source: &RegistrySource) -> Option<(Index, u64)> {
    let text = std::fs::read_to_string(paths.index_cache_file()).ok()?;
    let c: CacheFile = serde_json::from_str(&text).ok()?;
    if c.source != source.label() {
        return None; // cached for another registry
    }
    Index::parse(&c.body).ok().map(|i| (i, c.fetched_at))
}

fn write_cache(paths: &Paths, source: &RegistrySource, body: &str, now: u64) {
    let c = CacheFile {
        source: source.label(),
        fetched_at: now,
        body: body.to_string(),
    };
    if let Ok(text) = serde_json::to_string(&c) {
        // A cache that cannot be written is not an error.
        let _ = atomic_write(&paths.index_cache_file(), &text);
    }
}

fn parse_bytes(bytes: Vec<u8>) -> Result<(Index, String), IndexError> {
    let text = String::from_utf8(bytes)
        .map_err(|_| IndexError::Invalid("the index is not valid UTF-8".into()))?;
    let idx = Index::parse(&text).map_err(|e| IndexError::Invalid(format!("{e:#}")))?;
    Ok((idx, text))
}

/// Load the registry index according to the caching rules above.
pub async fn load_index(
    paths: &Paths,
    source: &RegistrySource,
    cfg: &FetchConfig,
    opts: &LoadOpts,
) -> Result<LoadedIndex, IndexError> {
    let done = |index, origin| LoadedIndex {
        index,
        source: source.clone(),
        origin,
    };
    let url = match source {
        RegistrySource::File(p) => {
            let bytes = read_local(p, cfg.max_index_bytes).map_err(IndexError::Fetch)?;
            let (idx, _) = parse_bytes(bytes)?;
            return Ok(done(idx, IndexOrigin::Local));
        }
        RegistrySource::Remote(u) => u,
    };
    let now = opts.now();
    let cached = read_cache(paths, source);
    if let Some((idx, at)) = &cached {
        let age = now.saturating_sub(*at);
        // A cache stamped in the future (clock moved back, a copied file) is never fresh: it
        // would otherwise count as zero seconds old for as long as the clock stays behind it.
        if !opts.force_refresh && !opts.offline && *at <= now && age < opts.ttl() {
            return Ok(done(idx.clone(), IndexOrigin::Cache { age_secs: age }));
        }
    }
    let fail = |e: FetchError| -> Result<LoadedIndex, IndexError> {
        match &cached {
            Some((idx, at)) => Ok(done(
                idx.clone(),
                IndexOrigin::Stale {
                    age_secs: now.saturating_sub(*at),
                    reason: if opts.offline {
                        "offline".to_string()
                    } else {
                        format!("registry unreachable: {e}")
                    },
                },
            )),
            None => Err(IndexError::Fetch(e)),
        }
    };
    if opts.offline {
        // A fresh-enough cache is used silently; an old one with a notice.
        return match &cached {
            Some((idx, at)) if now.saturating_sub(*at) < opts.ttl() => Ok(done(
                idx.clone(),
                IndexOrigin::Cache {
                    age_secs: now.saturating_sub(*at),
                },
            )),
            _ => fail(FetchError::Offline(
                "no cached registry index; it has never been fetched on this machine".into(),
            )),
        };
    }
    let bytes = match http_get(url, cfg.max_index_bytes, cfg.index_timeout, cfg).await {
        Ok(b) => b,
        Err(e) => return fail(e),
    };
    let (idx, text) = parse_bytes(bytes)?;
    write_cache(paths, source, &text, now);
    Ok(done(idx, IndexOrigin::Fetched))
}

/// A registry entry picked for installation, with everything needed to fetch it.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedEntry {
    pub name: String,
    pub description: String,
    pub license: Option<String>,
    pub homepage: Option<String>,
    pub version: IndexVersion,
    pub source: RegistrySource,
}

/// Find `name` (optionally `name@version`) in the loaded index and pick the version.
pub fn resolve(
    loaded: &LoadedIndex,
    spec: &str,
    cli_version: &str,
) -> anyhow::Result<ResolvedEntry> {
    let (name, requested) = split_spec(spec);
    let p: &IndexPlugin = loaded.index.find(name).ok_or_else(|| {
        anyhow::anyhow!(
            "plugin '{name}' is not in the registry ({}); try `pipishrimp plugin search`",
            loaded.source.label()
        )
    })?;
    let v = p.select(requested, cli_version)?;
    Ok(ResolvedEntry {
        name: p.name.clone(),
        description: p.description.clone(),
        license: p.license.clone(),
        homepage: p.homepage.clone(),
        version: v.clone(),
        source: loaded.source.clone(),
    })
}

/// `docs-skills@1.2.0` -> (`docs-skills`, Some(`1.2.0`)).
pub fn split_spec(spec: &str) -> (&str, Option<&str>) {
    match spec.split_once('@') {
        Some((n, v)) if !v.is_empty() => (n, Some(v)),
        Some((n, _)) => (n, None),
        None => (spec, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    pub(crate) fn index_json(ver: &str) -> String {
        serde_json::json!({"schema":1,"plugins":[{"name":"p","description":"d","versions":[
            {"version":ver,"url":"p.tgz","sha256":SHA,"size":10,
             "provides":{"commands":["rev"]}}]}]})
        .to_string()
    }

    fn paths(t: &Path) -> Paths {
        Paths {
            config_dir: t.join("cfg"),
            data_dir: t.join("data"),
        }
    }

    fn cfg() -> FetchConfig {
        let mut c = FetchConfig::new("0.0.6");
        c.allow_insecure = true;
        c.index_timeout = Duration::from_secs(5);
        c
    }

    fn at(now: u64) -> LoadOpts {
        LoadOpts {
            now_unix: Some(now),
            ..Default::default()
        }
    }

    async fn server(body: &str) -> MockServer {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/index.json"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&s)
            .await;
        s
    }

    #[tokio::test]
    async fn fetch_then_cache_then_ttl_expiry_refetches() {
        let t = tempfile::tempdir().unwrap();
        let p = paths(t.path());
        let s = server(&index_json("1.0.0")).await;
        let src = RegistrySource::Remote(format!("{}/index.json", s.uri()));
        let l = load_index(&p, &src, &cfg(), &at(1000)).await.unwrap();
        assert_eq!(l.origin, IndexOrigin::Fetched);
        assert!(p.index_cache_file().exists());
        // within the TTL: served from cache, no request
        let l = load_index(&p, &src, &cfg(), &at(1000 + 3600))
            .await
            .unwrap();
        assert_eq!(l.origin, IndexOrigin::Cache { age_secs: 3600 });
        assert_eq!(s.received_requests().await.unwrap().len(), 1);
        // after the TTL: fetched again
        let l = load_index(&p, &src, &cfg(), &at(1000 + CACHE_TTL_SECS + 1))
            .await
            .unwrap();
        assert_eq!(l.origin, IndexOrigin::Fetched);
        assert_eq!(s.received_requests().await.unwrap().len(), 2);
        // force refresh ignores a fresh cache
        let mut o = at(1000 + CACHE_TTL_SECS + 2);
        o.force_refresh = true;
        load_index(&p, &src, &cfg(), &o).await.unwrap();
        assert_eq!(s.received_requests().await.unwrap().len(), 3);
        // the request carries the generic user agent and no credentials
        let r = &s.received_requests().await.unwrap()[0];
        assert_eq!(r.headers.get("user-agent").unwrap(), "pipishrimp/0.0.6");
        assert!(r.headers.get("authorization").is_none());
        assert!(r.headers.get("cookie").is_none());
    }

    #[tokio::test]
    async fn offline_uses_cache_only_and_never_the_network() {
        let t = tempfile::tempdir().unwrap();
        let p = paths(t.path());
        let s = server(&index_json("1.0.0")).await;
        let src = RegistrySource::Remote(format!("{}/index.json", s.uri()));
        // nothing cached: offline is an error that says so
        let mut off = at(5000);
        off.offline = true;
        let e = load_index(&p, &src, &cfg(), &off).await.unwrap_err();
        assert!(
            matches!(e, IndexError::Fetch(FetchError::Offline(_))),
            "{e:?}"
        );
        assert!(e.describe(&src).contains("pipishrimp plugin refresh"));
        assert_eq!(s.received_requests().await.unwrap().len(), 0);
        // cached, fresh: used silently; stale: used with a notice
        load_index(&p, &src, &cfg(), &at(5000)).await.unwrap();
        assert_eq!(s.received_requests().await.unwrap().len(), 1);
        let l = load_index(&p, &src, &cfg(), &off).await.unwrap();
        assert!(l.notice().is_none());
        let mut stale = at(5000 + 3 * CACHE_TTL_SECS);
        stale.offline = true;
        let l = load_index(&p, &src, &cfg(), &stale).await.unwrap();
        let n = l.notice().unwrap();
        assert!(n.contains("3d ago") && n.contains("offline"), "{n}");
        assert_eq!(s.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn stale_cache_survives_an_unreachable_registry() {
        let t = tempfile::tempdir().unwrap();
        let p = paths(t.path());
        let s = server(&index_json("1.0.0")).await;
        let src = RegistrySource::Remote(format!("{}/index.json", s.uri()));
        load_index(&p, &src, &cfg(), &at(0)).await.unwrap();
        s.reset().await; // every path is a 404 from now on
        let l = load_index(&p, &src, &cfg(), &at(2 * CACHE_TTL_SECS))
            .await
            .unwrap();
        assert!(matches!(l.origin, IndexOrigin::Stale { .. }));
        assert!(l.notice().unwrap().contains("unreachable"));
        // a cache written for another registry is not used
        let other = RegistrySource::Remote(format!("{}/other.json", s.uri()));
        assert!(load_index(&p, &other, &cfg(), &at(2 * CACHE_TTL_SECS))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn invalid_or_oversize_index_is_an_error_and_not_cached() {
        let t = tempfile::tempdir().unwrap();
        let p = paths(t.path());
        let s = server("{\"schema\": 1, \"plugins\": \"nope\"}").await;
        let src = RegistrySource::Remote(format!("{}/index.json", s.uri()));
        let e = load_index(&p, &src, &cfg(), &at(0)).await.unwrap_err();
        assert!(matches!(e, IndexError::Invalid(_)), "{e:?}");
        assert!(!p.index_cache_file().exists());
        let s = server(&"x".repeat(1024 * 1024 + 10)).await;
        let src = RegistrySource::Remote(format!("{}/index.json", s.uri()));
        let e = load_index(&p, &src, &cfg(), &at(0)).await.unwrap_err();
        assert_eq!(e, IndexError::Fetch(FetchError::TooLarge(1024 * 1024)));
        // a corrupted cache file is ignored, not fatal
        std::fs::create_dir_all(p.cache_dir()).unwrap();
        std::fs::write(p.index_cache_file(), "{{{").unwrap();
        let s = server(&index_json("1.0.0")).await;
        let src = RegistrySource::Remote(format!("{}/index.json", s.uri()));
        assert!(load_index(&p, &src, &cfg(), &at(0)).await.is_ok());
    }

    #[tokio::test]
    async fn local_registry_is_read_directly_even_offline() {
        let t = tempfile::tempdir().unwrap();
        let p = paths(t.path());
        let f = t.path().join("index.json");
        std::fs::write(&f, index_json("2.0.0")).unwrap();
        let src = RegistrySource::File(f.clone());
        let mut o = at(0);
        o.offline = true;
        let l = load_index(&p, &src, &cfg(), &o).await.unwrap();
        assert_eq!(l.origin, IndexOrigin::Local);
        assert!(!p.index_cache_file().exists());
        std::fs::write(&f, index_json("3.0.0")).unwrap();
        let l = load_index(&p, &src, &cfg(), &o).await.unwrap();
        assert_eq!(l.index.plugins[0].versions[0].version, "3.0.0");
        std::fs::remove_file(&f).unwrap();
        assert!(load_index(&p, &src, &cfg(), &o).await.is_err());
    }

    #[test]
    fn spec_and_resolve() {
        assert_eq!(split_spec("a"), ("a", None));
        assert_eq!(split_spec("a@1.0.0"), ("a", Some("1.0.0")));
        assert_eq!(split_spec("a@"), ("a", None));
        let l = LoadedIndex {
            index: Index::parse(&index_json("1.0.0")).unwrap(),
            source: RegistrySource::File("/r/index.json".into()),
            origin: IndexOrigin::Local,
        };
        let r = resolve(&l, "p", "0.0.6").unwrap();
        assert_eq!(r.version.version, "1.0.0");
        assert!(resolve(&l, "zzz", "0.0.6")
            .unwrap_err()
            .to_string()
            .contains("not in the registry"));
        assert!(resolve(&l, "p@9.0.0", "0.0.6").is_err());
    }
}
