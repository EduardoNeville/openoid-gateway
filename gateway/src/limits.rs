use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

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
    inner: Mutex<Inner>,
}

impl RateLimiter {
    pub fn new(rate_per_min: u32, burst: u32) -> Self {
        Self {
            rate_per_sec: f64::from(rate_per_min) / 60.0,
            burst: f64::from(burst),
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

/// First `X-Forwarded-For` hop when configured (Traefik appends), else the peer address.
pub fn client_key(headers: &HeaderMap, peer: Option<IpAddr>, trust_forwarded_for: bool) -> String {
    if trust_forwarded_for
        && let Some(first) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
        && !first.is_empty()
    {
        return first.to_string();
    }
    peer.map(|ip| ip.to_string())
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

    #[test]
    fn client_key_prefers_first_forwarded_hop_when_trusted() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.5, 10.0.0.1"),
        );
        let peer = Some("10.0.0.9".parse::<IpAddr>().unwrap());
        assert_eq!(client_key(&headers, peer, true), "203.0.113.5");
        assert_eq!(client_key(&headers, peer, false), "10.0.0.9");
        assert_eq!(client_key(&HeaderMap::new(), peer, true), "10.0.0.9");
        assert_eq!(client_key(&HeaderMap::new(), None, true), "unknown");
    }
}
