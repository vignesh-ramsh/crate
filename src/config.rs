use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use ipnet::IpNet;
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

/// How a *one-time* link behaves once it is first used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OneTimeMode {
    /// The first GET deletes the link. Range works inside that single
    /// response, but a broken download cannot be resumed.
    Strict,
    /// The first GET claims the link for one client (IP + User-Agent). Only
    /// that client may re-request it (Range/resume) until the resume window
    /// closes; everyone else gets 404.
    Bound,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinkConfig {
    /// Whether new links are single-use (`true`) or reusable until they
    /// expire (`false`).
    pub one_time: bool,
    /// Let API callers choose `"one_time": true|false` per link.
    pub allow_override: bool,
    pub one_time_mode: OneTimeMode,
    pub default_ttl_secs: u64,
    pub max_ttl_secs: u64,
    /// `bound` mode: how long after first use the claiming client may resume.
    pub resume_window_secs: u64,
    /// `bound` mode: include the client IP in the fingerprint.
    pub bind_ip: bool,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            one_time: true,
            allow_override: true,
            one_time_mode: OneTimeMode::Bound,
            default_ttl_secs: 300,
            max_ttl_secs: 86_400,
            resume_window_secs: 3_600,
            bind_ip: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UploadConfig {
    /// Maximum size of one file in bytes (multipart and resumable).
    pub max_file_size: u64,
    /// Idle lifetime of an unfinished resumable upload (refreshed by each chunk).
    pub session_ttl_secs: u64,
    /// Cap on concurrent unfinished resumable uploads.
    pub max_pending_sessions: usize,
    /// Refuse uploads that would leave less than this much free disk space.
    pub min_free_bytes: u64,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            max_file_size: 10 * 1024 * 1024 * 1024,
            session_ttl_secs: 86_400,
            max_pending_sessions: 1_000,
            min_free_bytes: 1024 * 1024 * 1024,
        }
    }
}

/// CIDR allowlists. An empty list means "allow everyone".
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IpAllowlistConfig {
    /// Applies to the whole management API (`/v1/*`): uploads, links, metadata.
    pub upload: Vec<IpNet>,
    /// Applies to file delivery (`/d/*`, `/p/*`).
    pub download: Vec<IpNet>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rate {
    /// Sustained requests per second per client IP. `0` disables the limit.
    pub per_second: f64,
    /// Requests allowed in a burst above the sustained rate.
    pub burst: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RateLimitConfig {
    pub upload: Rate,
    pub download: Rate,
    /// Upper bound on tracked client IPs (memory cap).
    pub max_tracked_ips: usize,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            upload: Rate {
                per_second: 10.0,
                burst: 30,
            },
            download: Rate {
                per_second: 20.0,
                burst: 60,
            },
            max_tracked_ips: 100_000,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThumbnailConfig {
    pub enabled: bool,
    /// Named sizes (longest edge in pixels). Only these can ever be generated.
    pub sizes: BTreeMap<String, u32>,
    pub default_size: String,
    /// JPEG quality 1..=100.
    pub quality: u8,
    /// Images larger than this many pixels are not decoded (decompression bombs).
    pub max_input_pixels: u64,
    /// Parallel thumbnail jobs (CPU bound).
    pub concurrency: usize,
    /// Generate the default size right after upload instead of on first request.
    pub eager: bool,
    /// Video thumbnails need ffmpeg.
    pub video: bool,
    pub ffmpeg_path: PathBuf,
    pub ffmpeg_timeout_secs: u64,
}

impl Default for ThumbnailConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sizes: BTreeMap::from([("sm".into(), 160), ("md".into(), 480), ("lg".into(), 1024)]),
            default_size: "md".into(),
            quality: 80,
            max_input_pixels: 100_000_000,
            concurrency: 2,
            eager: true,
            video: true,
            ffmpeg_path: "ffmpeg".into(),
            ffmpeg_timeout_secs: 30,
        }
    }
}

