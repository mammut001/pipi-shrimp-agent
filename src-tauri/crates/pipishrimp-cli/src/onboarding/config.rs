//! Non-secret settings: `<config dir>/pipishrimp/config.toml`.
//!
//! ```toml
//! provider = "openai"            # catalog id
//! base_url = "https://..."       # optional override (required for *-compatible)
//! model = "gpt-4.1"
//! ```
//! The API key is NEVER stored here (see `secrets`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Config {
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
}

/// `PIPISHRIMP_CONFIG_DIR` overrides the platform config dir.
pub fn config_dir() -> Option<PathBuf> {
    if let Ok(d) = std::env::var("PIPISHRIMP_CONFIG_DIR") {
        if !d.is_empty() {
            return Some(PathBuf::from(d));
        }
    }
    dirs::config_dir().map(|d| d.join("pipishrimp"))
}

pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("config.toml"))
}

pub fn load_from(path: &Path) -> anyhow::Result<Option<Config>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(toml::from_str(&s)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn save_to(path: &Path, cfg: &Config) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, toml::to_string_pretty(cfg)?)?;
    Ok(())
}

pub fn load() -> anyhow::Result<Option<Config>> {
    match config_path() {
        Some(p) => load_from(&p),
        None => Ok(None),
    }
}

pub fn save(cfg: &Config) -> anyhow::Result<()> {
    let p = config_path().ok_or_else(|| anyhow::anyhow!("no config directory available"))?;
    save_to(&p, cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_in_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        assert_eq!(load_from(&path).unwrap(), None);
        let cfg = Config {
            provider: Some("openai".into()),
            base_url: None,
            model: Some("gpt-4.1".into()),
        };
        save_to(&path, &cfg).unwrap();
        assert_eq!(load_from(&path).unwrap(), Some(cfg));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("provider = \"openai\""));
        assert!(!text.to_lowercase().contains("key"));
    }
}
