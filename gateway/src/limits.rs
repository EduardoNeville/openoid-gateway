use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

use crate::config::LimitsConfig;

struct Bucket {
    tokens: f64,
    last_refill: Instant,
    last_seen: Instant,
}

struct Inner {
    buckets: HashMap<String, Bucket>,
    last_prune: Instant,
}

pub struct RateLimiter {
    rate_per_sec: f64,
    burst: f64,
    /// Both zero disables limiting (always allows).
    disabled: bool,
    inner: Mutex<Inner>,
}

impl RateLimiter {
    pub fn new(rate_per_min: u32, burst: u32) -> Self {
        Self {
            rate_per_sec: f64::from(rate_per_min) / 60.0,
            burst: f64::from(burst),
            disabled: rate_per_min == 0 && burst == 0,
            inner: Mutex::new(Inner {
                buckets: HashMap::new(),
                last_prune: Instant::now(),
            }),
        }
    }

    pub fn check(&self, key: &str) -> bool {
        self.check_at(key, Instant::now())
    }

    pub fn check_at(&self, key: &str, now: Instant) -> bool {
        if self.disabled {
            return true;
        }
        let mut inner = self.inner.lock().unwrap();
        if now
            .checked_duration_since(inner.last_prune)
            .is_some_and(|d| d >= Duration::from_secs(60))
        {
            let cutoff = now.checked_sub(Duration::from_secs(600));
            inner
                .buckets
                .retain(|_, b| cutoff.is_none_or(|c| b.last_seen > c));
            inner.last_prune = now;
        }

        let rate_per_sec = self.rate_per_sec;
        let burst = self.burst;
        let bucket = inner.buckets.entry(key.to_string()).or_insert(Bucket {
            tokens: burst,
            last_refill: now,
            last_seen: now,
        });
        let elapsed = now
            .checked_duration_since(bucket.last_refill)
            .unwrap_or(Duration::ZERO)
            .as_secs_f64();
        if elapsed > 0.0 {
            bucket.tokens = (bucket.tokens + elapsed * rate_per_sec).min(burst);
            bucket.last_refill = now;
        }
        bucket.last_seen = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    fn bucket_count(&self) -> usize {
        self.inner.lock().unwrap().buckets.len()
    }
}

/// Loopback, RFC 1918 private, link-local and IPv6 ULA: the docker network
/// (cloudflared -> Traefik -> gateway) and the local host port.
fn is_trusted_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// Right-most `X-Forwarded-For` hop that is not a trusted private proxy.
fn forwarded_client(headers: &HeaderMap) -> Option<IpAddr> {
    let mut hops = Vec::new();
    for value in headers.get_all("x-forwarded-for").iter() {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for part in text.split(',') {
            if let Ok(ip) = part.trim().parse::<IpAddr>() {
                hops.push(ip);
            }
        }
    }
    hops.iter().rev().find(|ip| !is_trusted_peer(**ip)).copied()
}

/// Client IP policy. Forwarded headers are only considered when the TCP peer is
/// loopback/private: `trust_headers` are checked first (`CF-Connecting-IP`
/// behind Cloudflare), then the right-most untrusted `X-Forwarded-For` hop,
/// else the peer itself. Values from a public peer, or malformed values, fall
/// back to the peer; the left-most XFF hop is never trusted on its own.
pub fn client_ip(
    headers: &HeaderMap,
    peer: Option<IpAddr>,
    limits: &LimitsConfig,
) -> Option<IpAddr> {
    if let Some(peer_ip) = peer
        && is_trusted_peer(peer_ip)
    {
        for name in &limits.trust_headers {
            let header = name.trim().to_ascii_lowercase();
            if let Some(ip) = headers
                .get(header.as_str())
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<IpAddr>().ok())
            {
                return Some(ip);
            }
        }
        if limits.trust_forwarded_for
            && let Some(ip) = forwarded_client(headers)
        {
            return Some(ip);
        }
    }
    peer
}

