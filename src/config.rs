use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::Deserialize;

/// How file bytes reach the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Delivery {
    /// Production: the app answers with `X-Accel-Redirect` and Nginx streams
    /// the file (sendfile, Range, ETag, If-Range).
    XAccel,
    /// Development / no Nginx: the app streams the file itself (Range supported).
    Direct,
}

/// What "one-time" means for a download link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkMode {
    /// The first GET deletes the token. Range still works inside that single
    /// response, but a broken download cannot be resumed.
    Strict,
    /// The first GET *claims* the token for one client (IP + User-Agent
    /// fingerprint). Only that client may re-request it (Range/resume) until
    /// the resume window closes. Every other client gets 404.
    Bound,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinkConfig {
    /// Lifetime of an unused link.
    pub default_ttl_secs: u64,
    /// Upper bound a caller may request.
    pub max_ttl_secs: u64,
    pub mode: LinkMode,
    /// In `bound` mode: how long after the first use the claiming client may resume.
    pub resume_window_secs: u64,
    /// In `bound` mode: include the client IP in the fingerprint (disable for
    /// mobile clients that hop networks).
    pub bind_ip: bool,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            default_ttl_secs: 300,
            max_ttl_secs: 86_400,
            mode: LinkMode::Bound,
            resume_window_secs: 3_600,
            bind_ip: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UploadConfig {
    /// Maximum size of a single file in bytes (multipart and resumable).
    pub max_file_size: u64,
    /// Idle lifetime of an unfinished resumable upload (refreshed on every chunk).
    pub session_ttl_secs: u64,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            max_file_size: 10 * 1024 * 1024 * 1024,
            session_ttl_secs: 86_400,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Address the app listens on. Keep it on loopback; Nginx is the only client.
    pub listen: String,
    /// Root of the vault. `~` is expanded.
    pub storage_root: PathBuf,
    /// External base URL (what clients see, i.e. Nginx), no trailing slash.
    pub public_base_url: String,
    /// Nginx `internal` location prefix that maps onto `storage_root`.
    pub internal_prefix: String,
    pub delivery: Delivery,
    /// SHA-256 (hex) of each accepted API key. Plain keys are never stored.
    pub api_key_hashes: Vec<String>,
    /// Trust `X-Real-IP` from Nginx. Only safe when `listen` is loopback/private.
    pub trust_proxy_headers: bool,
    pub gc_interval_secs: u64,
    pub link: LinkConfig,
    pub upload: UploadConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8088".into(),
            storage_root: PathBuf::from("~/crate-vault"),
            public_base_url: "http://localhost:8080".into(),
            internal_prefix: "/_vault".into(),
            delivery: Delivery::XAccel,
            api_key_hashes: Vec::new(),
            trust_proxy_headers: true,
            gc_interval_secs: 60,
            link: LinkConfig::default(),
            upload: UploadConfig::default(),
        }
    }
}

impl Config {
    /// Loads the TOML file (if any), then applies `CRATE_*` environment overrides.
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let mut cfg = match path {
            Some(p) => {
                let raw = std::fs::read_to_string(p)
                    .with_context(|| format!("reading config {}", p.display()))?;
                toml::from_str(&raw).with_context(|| format!("parsing config {}", p.display()))?
            }
            None => Config::default(),
        };
        if let Ok(v) = std::env::var("CRATE_LISTEN") {
            cfg.listen = v;
        }
        if let Ok(v) = std::env::var("CRATE_STORAGE_ROOT") {
            cfg.storage_root = v.into();
        }
        if let Ok(v) = std::env::var("CRATE_PUBLIC_BASE_URL") {
            cfg.public_base_url = v;
        }
        if let Ok(v) = std::env::var("CRATE_API_KEY_HASHES") {
            cfg.api_key_hashes = v
                .split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
        }
        cfg.finish()
    }

    /// Normalises and validates. Called by [`Config::load`]; call it yourself
    /// when building a `Config` in code.
    pub fn finish(mut self) -> anyhow::Result<Self> {
        self.storage_root = expand_tilde(&self.storage_root);
        self.public_base_url = self.public_base_url.trim_end_matches('/').to_owned();
        self.internal_prefix = format!("/{}", self.internal_prefix.trim_matches('/'));
        if self.internal_prefix == "/" {
            bail!("internal_prefix must not be '/'");
        }
        if self.api_key_hashes.is_empty() {
            bail!("no API keys configured: set api_key_hashes (run `crate-vault gen-key`)");
        }
        for h in &self.api_key_hashes {
            parse_key_hash(h)?;
        }
        if self.link.default_ttl_secs == 0 || self.link.default_ttl_secs > self.link.max_ttl_secs {
            bail!("link.default_ttl_secs must be in 1..=link.max_ttl_secs");
        }
        if self.upload.max_file_size == 0 {
            bail!("upload.max_file_size must be > 0");
        }
        Ok(self)
    }

    pub fn key_hashes(&self) -> Vec<[u8; 32]> {
        self.api_key_hashes
            .iter()
            .map(|h| parse_key_hash(h).expect("validated in finish()"))
            .collect()
    }
}

fn parse_key_hash(h: &str) -> anyhow::Result<[u8; 32]> {
    let bytes = hex::decode(h.trim()).context("api_key_hashes entries must be hex")?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("api_key_hashes entries must be 32-byte SHA-256 hex"))
}

fn expand_tilde(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if s == "~" || s.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(s.trim_start_matches('~').trim_start_matches('/'));
        }
    }
    p.to_path_buf()
}
