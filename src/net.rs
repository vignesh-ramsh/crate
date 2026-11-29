//! Client identification, IP allowlists and per-IP rate limiting.
//!
//! * **Client IP.** `X-Real-IP` is believed only when the TCP peer is in
//!   `trusted_proxies` (Nginx on loopback by default). Anyone else who sends the
//!   header is ignored, so it cannot be used to dodge allowlists or limits.
//!   IPv4-mapped IPv6 (`::ffff:1.2.3.4`) is folded to IPv4 first.
//! * **Allowlists.** Separate CIDR lists for the management API (`upload`)
//!   and for delivery (`download`). Empty list = open to everyone.
//! * **Rate limits.** Token bucket per client, separate for both classes.
//!   IPv6 clients are bucketed per /64, because one subscriber usually owns a
//!   whole /64 and could otherwise rotate addresses for free.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Mutex,
    time::Instant,
};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{Extensions, HeaderMap},
    middleware::Next,
    response::{IntoResponse, Response},
};
use ipnet::IpNet;

use crate::{
    app::AppState,
    config::{Config, Rate},
    error::AppError,
};

/// The resolved client address, stored in request extensions by [`guard`].
#[derive(Debug, Clone, Copy)]
pub struct ClientIp(pub IpAddr);

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

pub fn resolve_client_ip(headers: &HeaderMap, ext: &Extensions, trusted: &[IpNet]) -> IpAddr {
    if let Some(ClientIp(ip)) = ext.get::<ClientIp>() {
        return *ip;
    }
    let peer = ext
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| canonical(c.0.ip()))
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    if trusted.iter().any(|n| n.contains(&peer)) {
        if let Some(ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
        {
            return canonical(ip);
        }
    }
    peer
}

pub struct Allowlist(Vec<IpNet>);

impl Allowlist {
    pub fn new(nets: Vec<IpNet>) -> Self {
        Self(nets)
    }
    pub fn allows(&self, ip: IpAddr) -> bool {
        self.0.is_empty() || self.0.iter().any(|n| n.contains(&ip))
    }
}

/// Token-bucket limiter keyed by client (IPv4 address or IPv6 /64).
pub struct RateLimiter {
    rate: f64,
    burst: f64,
    max_tracked: usize,
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
}

fn bucket_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

impl RateLimiter {
    /// `None` when the limit is disabled (`per_second = 0`).
    pub fn new(rate: Rate, max_tracked: usize) -> Option<Self> {
        (rate.per_second > 0.0).then(|| Self {
            rate: rate.per_second,
            burst: rate.burst as f64,
            max_tracked: max_tracked.max(1),
            buckets: Mutex::new(HashMap::new()),
        })
    }

    /// `Err(retry_after_secs)` when the client is over its budget.
    pub fn check(&self, ip: IpAddr) -> Result<(), u64> {
        let key = bucket_key(ip);
        let now = Instant::now();
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= self.max_tracked && !map.contains_key(&key) {
            self.prune(&mut map, now);
            if map.len() >= self.max_tracked {
                // Table full of active clients (address-spraying attack):
                // start over rather than lock out every new legitimate client.
                tracing::warn!(tracked = map.len(), "rate limiter table full, resetting");
                map.clear();
            }
        }
        let (tokens, last) = map.entry(key).or_insert((self.burst, now));
        *tokens = (*tokens + now.duration_since(*last).as_secs_f64() * self.rate).min(self.burst);
        *last = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            Ok(())
        } else {
            Err((((1.0 - *tokens) / self.rate).ceil() as u64).max(1))
        }
    }

    /// Drops buckets that have refilled completely (idle clients).
    fn prune(&self, map: &mut HashMap<IpAddr, (f64, Instant)>, now: Instant) {
        let (rate, burst) = (self.rate, self.burst);
        map.retain(|_, (t, last)| *t + now.duration_since(*last).as_secs_f64() * rate < burst);
    }

    pub fn prune_idle(&self) {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        self.prune(&mut map, Instant::now());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Management API: uploads, links, metadata.
    Upload,
    /// File delivery: one-time links and public files.
    Download,
}

pub struct Guards {
    upload_allow: Allowlist,
    download_allow: Allowlist,
    pub upload_limit: Option<RateLimiter>,
    pub download_limit: Option<RateLimiter>,
}

