use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lynx_core::{BoxFuture, Hit, Result};

use crate::store::Store;

struct Entry {
    value: String,
    until: Option<Instant>,
}

impl Entry {
    fn live(&self, now: Instant) -> bool {
        self.until.is_none_or(|until| until > now)
    }
}

/// Kept in this process: gone when it stops, and not seen by other instances.
/// Holds a fixed number of entries, and when full forgets what has expired and
/// then what is closest to expiring.
pub struct MemoryStore {
    entries: Mutex<HashMap<String, Entry>>,
    capacity: usize,
}

impl MemoryStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::default(),
            capacity: capacity.max(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn insert(&self, entries: &mut HashMap<String, Entry>, key: &str, entry: Entry, now: Instant) {
        if entries.len() >= self.capacity && !entries.contains_key(key) {
            entries.retain(|_, entry| entry.live(now));
            if entries.len() >= self.capacity {
                // Those with no end are kept longest.
                let soonest = entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.until.unwrap_or(now + Duration::from_secs(u32::MAX.into())))
                    .map(|(key, _)| key.clone());
                if let Some(key) = soonest {
                    entries.remove(&key);
                }
            }
        }
        entries.insert(key.to_owned(), entry);
    }

    fn until(ttl: Option<u64>, now: Instant) -> Option<Instant> {
        ttl.map(|seconds| now + Duration::from_secs(seconds))
    }
}

impl Store for MemoryStore {
    fn describe(&self) -> String {
        format!("memory (up to {} entries, this process only)", self.capacity)
    }

    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let now = Instant::now();
            let mut entries = self.lock();
            match entries.get(key) {
                Some(entry) if entry.live(now) => Ok(Some(entry.value.clone())),
                Some(_) => {
                    entries.remove(key);
                    Ok(None)
                }
                None => Ok(None),
            }
        })
    }

    fn put<'a>(&'a self, key: &'a str, value: &'a str, ttl: Option<u64>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let now = Instant::now();
            let entry = Entry {
                value: value.to_owned(),
                until: Self::until(ttl, now),
            };
            self.insert(&mut self.lock(), key, entry, now);
            Ok(())
        })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let now = Instant::now();
            Ok(self.lock().remove(key).is_some_and(|entry| entry.live(now)))
        })
    }

    fn flush<'a>(&'a self, namespace: Option<&'a str>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut entries = self.lock();
            match namespace {
                None => entries.clear(),
                Some(namespace) => entries.retain(|key, _| key.split_once(':').is_none_or(|(n, _)| n != namespace)),
            }
            Ok(())
        })
    }

    fn add<'a>(&'a self, key: &'a str, value: &'a str, ttl: Option<u64>) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let now = Instant::now();
            let mut entries = self.lock();
            if entries.get(key).is_some_and(|entry| entry.live(now)) {
                return Ok(false);
            }
            let entry = Entry {
                value: value.to_owned(),
                until: Self::until(ttl, now),
            };
            self.insert(&mut entries, key, entry, now);
            Ok(true)
        })
    }

    fn forget_if<'a>(&'a self, key: &'a str, value: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let now = Instant::now();
            let mut entries = self.lock();
            if entries
                .get(key)
                .is_some_and(|entry| entry.live(now) && entry.value == value)
            {
                entries.remove(key);
                return Ok(true);
            }
            Ok(false)
        })
    }

    fn hit<'a>(&'a self, key: &'a str, window: u64) -> BoxFuture<'a, Result<Hit>> {
        Box::pin(async move {
            let now = Instant::now();
            let mut entries = self.lock();
            let (count, until) = match entries.get(key).filter(|entry| entry.live(now)) {
                Some(entry) => (entry.value.parse::<u64>().unwrap_or(0) + 1, entry.until.unwrap_or(now)),
                None => (1, now + Duration::from_secs(window)),
            };
            let entry = Entry {
                value: count.to_string(),
                until: Some(until),
            };
            self.insert(&mut entries, key, entry, now);
            let left = until.saturating_duration_since(now);
            Ok(Hit {
                count,
                retry_after: (left.as_secs() + u64::from(left.subsec_nanos() > 0)).max(1),
            })
        })
    }

    fn release<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let now = Instant::now();
            let mut entries = self.lock();
            if let Some(entry) = entries.get_mut(key).filter(|entry| entry.live(now)) {
                match entry.value.parse::<u64>().unwrap_or(0) {
                    0 | 1 => {
                        entries.remove(key);
                    }
                    count => entry.value = (count - 1).to_string(),
                }
            }
            Ok(())
        })
    }

    fn prune(&self) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let now = Instant::now();
            let mut entries = self.lock();
            let before = entries.len();
            entries.retain(|_, entry| entry.live(now));
            Ok((before - entries.len()) as u64)
        })
    }

    fn shared(&self) -> bool {
        false
    }
}

/// Keeps nothing: every `get` misses, so what is cached is made again. For
/// turning the cache off without changing the code that uses it.
pub struct NullStore;

impl Store for NullStore {
    fn describe(&self) -> String {
        "null (nothing is kept)".to_owned()
    }

    fn remembers(&self) -> bool {
        false
    }

    fn get<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async { Ok(None) })
    }

    fn put<'a>(&'a self, _: &'a str, _: &'a str, _: Option<u64>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn forget<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn flush<'a>(&'a self, _: Option<&'a str>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    // Nobody can hold a lock that keeps nothing: refused, so that nothing runs
    // that was meant to run alone.
    fn add<'a>(&'a self, _: &'a str, _: &'a str, _: Option<u64>) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn forget_if<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async { Ok(false) })
    }

    // Counts nothing, so nothing is ever limited.
    fn hit<'a>(&'a self, _: &'a str, _: u64) -> BoxFuture<'a, Result<Hit>> {
        Box::pin(async {
            Ok(Hit {
                count: 1,
                retry_after: 1,
            })
        })
    }

    fn release<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn prune(&self) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async { Ok(0) })
    }

    fn shared(&self) -> bool {
        false
    }
}
