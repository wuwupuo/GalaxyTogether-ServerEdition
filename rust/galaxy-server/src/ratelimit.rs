//! Small, dependency-free token buckets and the per-IP authentication
//! failure limiter. All time calculations use a monotonic `Instant`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// Continuous-refill token bucket. `try_consume_at` is deterministic when
/// supplied with an explicit `now`, which makes the limiters unit-testable.
#[derive(Debug, Clone, Copy)]
pub struct TokenBucket {
    tokens: f64,
    capacity: f64,
    rate: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(rate: f64, burst: f64) -> Self {
        let capacity = if burst.is_finite() && burst > 0.0 {
            burst
        } else {
            0.0
        };
        let rate = if rate.is_finite() && rate > 0.0 {
            rate
        } else {
            0.0
        };
        Self {
            tokens: capacity,
            capacity,
            rate,
            last: Instant::now(),
        }
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }

    pub fn capacity(&self) -> f64 {
        self.capacity
    }

    pub fn last_used(&self) -> Instant {
        self.last
    }

    /// Tokens currently available at `now` without mutating the bucket.
    pub fn available_at(&self, now: Instant) -> f64 {
        let mut copy = *self;
        copy.refill(now);
        copy.tokens
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.rate).min(self.capacity);
            self.last = now;
        }
    }

    /// Consume `amount` tokens at `now`. Returns false (and consumes nothing)
    /// when the bucket does not hold enough tokens.
    pub fn try_consume_at(&mut self, amount: f64, now: Instant) -> bool {
        if !amount.is_finite() || amount < 0.0 {
            return false;
        }
        self.refill(now);
        if self.tokens + 1e-9 >= amount {
            self.tokens = (self.tokens - amount).max(0.0);
            true
        } else {
            false
        }
    }
}

/// Per-IP authentication failure tracker with temporary bans.
#[derive(Debug, Clone)]
struct AuthEntry {
    failures: u32,
    window_start: Instant,
    banned_until: Option<Instant>,
}

#[derive(Debug)]
pub struct AuthLimiter {
    entries: HashMap<IpAddr, AuthEntry>,
    max_failures: u32,
    window: Duration,
    ban: Duration,
}

