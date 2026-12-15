//! Per-client token buckets for the public `/query` endpoint: one for
//! requests, one for queries the SQL filter refuses.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::ip_in_cidr;

/// Bounds memory when many distinct clients appear (a botnet, or one host
/// rotating source addresses).
const MAX_TRACKED_CLIENTS: usize = 100_000;

pub struct RateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    exempt: Vec<(IpAddr, u8)>,
    max_tracked: usize,
    state: Mutex<State>,
}

struct State {
    buckets: HashMap<IpAddr, Bucket>,
    /// When the table is full, sweep at most once per refill interval so an
    /// untracked request is not an O(n) scan under the lock.
    next_sweep: Option<Instant>,
    sweeps: usize,
}

struct Bucket {
    tokens: f64,
    updated: Instant,
}

impl RateLimiter {
    /// `burst` 0 means the same as `per_minute`. `per_minute` must be non-zero.
    pub fn new(per_minute: u32, burst: u32, exempt: Vec<(IpAddr, u8)>) -> Self {
        Self::with_max_tracked(per_minute, burst, exempt, MAX_TRACKED_CLIENTS)
    }

    /// An allowance refilled per hour, for events that should stay rare.
    /// `burst` 0 means the same as `per_hour`. `per_hour` must be non-zero.
    pub fn per_hour(per_hour: u32, burst: u32, exempt: Vec<(IpAddr, u8)>) -> Self {
        Self::build(per_hour, 3600.0, burst, exempt, MAX_TRACKED_CLIENTS)
    }

    fn with_max_tracked(
        per_minute: u32,
        burst: u32,
        exempt: Vec<(IpAddr, u8)>,
        max_tracked: usize,
    ) -> Self {
        Self::build(per_minute, 60.0, burst, exempt, max_tracked)
    }

    fn build(
        rate: u32,
        period_secs: f64,
        burst: u32,
        exempt: Vec<(IpAddr, u8)>,
        max_tracked: usize,
    ) -> Self {
        let burst = if burst == 0 { rate } else { burst };
        Self {
            capacity: f64::from(burst),
            refill_per_sec: f64::from(rate) / period_secs,
            exempt,
            max_tracked,
            state: Mutex::new(State {
                buckets: HashMap::new(),
                next_sweep: None,
                sweeps: 0,
            }),
        }
    }

    #[cfg(test)]
    fn sweeps(&self) -> usize {
        self.state.lock().unwrap().sweeps
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.state.lock().unwrap().buckets.len()
    }

    /// `Ok` when the client may proceed; `Err(retry_after)` when it is over
    /// its rate.
    pub fn check(&self, client: IpAddr, now: Instant) -> Result<(), Duration> {
        self.with_bucket(client, now, |bucket| {
            if bucket.tokens >= 1.0 {
                bucket.tokens -= 1.0;
                Ok(())
            } else {
                Err(self.wait_for_one(bucket.tokens))
            }
        })
        .unwrap_or(Ok(()))
    }

    /// Whether the client has allowance left, without spending any:
    /// `Err(retry_after)` when it has none. For an allowance that is paid with
    /// [`charge`](Self::charge) once the outcome of a request is known.
    pub fn peek(&self, client: IpAddr, now: Instant) -> Result<(), Duration> {
        // An exempt client is never charged, so it has no bucket either.
        let key = bucket_key(unmap_ipv4(client));
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(bucket) = state.buckets.get(&key) else {
            return Ok(());
        };
        let tokens = self.tokens_at(bucket, now);
        if tokens >= 1.0 {
            Ok(())
        } else {
            Err(self.wait_for_one(tokens))
        }
    }

    /// Spend one unit of the client's allowance, even when none is left.
    /// Requests that were already running when it ran out still pay, and the
    /// debt delays the next `peek` that passes, so sending in parallel buys
    /// nothing.
    pub fn charge(&self, client: IpAddr, now: Instant) {
        self.with_bucket(client, now, |bucket| bucket.tokens -= 1.0);
    }

