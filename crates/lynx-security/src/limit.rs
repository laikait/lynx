//! Counting how often things happen, following LPHP's fixed windows.
//!
//! A window starts with the first attempt and is not extended by later ones, so
//! up to twice the limit can pass across the boundary between two windows.
//!
//! Counts are kept in this process unless the limiter is given shared counters
//! (`cache.rate_limits = "shared"`): then they start again when it restarts,
//! and each instance of an application counts on its own. With shared counters
//! every instance counts in the same place; a counter that cannot be reached is
//! an error, and not a pass.
//!
//! The number of counters is fixed, so a flood of new keys makes some be
//! forgotten: the least used first (see `make_room`).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use std::sync::Arc;

use lynx_core::{Counters, Error, Result};
use lynx_routing::Limit;
use sha2::{Digest, Sha256};

// The most keys held. Each costs under 100 bytes.
const CAPACITY: usize = 100_000;

// Keys are hashed: some are made of what a client typed, which may be long or private.
type Key = [u8; 32];

struct Counter {
    count: u32,
    /// The limit last counted against.
    limit: u32,
    until: Instant,
}

impl Counter {
    // How much of the limit is used, in millionths.
    fn used(&self) -> u64 {
        let limit = u64::from(self.limit.max(1));
        u64::from(self.count).min(limit) * 1_000_000 / limit
    }
}

/// Which of the limits given to `take` was already used up.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused {
    pub index: usize,
    /// Seconds until its window ends.
    pub retry_after: u64,
}

/// The rate limiter. What a key stands for is the caller's decision: an address,
/// an account, both. Name it narrowly, as in `export:<address>`.
pub struct RateLimiter {
    counters: Mutex<HashMap<Key, Counter>>,
    capacity: usize,
    shared: Option<Arc<dyn Counters>>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::with_capacity(CAPACITY)
    }
}

fn hashed(key: &str) -> Key {
    Sha256::digest(key.as_bytes()).into()
}

// Rounded up: a client told to wait 0 seconds would come back too soon.
fn seconds(left: Duration) -> u64 {
    left.as_secs() + u64::from(left.subsec_nanos() > 0)
}

/// How a client address is named in a key. An IPv6 client usually has a whole
/// /64 to pick addresses from, so that is what is counted. Clients without an
/// address share one name, which limits them more, not less.
pub fn client_key(address: Option<IpAddr>) -> String {
    match address.map(|a| a.to_canonical()) {
        Some(IpAddr::V4(v4)) => v4.to_string(),
        Some(IpAddr::V6(v6)) => {
            let [a, b, c, d, ..] = v6.segments();
            format!("{a:x}:{b:x}:{c:x}:{d:x}::/64")
        }
        None => "unknown".to_owned(),
    }
}