/// Soft-deleted files are kept (hidden) for a while, then removed for good by a background job.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PurgeConfig {
    /// `false` keeps soft-deleted files forever.
    pub enabled: bool,
    /// Days between a soft delete and the permanent removal of the bytes and metadata.
    /// `0` = removed by the next job run.
    pub retention_days: u64,
}

impl Default for PurgeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: 30,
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
    /// Redis / Valkey holding the temporary links. `rediss://` needs the
    /// `redis-tls` build feature. Put credentials in the URL or use
    /// `CRATE_REDIS_URL`.
    pub redis_url: String,
    /// Key namespace, so several deployments can share one Redis.
    pub redis_prefix: String,
    /// Peers whose `X-Real-IP` header is believed (normally only Nginx on
    /// loopback). For anyone else the TCP peer address is used.
    pub trusted_proxies: Vec<IpNet>,
    pub gc_interval_secs: u64,
    pub link: LinkConfig,
    pub upload: UploadConfig,
    pub ip_allowlist: IpAllowlistConfig,
    pub rate_limit: RateLimitConfig,
    pub thumbnail: ThumbnailConfig,
    pub purge: PurgeConfig,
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
            redis_url: "redis://127.0.0.1:6379/0".into(),
            redis_prefix: "crate:".into(),
            trusted_proxies: vec!["127.0.0.1/32".parse().unwrap(), "::1/128".parse().unwrap()],
            gc_interval_secs: 60,
            link: LinkConfig::default(),
            upload: UploadConfig::default(),
            ip_allowlist: IpAllowlistConfig::default(),
            rate_limit: RateLimitConfig::default(),
            thumbnail: ThumbnailConfig::default(),
            purge: PurgeConfig::default(),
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
        if let Ok(v) = std::env::var("CRATE_REDIS_URL") {
            cfg.redis_url = v;
        }
        if let Ok(v) = std::env::var("CRATE_DELIVERY") {
            cfg.delivery = match v.trim() {
                "x-accel" => Delivery::XAccel,
                "direct" => Delivery::Direct,
                other => bail!("CRATE_DELIVERY must be 'x-accel' or 'direct', got '{other}'"),
            };
        }
        if let Ok(v) = std::env::var("CRATE_TRUSTED_PROXIES") {
            cfg.trusted_proxies = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    s.parse::<IpNet>()
                        .with_context(|| format!("CRATE_TRUSTED_PROXIES: invalid CIDR '{s}'"))
                })
                .collect::<anyhow::Result<_>>()?;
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
        if self.link.resume_window_secs == 0 {
            bail!("link.resume_window_secs must be > 0");
        }
        if self.upload.max_file_size == 0 {
            bail!("upload.max_file_size must be > 0");
        }
        for (name, r) in [
            ("upload", self.rate_limit.upload),
            ("download", self.rate_limit.download),
        ] {
            if !(r.per_second >= 0.0 && r.per_second.is_finite())
                || (r.per_second > 0.0 && r.burst == 0)
            {
                bail!("rate_limit.{name}: per_second must be >= 0 and burst >= 1");
            }
        }
        if self.redis_prefix.is_empty() {
            bail!("redis_prefix must not be empty");
        }
        let t = &self.thumbnail;
        if t.enabled {
            if t.sizes.is_empty() || !t.sizes.contains_key(&t.default_size) {
                bail!("thumbnail.default_size must be one of thumbnail.sizes");
            }
            for (name, px) in &t.sizes {
                let ok_name = !name.is_empty()
                    && name.len() <= 16
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
                if !ok_name || !(16..=4096).contains(px) {
                    bail!(
                        "thumbnail size '{name}': names are [a-z0-9]{{1,16}}, sizes 16..=4096 px"
                    );
                }
            }
            if !(1..=100).contains(&t.quality) || t.concurrency == 0 {
                bail!("thumbnail.quality must be 1..=100 and concurrency >= 1");
            }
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