    /// Runs `f` on the client's bucket, refilled up to `now`. `None` for an
    /// exempt client, and when the table is full of clients mid-burst.
    fn with_bucket<R>(
        &self,
        client: IpAddr,
        now: Instant,
        f: impl FnOnce(&mut Bucket) -> R,
    ) -> Option<R> {
        let client = unmap_ipv4(client);
        if self
            .exempt
            .iter()
            .any(|(net, prefix)| ip_in_cidr(&client, net, *prefix))
        {
            return None;
        }
        let key = bucket_key(client);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let State {
            buckets,
            next_sweep,
            sweeps,
        } = &mut *state;
        if !buckets.contains_key(&key) && buckets.len() >= self.max_tracked {
            if next_sweep.is_none_or(|at| now >= at) {
                // A bucket that has refilled completely carries no state. One
                // in debt (see `charge`) takes longer than a full refill.
                buckets.retain(|_, b| self.tokens_at(b, now) < self.capacity);
                *next_sweep =
                    Some(now + Duration::from_secs_f64(self.capacity / self.refill_per_sec));
                *sweeps += 1;
            }
            if buckets.len() >= self.max_tracked {
                // Too many clients mid-burst to track one more; a per-client
                // limit cannot stop a distributed flood anyway, so let it pass.
                return None;
            }
        }
        let bucket = buckets.entry(key).or_insert(Bucket {
            tokens: self.capacity,
            updated: now,
        });
        bucket.tokens = self.tokens_at(bucket, now);
        bucket.updated = now;
        Some(f(bucket))
    }

    fn tokens_at(&self, bucket: &Bucket, now: Instant) -> f64 {
        let elapsed = now.saturating_duration_since(bucket.updated).as_secs_f64();
        (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity)
    }

    fn wait_for_one(&self, tokens: f64) -> Duration {
        Duration::from_secs_f64((1.0 - tokens) / self.refill_per_sec)
    }
}