impl RateLimiter {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            counters: Mutex::default(),
            capacity,
            shared: None,
        }
    }

    /// Counts in `counters`, which every instance of the application shares.
    pub fn shared(counters: Arc<dyn Counters>) -> Self {
        Self {
            shared: Some(counters),
            ..Self::default()
        }
    }

    /// Whether counting waits for a store: see [`RateLimiter::attempt_local`].
    pub fn is_shared(&self) -> bool {
        self.shared.is_some()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Key, Counter>> {
        self.counters.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Counts one attempt: how many are left, or `Error::Throttled` past the limit.
    pub async fn attempt(&self, key: &str, limit: Limit) -> Result<u32> {
        match &self.shared {
            None => self.attempt_local(key, limit),
            Some(_) => match self.take_shared(&[(key, limit)]).await? {
                Ok(remaining) => Ok(remaining),
                Err(refused) => Err(Error::Throttled {
                    retry_after: refused.retry_after,
                    limit: Some(limit.attempts),
                }),
            },
        }
    }

    /// [`RateLimiter::attempt`] without waiting, for where nothing may wait.
    /// It counts in this process only, and so is no use where [`RateLimiter::is_shared`].
    pub fn attempt_local(&self, key: &str, limit: Limit) -> Result<u32> {
        match self.take_at(Instant::now(), &[(key, limit)]) {
            Ok(remaining) => Ok(remaining),
            Err(refused) => Err(Error::Throttled {
                retry_after: refused.retry_after,
                limit: Some(limit.attempts),
            }),
        }
    }

    /// Counts one attempt against every key, or against none if any of them has
    /// no room left. The inner result is the refusal; the outer an error.
    pub async fn take(&self, limits: &[(&str, Limit)]) -> Result<Result<(), Refused>> {
        match &self.shared {
            None => Ok(self.take_at(Instant::now(), limits).map(drop)),
            Some(_) => Ok(self.take_shared(limits).await?.map(drop)),
        }
    }

    // One hit on each key; if one is past its limit, all of them are taken back.
    async fn take_shared(&self, limits: &[(&str, Limit)]) -> Result<Result<u32, Refused>> {
        let Some(counters) = &self.shared else {
            return Ok(self.take_at(Instant::now(), limits));
        };
        let mut taken = Vec::new();
        let mut remaining = u32::MAX;
        for (index, (key, limit)) in limits.iter().enumerate() {
            let hit = match counters.hit(key, limit.window.as_secs().max(1)).await {
                Ok(hit) => hit,
                Err(error) => {
                    undo(counters, &taken).await;
                    return Err(error);
                }
            };
            taken.push(*key);
            if hit.count > u64::from(limit.attempts) {
                undo(counters, &taken).await;
                return Ok(Err(Refused {
                    index,
                    retry_after: hit.retry_after,
                }));
            }
            let left = u64::from(limit.attempts) - hit.count;
            remaining = remaining.min(u32::try_from(left).unwrap_or(u32::MAX));
        }
        Ok(Ok(remaining))
    }

    /// Takes back one attempt, for a caller that counts only what then fails.
    pub async fn give_back(&self, key: &str) -> Result<()> {
        match &self.shared {
            Some(counters) => counters.release(key).await,
            None => {
                self.give_back_local(key);
                Ok(())
            }
        }
    }

    fn give_back_local(&self, key: &str) {
        let key = hashed(key);
        let mut counters = self.lock();
        if let Some(counter) = counters.get_mut(&key) {
            counter.count -= 1;
            if counter.count == 0 {
                counters.remove(&key);
            }
        }
    }

    /// [`RateLimiter::clear`] for this process's counts, without waiting.
    pub fn clear_local(&self, key: &str) {
        self.lock().remove(&hashed(key));
    }

    /// Forgets a key.
    pub async fn clear(&self, key: &str) -> Result<()> {
        match &self.shared {
            Some(counters) => counters.forget(key).await,
            None => {
                self.lock().remove(&hashed(key));
                Ok(())
            }
        }
    }

    // The least number of attempts any of the keys has left afterwards.
    fn take_at(&self, now: Instant, limits: &[(&str, Limit)]) -> Result<u32, Refused> {
        let keys: Vec<Key> = limits.iter().map(|(key, _)| hashed(key)).collect();
        let mut counters = self.lock();
        for (index, (key, (_, limit))) in keys.iter().zip(limits).enumerate() {
            if let Some(counter) = counters.get(key)
                && counter.until > now
                && counter.count >= limit.attempts
            {
                return Err(Refused {
                    index,
                    retry_after: seconds(counter.until - now),
                });
            }
        }
        let mut remaining = u32::MAX;
        for (key, (_, limit)) in keys.into_iter().zip(limits) {
            if counters.len() >= self.capacity && !counters.contains_key(&key) {
                make_room(&mut counters, now, self.capacity);
            }
            let counter = counters.entry(key).or_insert(Counter {
                count: 0,
                limit: limit.attempts,
                until: now + limit.window,
            });
            if counter.until <= now {
                counter.count = 0;
                counter.until = now + limit.window;
            }
            counter.count += 1;
            counter.limit = limit.attempts;
            remaining = remaining.min(limit.attempts.saturating_sub(counter.count));
        }
        Ok(remaining)
    }
}

// What was counted for keys that then turned out to be refused.
async fn undo(counters: &Arc<dyn Counters>, keys: &[&str]) {
    for key in keys {
        // Counted too much for a while, which ends with its window: not worth a second error.
        let _ = counters.release(key).await;
    }
}

// Drops what has expired and, if that is not enough, a tenth of the rest, so that
// a flood of new keys cannot grow the map without end. Those that have used least
// of their limit go first, then those closest to expiring: otherwise a flood
// would wipe out the counters that are holding somebody back.
fn make_room(counters: &mut HashMap<Key, Counter>, now: Instant, capacity: usize) {
    counters.retain(|_, counter| counter.until > now);
    let keep = capacity - (capacity / 10).max(1);
    if counters.len() <= keep {
        return;
    }
    let mut ranked: Vec<(u64, Instant, Key)> = counters.iter().map(|(k, c)| (c.used(), c.until, *k)).collect();
    let excess = ranked.len() - keep;
    ranked.select_nth_unstable(excess - 1);
    for (_, _, key) in &ranked[..excess] {
        counters.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(attempts: u32) -> Limit {
        Limit {
            attempts,
            window: Duration::from_secs(60),
        }
    }

    #[test]
    fn a_window_starts_with_the_first_attempt_and_is_not_extended() {
        let limiter = RateLimiter::default();
        let start = Instant::now();
        let at = |s| limiter.take_at(start + Duration::from_secs(s), &[("k", limit(2))]);

        assert_eq!(at(0), Ok(1));
        assert_eq!(at(30), Ok(0));
        assert_eq!(at(40).unwrap_err().retry_after, 20);
        assert_eq!(at(59).unwrap_err().retry_after, 1);
        assert_eq!(at(60), Ok(1));
    }

    #[test]
    fn a_refusal_counts_against_none_of_the_keys() {
        let limiter = RateLimiter::default();
        let both = [("wide", limit(3)), ("narrow", limit(1))];

        assert!(limiter.take_at(Instant::now(), &both).is_ok());
        assert_eq!(limiter.take_at(Instant::now(), &both).unwrap_err().index, 1);
        assert_eq!(limiter.attempt_local("wide", limit(3)).unwrap(), 1);
    }

    #[test]
    fn what_is_given_back_or_cleared_is_not_counted() {
        let limiter = RateLimiter::default();

        for _ in 0..5 {
            limiter.attempt_local("k", limit(1)).unwrap();
            limiter.give_back_local("k");
        }
        limiter.attempt_local("k", limit(1)).unwrap();
        assert!(limiter.attempt_local("k", limit(1)).is_err());
        limiter.lock().clear();
        assert!(limiter.attempt_local("k", limit(1)).is_ok());
    }

    #[test]
    fn the_number_of_keys_is_bounded() {
        let limiter = RateLimiter::with_capacity(20);

        for n in 0..100 {
            limiter.attempt_local(&n.to_string(), limit(1)).unwrap();
        }

        assert!(limiter.lock().len() <= 20);
        assert!(limiter.attempt_local("99", limit(1)).is_err(), "the newest is kept");
    }

    #[test]
    fn a_flood_forgets_the_least_used_counters_first() {
        let limiter = RateLimiter::with_capacity(20);
        let start = Instant::now();
        let take = |key: &str, attempts, window| {
            let limit = Limit {
                attempts,
                window: Duration::from_secs(window),
            };
            limiter.take_at(start, &[(key, limit)])
        };
        // Both expire long before anything in the flood does.
        take("blocking", 1, 10).unwrap();
        for _ in 0..3 {
            take("close", 4, 10).unwrap();
        }
        for n in 0..500 {
            take(&format!("flood{n}"), 2, 3600).unwrap();
        }

        assert!(take("blocking", 1, 10).is_err());
        assert_eq!(take("close", 4, 10), Ok(0), "three attempts are still counted");
        assert!(limiter.lock().len() <= 20);
    }

    #[test]
    fn an_ipv6_client_is_its_network() {
        let key = |a: &str| client_key(Some(a.parse().unwrap()));

        assert_eq!(key("2001:db8:1:2:3::4"), key("2001:db8:1:2:ffff::1"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_eq!(key("::ffff:203.0.113.9"), "203.0.113.9");
        assert_eq!(client_key(None), "unknown");
    }
}