impl Guards {
    pub fn new(cfg: &Config) -> Self {
        let max = cfg.rate_limit.max_tracked_ips;
        Self {
            upload_allow: Allowlist::new(cfg.ip_allowlist.upload.clone()),
            download_allow: Allowlist::new(cfg.ip_allowlist.download.clone()),
            upload_limit: RateLimiter::new(cfg.rate_limit.upload, max),
            download_limit: RateLimiter::new(cfg.rate_limit.download, max),
        }
    }

    pub fn check(&self, class: Class, ip: IpAddr) -> Result<(), AppError> {
        let (allow, limit) = match class {
            Class::Upload => (&self.upload_allow, &self.upload_limit),
            Class::Download => (&self.download_allow, &self.download_limit),
        };
        if !allow.allows(ip) {
            return Err(AppError::Forbidden);
        }
        if let Some(l) = limit {
            l.check(ip)
                .map_err(|retry_after| AppError::TooManyRequests { retry_after })?;
        }
        Ok(())
    }
}

/// Middleware: resolve client IP → allowlist (403) → rate limit (429).
/// Runs before authentication so key guessing is throttled too.
pub async fn guard(
    State((st, class)): State<(AppState, Class)>,
    mut req: Request,
    next: Next,
) -> Response {
    let ip = resolve_client_ip(req.headers(), req.extensions(), &st.cfg.trusted_proxies);
    if let Err(e) = st.guards.check(class, ip) {
        if matches!(e, AppError::Forbidden) {
            tracing::warn!(%ip, ?class, "blocked by ip allowlist");
        }
        return e.into_response();
    }
    req.extensions_mut().insert(ClientIp(ip));
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_real_ip_only_from_trusted_peer() {
        let trusted: Vec<IpNet> = vec!["127.0.0.1/32".parse().unwrap()];
        let mut h = HeaderMap::new();
        h.insert("x-real-ip", "203.0.113.9".parse().unwrap());

        let mut ext = Extensions::new();
        ext.insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
        assert_eq!(
            resolve_client_ip(&h, &ext, &trusted),
            "203.0.113.9".parse::<IpAddr>().unwrap()
        );

        let mut ext = Extensions::new();
        ext.insert(ConnectInfo(SocketAddr::from(([198, 51, 100, 7], 5000))));
        assert_eq!(
            resolve_client_ip(&h, &ext, &trusted),
            "198.51.100.7".parse::<IpAddr>().unwrap(),
            "spoofed header ignored"
        );

        // ::ffff:127.0.0.1 counts as loopback.
        let mut ext = Extensions::new();
        ext.insert(ConnectInfo(
            "[::ffff:127.0.0.1]:5000".parse::<SocketAddr>().unwrap(),
        ));
        assert_eq!(
            resolve_client_ip(&h, &ext, &trusted),
            "203.0.113.9".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn allowlist() {
        let open = Allowlist::new(vec![]);
        assert!(open.allows("8.8.8.8".parse().unwrap()));
        let l = Allowlist::new(vec![
            "10.0.0.0/8".parse().unwrap(),
            "2001:db8::/32".parse().unwrap(),
        ]);
        assert!(l.allows("10.1.2.3".parse().unwrap()));
        assert!(l.allows("2001:db8::1".parse().unwrap()));
        assert!(!l.allows("11.0.0.1".parse().unwrap()));
    }

    #[test]
    fn token_bucket() {
        let l = RateLimiter::new(
            Rate {
                per_second: 1.0,
                burst: 3,
            },
            10,
        )
        .unwrap();
        let ip: IpAddr = "1.2.3.4".parse().unwrap();
        assert!(l.check(ip).is_ok());
        assert!(l.check(ip).is_ok());
        assert!(l.check(ip).is_ok());
        assert_eq!(l.check(ip), Err(1));
        assert!(
            l.check("1.2.3.5".parse().unwrap()).is_ok(),
            "other clients unaffected"
        );
        // Same IPv6 /64 shares a bucket.
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2::ffff".parse().unwrap();
        for _ in 0..3 {
            assert!(l.check(a).is_ok());
        }
        assert!(l.check(b).is_err());
        assert!(RateLimiter::new(
            Rate {
                per_second: 0.0,
                burst: 0
            },
            10
        )
        .is_none());
    }
}