pub fn client_key(headers: &HeaderMap, peer: Option<IpAddr>, limits: &LimitsConfig) -> String {
    client_ip(headers, peer, limits)
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn burst_then_rate_limited() {
        let limiter = RateLimiter::new(60, 3);
        let t0 = Instant::now();
        assert!(limiter.check_at("1.2.3.4", t0));
        assert!(limiter.check_at("1.2.3.4", t0));
        assert!(limiter.check_at("1.2.3.4", t0));
        assert!(!limiter.check_at("1.2.3.4", t0));
        // Other keys have their own bucket.
        assert!(limiter.check_at("5.6.7.8", t0));
    }

    #[test]
    fn refills_at_configured_rate() {
        let limiter = RateLimiter::new(60, 2);
        let t0 = Instant::now();
        assert!(limiter.check_at("k", t0));
        assert!(limiter.check_at("k", t0));
        assert!(!limiter.check_at("k", t0));
        // 60/min = 1 token per second.
        assert!(limiter.check_at("k", t0 + Duration::from_secs(1)));
        assert!(!limiter.check_at("k", t0 + Duration::from_secs(1)));
        // Refill caps at burst even after a long idle period.
        assert!(limiter.check_at("k", t0 + Duration::from_secs(3600)));
        assert!(limiter.check_at("k", t0 + Duration::from_secs(3600)));
        assert!(!limiter.check_at("k", t0 + Duration::from_secs(3600)));
    }

    #[test]
    fn zero_rate_and_burst_disables_the_limiter() {
        let limiter = RateLimiter::new(0, 0);
        let t0 = Instant::now();
        for _ in 0..100 {
            assert!(limiter.check_at("acct_1", t0));
        }
        assert_eq!(limiter.bucket_count(), 0);
    }

    #[test]
    fn prunes_idle_buckets() {
        let limiter = RateLimiter::new(60, 2);
        let t0 = Instant::now();
        limiter.check_at("old", t0);
        limiter.check_at("fresh", t0 + Duration::from_secs(120));
        assert_eq!(limiter.bucket_count(), 2);
        // Prune runs after the 60s interval and drops entries idle for more than 10 minutes.
        limiter.check_at("fresh", t0 + Duration::from_secs(700));
        assert_eq!(limiter.bucket_count(), 1);
        limiter.check_at("old", t0 + Duration::from_secs(700));
        assert_eq!(limiter.bucket_count(), 2);
    }

    fn policy() -> LimitsConfig {
        LimitsConfig::default()
    }

    #[test]
    fn client_key_uses_cf_connecting_ip_from_private_peer() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.5"));
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.7, 172.19.0.6"),
        );
        let peer = Some("172.19.0.6".parse::<IpAddr>().unwrap());
        assert_eq!(client_key(&headers, peer, &policy()), "203.0.113.5");
    }

    #[test]
    fn client_key_ignores_spoofed_left_most_forwarded_hop() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.1, 203.0.113.9, 172.19.0.6"),
        );
        let peer = Some("172.19.0.6".parse::<IpAddr>().unwrap());
        assert_eq!(client_key(&headers, peer, &policy()), "203.0.113.9");
    }

    #[test]
    fn client_key_uses_peer_for_untrusted_or_direct_peer() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.5"));
        headers.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.1"));
        let public_peer = Some("198.51.100.20".parse::<IpAddr>().unwrap());
        assert_eq!(
            client_key(&headers, public_peer, &policy()),
            "198.51.100.20"
        );

        let private_peer = Some("172.19.0.6".parse::<IpAddr>().unwrap());
        assert_eq!(
            client_key(&HeaderMap::new(), private_peer, &policy()),
            "172.19.0.6"
        );
        assert_eq!(client_key(&HeaderMap::new(), None, &policy()), "unknown");
    }

    #[test]
    fn client_key_falls_back_on_malformed_ip() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", HeaderValue::from_static("not-an-ip"));
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("also-bad, none"),
        );
        let peer = Some("172.19.0.6".parse::<IpAddr>().unwrap());
        assert_eq!(client_key(&headers, peer, &policy()), "172.19.0.6");

        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", HeaderValue::from_static("999.1.1.1"));
        assert_eq!(client_key(&headers, peer, &policy()), "172.19.0.6");
    }

    #[test]
    fn client_key_forwarded_for_toggle_and_all_private_hops() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("10.0.0.5, 172.19.0.6"),
        );
        let peer = Some("172.19.0.6".parse::<IpAddr>().unwrap());
        assert_eq!(client_key(&headers, peer, &policy()), "172.19.0.6");

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, 10.0.0.1"),
        );
        let mut limits = policy();
        limits.trust_forwarded_for = false;
        assert_eq!(client_key(&headers, peer, &limits), "172.19.0.6");
    }
}
