//! In-process token bucket for `/v1`. `rps == 0` allows every request.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Bucket {
    tokens: f64,
    updated: Instant,
}

const MAX_BUCKETS: usize = 4096;
const IDLE: Duration = Duration::from_secs(10 * 60);

pub struct RateLimiter {
    rps: u32,
    buckets: Mutex<HashMap<IpAddr, Bucket>>,
}

impl RateLimiter {
    pub fn new(rps: u32) -> Self {
        Self {
            rps,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn rps(&self) -> u32 {
        self.rps
    }

    /// `true` when the request may proceed. A disabled limiter always allows.
    pub fn allow(&self, ip: IpAddr) -> bool {
        if self.rps == 0 {
            return true;
        }
        let mut buckets = self.buckets.lock().unwrap();
        let now = Instant::now();
        prune(&mut buckets, now);
        let capacity = self.rps as f64;
        let bucket = buckets.entry(ip).or_insert(Bucket {
            tokens: capacity,
            updated: now,
        });
        let elapsed = now.saturating_duration_since(bucket.updated).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * capacity).min(capacity);
        bucket.updated = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

fn prune(buckets: &mut HashMap<IpAddr, Bucket>, now: Instant) {
    buckets.retain(|_, bucket| now.saturating_duration_since(bucket.updated) < IDLE);
    while buckets.len() > MAX_BUCKETS {
        let Some(oldest) = buckets.iter().min_by_key(|(_, bucket)| bucket.updated).map(|(ip, _)| *ip) else {
            break;
        };
        buckets.remove(&oldest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_rps_stays_off() {
        let limiter = RateLimiter::new(0);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..50 {
            assert!(limiter.allow(ip));
        }
    }

    #[test]
    fn a_burst_past_the_limit_is_rejected() {
        let limiter = RateLimiter::new(1);
        let ip: IpAddr = "10.0.0.8".parse().unwrap();
        assert!(limiter.allow(ip));
        assert!(!limiter.allow(ip));
    }

    #[test]
    fn prune_drops_idle_buckets_and_keeps_the_map_bounded() {
        let mut buckets = HashMap::new();
        let now = Instant::now();
        let idle = "10.0.0.1".parse().unwrap();
        let fresh = "10.0.0.2".parse().unwrap();
        buckets.insert(idle, Bucket { tokens: 1.0, updated: now - IDLE - Duration::from_secs(1) });
        buckets.insert(fresh, Bucket { tokens: 1.0, updated: now });
        prune(&mut buckets, now);
        assert!(!buckets.contains_key(&idle));
        assert!(buckets.contains_key(&fresh));

        let mut many = HashMap::new();
        for n in 0..(MAX_BUCKETS as u32 + 3) {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(n + 1));
            many.insert(ip, Bucket { tokens: 1.0, updated: now + Duration::from_millis(n as u64) });
        }
        prune(&mut many, now + Duration::from_secs(1));
        assert_eq!(many.len(), MAX_BUCKETS);
    }
}