fn unmap_ipv4(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// IPv6 clients are keyed by their /64: one subscriber usually owns a whole
/// /64 and could otherwise take a fresh bucket per address.
fn bucket_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !((1u128 << 64) - 1))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn allows_the_burst_then_rejects_with_a_retry_hint() {
        let rl = RateLimiter::new(60, 3, vec![]);
        let t = Instant::now();
        for _ in 0..3 {
            assert!(rl.check(ip("203.0.113.7"), t).is_ok());
        }
        let retry = rl.check(ip("203.0.113.7"), t).unwrap_err();
        assert!(
            retry > Duration::from_millis(900) && retry <= Duration::from_secs(1),
            "{retry:?}"
        );
    }

    #[test]
    fn refills_at_the_per_minute_rate() {
        let rl = RateLimiter::new(60, 1, vec![]);
        let t = Instant::now();
        assert!(rl.check(ip("203.0.113.7"), t).is_ok());
        assert!(
            rl.check(ip("203.0.113.7"), t + Duration::from_millis(500))
                .is_err()
        );
        assert!(
            rl.check(ip("203.0.113.7"), t + Duration::from_millis(1100))
                .is_ok()
        );
    }

    #[test]
    fn refill_never_exceeds_the_burst() {
        let rl = RateLimiter::new(60, 2, vec![]);
        let t = Instant::now();
        let later = t + Duration::from_secs(3600);
        assert!(rl.check(ip("203.0.113.7"), later).is_ok());
        assert!(rl.check(ip("203.0.113.7"), later).is_ok());
        assert!(rl.check(ip("203.0.113.7"), later).is_err());
    }

    #[test]
    fn burst_zero_means_per_minute() {
        let rl = RateLimiter::new(5, 0, vec![]);
        let t = Instant::now();
        for _ in 0..5 {
            assert!(rl.check(ip("203.0.113.7"), t).is_ok());
        }
        assert!(rl.check(ip("203.0.113.7"), t).is_err());
    }

    #[test]
    fn clients_do_not_share_buckets() {
        let rl = RateLimiter::new(60, 1, vec![]);
        let t = Instant::now();
        assert!(rl.check(ip("203.0.113.7"), t).is_ok());
        assert!(rl.check(ip("203.0.113.7"), t).is_err());
        assert!(rl.check(ip("198.51.100.9"), t).is_ok());
    }

    #[test]
    fn exempt_cidr_is_never_limited() {
        let rl = RateLimiter::new(60, 1, vec![(ip("159.195.144.236"), 32)]);
        let t = Instant::now();
        for _ in 0..100 {
            assert!(rl.check(ip("159.195.144.236"), t).is_ok());
        }
    }

    #[test]
    fn ipv6_addresses_in_one_slash_64_share_a_bucket() {
        let rl = RateLimiter::new(60, 1, vec![]);
        let t = Instant::now();
        assert!(rl.check(ip("2001:db8:1:2::1"), t).is_ok());
        assert!(rl.check(ip("2001:db8:1:2:ffff::9"), t).is_err());
        assert!(rl.check(ip("2001:db8:1:3::1"), t).is_ok());
    }

    #[test]
    fn ipv4_mapped_ipv6_shares_the_ipv4_bucket() {
        let rl = RateLimiter::new(60, 1, vec![]);
        let t = Instant::now();
        assert!(rl.check(ip("203.0.113.7"), t).is_ok());
        assert!(rl.check(ip("::ffff:203.0.113.7"), t).is_err());
    }

    #[test]
    fn exempt_matches_the_ipv4_mapped_form() {
        let rl = RateLimiter::new(60, 1, vec![(ip("159.195.144.236"), 32)]);
        let t = Instant::now();
        for _ in 0..10 {
            assert!(rl.check(ip("::ffff:159.195.144.236"), t).is_ok());
        }
    }

    #[test]
    fn full_table_is_swept_at_most_once_per_refill_interval() {
        // Review of #45: sweeping on every untracked request made each one an
        // O(n) scan under the lock once the table was full.
        let rl = RateLimiter::with_max_tracked(60, 1, vec![], 2);
        let t = Instant::now();
        assert!(rl.check(ip("203.0.113.1"), t).is_ok());
        assert!(rl.check(ip("203.0.113.2"), t).is_ok());
        for i in 3..50 {
            let at = t + Duration::from_millis(10 * i);
            assert!(rl.check(ip(&format!("203.0.113.{i}")), at).is_ok());
        }
        assert_eq!(rl.sweeps(), 1);
        // One refill interval (1 s for burst 1 at 60/min) later: sweep again.
        assert!(
            rl.check(ip("203.0.113.99"), t + Duration::from_millis(1600))
                .is_ok()
        );
        assert_eq!(rl.sweeps(), 2);
    }

    #[test]
    fn memory_stays_bounded_and_idle_buckets_are_dropped() {
        let rl = RateLimiter::with_max_tracked(60, 1, vec![], 3);
        let t = Instant::now();
        for i in 1..=3 {
            assert!(rl.check(ip(&format!("203.0.113.{i}")), t).is_ok());
        }
        // Full and all mid-burst: a 4th client passes untracked.
        assert!(rl.check(ip("203.0.113.4"), t).is_ok());
        assert_eq!(rl.tracked(), 3);
        // Once the old buckets have refilled they are dropped to make room.
        let later = t + Duration::from_secs(2);
        assert!(rl.check(ip("203.0.113.5"), later).is_ok());
        assert_eq!(rl.tracked(), 1);
        assert!(rl.check(ip("203.0.113.5"), later).is_err());
    }

    // The allowance for queries the SQL filter refuses: `peek` asks, `charge` pays.

    #[test]
    fn peek_spends_nothing_and_tracks_no_one() {
        let rl = RateLimiter::per_hour(60, 2, vec![]);
        let t = Instant::now();
        for _ in 0..100 {
            assert!(rl.peek(ip("203.0.113.7"), t).is_ok());
        }
        assert_eq!(rl.tracked(), 0);
    }

    #[test]
    fn charges_use_up_the_burst_then_peek_refuses_with_a_retry_hint() {
        let rl = RateLimiter::per_hour(60, 3, vec![]);
        let t = Instant::now();
        for _ in 0..3 {
            assert!(rl.peek(ip("203.0.113.7"), t).is_ok());
            rl.charge(ip("203.0.113.7"), t);
        }
        let retry = rl.peek(ip("203.0.113.7"), t).unwrap_err();
        assert!(
            retry > Duration::from_secs(59) && retry <= Duration::from_secs(60),
            "{retry:?}"
        );
        assert!(rl.peek(ip("198.51.100.9"), t).is_ok());
    }

    #[test]
    fn allowance_refills_at_the_hourly_rate() {
        let rl = RateLimiter::per_hour(60, 1, vec![]);
        let t = Instant::now();
        rl.charge(ip("203.0.113.7"), t);
        assert!(rl.peek(ip("203.0.113.7"), t + Duration::from_secs(30)).is_err());
        assert!(rl.peek(ip("203.0.113.7"), t + Duration::from_secs(61)).is_ok());
    }

    #[test]
    fn hourly_burst_zero_means_per_hour() {
        let rl = RateLimiter::per_hour(4, 0, vec![]);
        let t = Instant::now();
        for _ in 0..3 {
            rl.charge(ip("203.0.113.7"), t);
        }
        assert!(rl.peek(ip("203.0.113.7"), t).is_ok());
        rl.charge(ip("203.0.113.7"), t);
        assert!(rl.peek(ip("203.0.113.7"), t).is_err());
    }

    #[test]
    fn charges_past_zero_are_owed() {
        // Requests already running when the allowance ran out still pay, so a
        // parallel burst buys no extra refusals.
        let rl = RateLimiter::per_hour(60, 2, vec![]);
        let t = Instant::now();
        for _ in 0..5 {
            rl.charge(ip("203.0.113.7"), t);
        }
        let retry = rl.peek(ip("203.0.113.7"), t).unwrap_err();
        assert!(
            retry > Duration::from_secs(239) && retry <= Duration::from_secs(240),
            "{retry:?}"
        );
        assert!(rl.peek(ip("203.0.113.7"), t + Duration::from_secs(210)).is_err());
        assert!(rl.peek(ip("203.0.113.7"), t + Duration::from_secs(241)).is_ok());
    }

    #[test]
    fn exempt_clients_are_never_charged() {
        let rl = RateLimiter::per_hour(60, 1, vec![(ip("159.195.144.236"), 32)]);
        let t = Instant::now();
        for _ in 0..10 {
            rl.charge(ip("::ffff:159.195.144.236"), t);
        }
        assert!(rl.peek(ip("159.195.144.236"), t).is_ok());
        assert_eq!(rl.tracked(), 0);
    }

    #[test]
    fn charges_follow_the_ipv6_slash_64() {
        let rl = RateLimiter::per_hour(60, 1, vec![]);
        let t = Instant::now();
        rl.charge(ip("2001:db8:1:2::1"), t);
        assert!(rl.peek(ip("2001:db8:1:2:ffff::9"), t).is_err());
        assert!(rl.peek(ip("2001:db8:1:3::1"), t).is_ok());
    }

    #[test]
    fn a_client_still_in_debt_survives_the_sweep() {
        // Burst 1 at 60/min refills in 1 s, but five charges take 5 s to repay.
        let rl = RateLimiter::with_max_tracked(60, 1, vec![], 2);
        let t = Instant::now();
        for _ in 0..5 {
            rl.charge(ip("203.0.113.1"), t);
        }
        rl.charge(ip("203.0.113.2"), t);
        // Table full: the next new client sweeps it. .2 has refilled, .1 has not.
        let later = t + Duration::from_secs(2);
        rl.charge(ip("203.0.113.3"), later);
        assert_eq!(rl.sweeps(), 1);
        assert_eq!(rl.tracked(), 2);
        assert!(rl.peek(ip("203.0.113.1"), later).is_err());
        assert!(rl.peek(ip("203.0.113.1"), t + Duration::from_secs(6)).is_ok());
    }
}