impl AuthLimiter {
    pub fn new(max_failures: u32, window: Duration, ban: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_failures: max_failures.max(1),
            window: window.max(Duration::from_millis(1)),
            ban: ban.max(Duration::from_millis(1)),
        }
    }

    /// True while the IP is banned at `now`. Expired bans are dropped.
    pub fn is_banned(&mut self, ip: &IpAddr, now: Instant) -> bool {
        match self.entries.get(ip) {
            Some(e) => match e.banned_until {
                Some(until) if now < until => true,
                Some(_) => {
                    self.entries.remove(ip);
                    false
                }
                None => false,
            },
            None => false,
        }
    }

    /// Record a failed authentication. Returns true if the IP is now banned
    /// (either it already was, or this failure triggered the ban).
    pub fn record_failure(&mut self, ip: IpAddr, now: Instant) -> bool {
        let max = self.max_failures;
        let window = self.window;
        let ban = self.ban;
        let entry = self.entries.entry(ip).or_insert(AuthEntry {
            failures: 0,
            window_start: now,
            banned_until: None,
        });
        if let Some(until) = entry.banned_until {
            if now < until {
                return true;
            }
            // Ban expired: start a fresh window.
            entry.failures = 0;
            entry.window_start = now;
            entry.banned_until = None;
        }
        if now.saturating_duration_since(entry.window_start) >= window {
            entry.failures = 0;
            entry.window_start = now;
        }
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= max {
            entry.banned_until = Some(now + ban);
            true
        } else {
            false
        }
    }

    /// Clear an IP's failure history after a successful authentication.
    pub fn record_success(&mut self, ip: &IpAddr) {
        self.entries.remove(ip);
    }

    /// Drop expired bans and stale windows so the map cannot grow unbounded.
    pub fn cleanup(&mut self, now: Instant) {
        let window = self.window;
        self.entries.retain(|_, e| match e.banned_until {
            Some(until) => now < until,
            None => now.saturating_duration_since(e.window_start) < window,
        });
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn token_bucket_burst_refill_and_denial() {
        let mut b = TokenBucket::new(2.0, 5.0);
        let t0 = Instant::now();
        // Burst of 5 is available immediately.
        for _ in 0..5 {
            assert!(b.try_consume_at(1.0, t0));
        }
        assert!(!b.try_consume_at(1.0, t0));
        // 500 ms at 2/s refills exactly one token.
        let t1 = t0 + Duration::from_millis(500);
        assert!(b.try_consume_at(1.0, t1));
        assert!(!b.try_consume_at(1.0, t1));
        // Long idle never exceeds the burst capacity.
        let t2 = t1 + Duration::from_secs(3600);
        assert_eq!(b.available_at(t2), 5.0);
        for _ in 0..5 {
            assert!(b.try_consume_at(1.0, t2));
        }
        assert!(!b.try_consume_at(1.0, t2));
    }

    #[test]
    fn token_bucket_large_consume() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(1000.0, 10_000.0);
        // An amount larger than the burst can never succeed.
        assert!(!b.try_consume_at(10_001.0, t0));
        assert_eq!(b.available_at(t0), 10_000.0);
        assert!(b.try_consume_at(10_000.0, t0));
        assert_eq!(b.available_at(t0), 0.0);
        // Refill is partial and fractional.
        let t1 = t0 + Duration::from_millis(5);
        let avail = b.available_at(t1);
        // Instant has nanosecond precision; allow for floating-point rounding.
        assert!((avail - 5.0).abs() < 1e-3, "avail={avail}");
        assert!(b.try_consume_at(avail, t1));
        assert!(b.available_at(t1) < 1e-6);
        assert!(!b.try_consume_at(0.001, t1));
        // Invalid amounts never succeed and never mutate.
        assert!(!b.try_consume_at(-1.0, t1));
        assert!(!b.try_consume_at(f64::NAN, t1));
    }

    #[test]
    fn zero_rate_bucket_only_gives_burst() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(0.0, 2.0);
        assert!(b.try_consume_at(1.0, t0));
        assert!(b.try_consume_at(1.0, t0));
        assert!(!b.try_consume_at(1.0, t0 + Duration::from_secs(1000)));
    }

    #[test]
    fn auth_limiter_bans_and_expires() {
        let t0 = Instant::now();
        let ip: IpAddr = Ipv4Addr::new(203, 0, 113, 7).into();
        let mut lim = AuthLimiter::new(3, Duration::from_secs(60), Duration::from_secs(120));
        assert!(!lim.is_banned(&ip, t0));
        assert!(!lim.record_failure(ip, t0));
        assert!(!lim.record_failure(ip, t0 + Duration::from_secs(1)));
        assert!(!lim.is_banned(&ip, t0 + Duration::from_secs(2)));
        // Third failure hits the threshold and bans immediately.
        assert!(lim.record_failure(ip, t0 + Duration::from_secs(2)));
        assert!(lim.is_banned(&ip, t0 + Duration::from_secs(2)));
        // Banned at t0+2 for 120s, so still banned at t0+121.
        assert!(lim.is_banned(&ip, t0 + Duration::from_secs(121)));
        // Failing while banned keeps the ban (no new ban window is started).
        assert!(lim.record_failure(ip, t0 + Duration::from_secs(100)));
        assert!(lim.is_banned(&ip, t0 + Duration::from_secs(121)));
        // After the ban expires (t0+122) the IP is allowed again.
        assert!(!lim.is_banned(&ip, t0 + Duration::from_secs(123)));
        assert_eq!(lim.len(), 0);
        assert!(!lim.record_failure(ip, t0 + Duration::from_secs(123)));
        assert_eq!(lim.len(), 1);
    }

    #[test]
    fn auth_limiter_window_resets_and_success_clears() {
        let t0 = Instant::now();
        let ip: IpAddr = Ipv4Addr::new(198, 51, 100, 9).into();
        let mut lim = AuthLimiter::new(2, Duration::from_secs(30), Duration::from_secs(60));
        assert!(!lim.record_failure(ip, t0));
        // Outside the window the old failure no longer counts.
        assert!(!lim.record_failure(ip, t0 + Duration::from_secs(31)));
        assert!(!lim.is_banned(&ip, t0 + Duration::from_secs(31)));
        lim.record_success(&ip);
        assert_eq!(lim.len(), 0);
        assert!(!lim.record_failure(ip, t0 + Duration::from_secs(32)));
        // Second failure within the window reaches the threshold -> banned.
        assert!(lim.record_failure(ip, t0 + Duration::from_secs(33)));
        assert!(lim.is_banned(&ip, t0 + Duration::from_secs(33)));
        lim.cleanup(t0 + Duration::from_secs(200));
        assert_eq!(lim.len(), 0);
    }

    #[test]
    fn auth_limiter_is_per_ip() {
        let t0 = Instant::now();
        let a: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
        let b: IpAddr = Ipv4Addr::new(10, 0, 0, 2).into();
        let mut lim = AuthLimiter::new(2, Duration::from_secs(10), Duration::from_secs(10));
        assert!(!lim.record_failure(a, t0));
        assert!(!lim.is_banned(&a, t0));
        assert!(lim.record_failure(a, t0));
        assert!(lim.is_banned(&a, t0));
        // Another IP is unaffected.
        assert!(!lim.is_banned(&b, t0));
        assert!(!lim.record_failure(b, t0));
        assert!(!lim.is_banned(&b, t0));
    }
}
