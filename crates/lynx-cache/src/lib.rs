//! Values kept for a while, and locks. `cache.store` decides where they are
//! kept, not the code that uses them: `memory` (the default) in this process,
//! `database` in the `cache` table for every instance of the application to
//! see, `null` nowhere.

mod database;
mod memory;
mod store;

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lynx_core::{BoxFuture, Config, Counters, Error, Hit, Result};
use lynx_database::Connections;
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use database::{DatabaseStore, MIGRATION, MIGRATION_NAME};
pub use memory::{MemoryStore, NullStore};
pub use store::Store;

const MAX_KEY: usize = 128;
const LOCK_PREFIX: &str = "lock.";
const RATE_PREFIX: &str = "rate:";
// How often `Lock::block` looks again.
const POLL: Duration = Duration::from_millis(50);

/// What `config/cache.toml` says.
#[derive(Debug, Clone)]
pub struct CacheSettings {
    kind: Kind,
    connection: Option<String>,
    ttl: Option<u64>,
    capacity: usize,
    /// Whether rate limits are counted where every instance sees them.
    pub shared_limits: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Memory,
    Database,
    Null,
}

impl CacheSettings {
    pub fn from_config(config: &Config) -> Result<Self> {
        let kind = match config.str("cache.store").unwrap_or("memory") {
            "memory" => Kind::Memory,
            "database" => Kind::Database,
            "null" => Kind::Null,
            other => {
                return Err(Error::boot(format!(
                    "cache.store is \"{other}\": it can be memory, database or null"
                )));
            }
        };
        let shared_limits = match config.str("cache.rate_limits").unwrap_or("local") {
            "local" => false,
            "shared" => true,
            other => {
                return Err(Error::boot(format!(
                    "cache.rate_limits is \"{other}\": it can be local or shared"
                )));
            }
        };
        if shared_limits && kind != Kind::Database {
            return Err(Error::boot(
                "cache.rate_limits \"shared\" needs cache.store \"database\": no other store is seen by every instance",
            ));
        }
        let ttl = Some(config.u64("cache.ttl", 0)).filter(|seconds| *seconds > 0);
        Ok(Self {
            kind,
            connection: config
                .str("cache.connection")
                .filter(|c| !c.is_empty())
                .map(str::to_owned),
            ttl,
            capacity: usize::try_from(config.u64("cache.capacity", 10_000).clamp(1, 10_000_000)).unwrap_or(10_000),
            shared_limits,
        })
    }

    /// The cache of these settings, over `connections` where it is in a database.
    pub fn open(&self, connections: Arc<Connections>) -> Cache {
        let store: Arc<dyn Store> = match self.kind {
            Kind::Memory => Arc::new(MemoryStore::new(self.capacity)),
            Kind::Database => Arc::new(DatabaseStore::new(connections, self.connection.clone())),
            Kind::Null => Arc::new(NullStore),
        };
        Cache {
            store,
            namespace: String::new(),
            ttl: self.ttl,
        }
    }
}

/// A handle on the cache. Cheap to clone; clones share what is stored.
#[derive(Clone)]
pub struct Cache {
    store: Arc<dyn Store>,
    namespace: String,
    ttl: Option<u64>,
}

fn invalid_key(key: &str, why: &str) -> Error {
    let shown: String = key.chars().take(40).collect();
    Error::internal(format!("\"{shown}\" is not a cache key: {why}"))
}

impl Cache {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self {
            store,
            namespace: String::new(),
            ttl: None,
        }
    }

    /// Entries that expire after this many seconds unless given a time of
    /// their own.
    pub fn with_default_ttl(mut self, seconds: u64) -> Self {
        self.ttl = Some(seconds).filter(|s| *s > 0);
        self
    }

    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    /// A part of the cache with a name of its own, which `clear` empties without
    /// touching the rest. A name is lower-case letters, digits, `.`, `_` and `-`.
    pub fn namespace(&self, name: &str) -> Result<Self> {
        let mut chars = name.chars();
        let valid = chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'));
        if !valid {
            return Err(Error::internal(format!("\"{name}\" is not a cache namespace")));
        }
        let namespace = match self.namespace.is_empty() {
            true => name.to_owned(),
            false => format!("{}.{name}", self.namespace),
        };
        Ok(Self {
            namespace,
            ..self.clone()
        })
    }

    fn qualify(&self, key: &str) -> Result<String> {
        if key.is_empty() {
            return Err(invalid_key(key, "it is empty"));
        }
        if key.len() > MAX_KEY {
            return Err(invalid_key(key, "it is too long"));
        }
        if !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'_' | b'-'))
        {
            return Err(invalid_key(key, "letters, digits and . : _ - only"));
        }
        Ok(match self.namespace.is_empty() {
            true => key.to_owned(),
            false => format!("{}:{key}", self.namespace),
        })
    }

    /// `None` if there is nothing, or what was there has expired or no longer
    /// fits `T`. A stored `null` is something: ask for an `Option<T>` to tell.
    pub async fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let Some(text) = self.store.get(&self.qualify(key)?).await? else {
            return Ok(None);
        };
        // What was stored by a version that wrote it differently is a miss, not a failure.
        Ok(serde_json::from_str(&text).ok())
    }

    pub async fn has(&self, key: &str) -> Result<bool> {
        Ok(self.store.get(&self.qualify(key)?).await?.is_some())
    }

    /// Keeps the value for the default time of the cache, or until it is deleted.
    pub async fn set<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.put(key, value, self.ttl).await
    }

    /// Keeps the value for `seconds`, at least 1.
    pub async fn set_for<T: Serialize>(&self, key: &str, value: &T, seconds: u64) -> Result<()> {
        self.put(key, value, Some(seconds.max(1))).await
    }

    async fn put<T: Serialize>(&self, key: &str, value: &T, ttl: Option<u64>) -> Result<()> {
        let key = self.qualify(key)?;
        let text = serde_json::to_string(value)
            .map_err(|e| Error::internal(format!("the value of cache key {key} cannot be kept: {e}")))?;
        self.store.put(&key, &text, ttl).await
    }

    /// Keeps the value for `seconds` only if there is none, in one step: of any
    /// number asking at once, one gets `true`. With the `null` store nobody does.
    pub async fn add<T: Serialize>(&self, key: &str, value: &T, seconds: u64) -> Result<bool> {
        let key = self.qualify(key)?;
        let text = serde_json::to_string(value)
            .map_err(|e| Error::internal(format!("the value of cache key {key} cannot be kept: {e}")))?;
        self.store.add(&key, &text, Some(seconds.max(1))).await
    }

    /// Whether what is kept here is still there later: false for the `null` store.
    pub fn remembers(&self) -> bool {
        self.store.remembers()
    }

    /// Whether there was a value.
    pub async fn delete(&self, key: &str) -> Result<bool> {
        self.store.forget(&self.qualify(key)?).await
    }

    /// Empties this namespace, or the whole cache from the one with none. A
    /// namespace inside another is a namespace of its own: this leaves it.
    pub async fn clear(&self) -> Result<()> {
        match self.namespace.is_empty() {
            true => self.store.flush(None).await,
            false => self.store.flush(Some(&self.namespace)).await,
        }
    }

    /// The value, or what `compute` makes, which is then kept for the default
    /// time. Several callers that miss together each compute: take a [`Lock`]
    /// where that is too much.
    pub async fn remember<T, F, Fut>(&self, key: &str, compute: F) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.remembered(key, self.ttl, compute).await
    }

    /// [`Cache::remember`], kept for `seconds`.
    pub async fn remember_for<T, F, Fut>(&self, key: &str, seconds: u64, compute: F) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.remembered(key, Some(seconds.max(1)), compute).await
    }

    async fn remembered<T, F, Fut>(&self, key: &str, ttl: Option<u64>, compute: F) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        if let Some(found) = self.get(key).await? {
            return Ok(found);
        }
        let made = compute().await?;
        self.put(key, &made, ttl).await?;
        Ok(made)
    }

    /// A lock named `name` that frees itself after `seconds` if nobody
    /// releases it, so that work that dies does not hold it for ever. It is
    /// seen by as many instances as see the store.
    pub fn lock(&self, name: &str, seconds: u64) -> Result<Lock> {
        let mut owner = [0u8; 16];
        getrandom::fill(&mut owner).map_err(Error::internal)?;
        Ok(Lock {
            store: self.store.clone(),
            key: self.qualify(&format!("{LOCK_PREFIX}{name}"))?,
            seconds: seconds.max(1),
            owner: owner.iter().map(|b| format!("{b:02x}")).collect(),
        })
    }

    /// Counts for rate limits, apart from what is cached.
    pub fn counters(&self) -> Arc<dyn Counters> {
        Arc::new(StoreCounters(self.store.clone()))
    }

    pub fn describe(&self) -> String {
        self.store.describe()
    }
}

struct StoreCounters(Arc<dyn Store>);

impl Counters for StoreCounters {
    fn hit<'a>(&'a self, key: &'a str, window: u64) -> BoxFuture<'a, Result<Hit>> {
        Box::pin(async move { self.0.hit(&format!("{RATE_PREFIX}{key}"), window).await })
    }

    fn release<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.0.release(&format!("{RATE_PREFIX}{key}")).await })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.0.forget(&format!("{RATE_PREFIX}{key}")).await.map(drop) })
    }
}

/// Held by one at a time. It is not released when dropped, as that cannot wait
/// for the store: call [`Lock::release`], or use [`Lock::run`].
pub struct Lock {
    store: Arc<dyn Store>,
    key: String,
    seconds: u64,
    owner: String,
}

impl Lock {
    /// Takes the lock if nobody holds it.
    pub async fn acquire(&self) -> Result<bool> {
        self.store.add(&self.key, &self.owner, Some(self.seconds)).await
    }

    /// Waits up to `wait` to take it.
    pub async fn block(&self, wait: Duration) -> Result<()> {
        let deadline = Instant::now() + wait;
        while !self.acquire().await? {
            if Instant::now() >= deadline {
                return Err(Error::internal(format!(
                    "the lock {} was not free within {} seconds",
                    self.key.trim_start_matches(LOCK_PREFIX),
                    wait.as_secs()
                )));
            }
            tokio::time::sleep(POLL).await;
        }
        Ok(())
    }

    /// Frees it if it is still this one's: a lock that ran out and was taken by
    /// another is not freed from under it. Whether it was freed.
    pub async fn release(&self) -> Result<bool> {
        self.store.forget_if(&self.key, &self.owner).await
    }

    /// Takes the lock, runs `work` and frees the lock, whatever `work` returns.
    /// If `work` takes longer than the lock lasts, another may start meanwhile.
    pub async fn run<T, F, Fut>(&self, wait: Duration, work: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.block(wait).await?;
        let done = work().await;
        let freed = self.release().await;
        let value = done?;
        freed?;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> Cache {
        Cache::new(Arc::new(MemoryStore::new(100)))
    }

    #[tokio::test]
    async fn values_come_back_as_they_went_in() {
        let cache = memory();
        cache.set("n", &7).await.unwrap();
        cache.set("none", &Option::<i32>::None).await.unwrap();
        cache.set("list", &vec!["a", "b"]).await.unwrap();

        assert_eq!(cache.get::<i32>("n").await.unwrap(), Some(7));
        // Nothing stored and null stored are different.
        assert_eq!(cache.get::<Option<i32>>("none").await.unwrap(), Some(None));
        assert_eq!(cache.get::<Option<i32>>("never").await.unwrap(), None);
        assert_eq!(cache.get::<Vec<String>>("list").await.unwrap().unwrap(), ["a", "b"]);
        // What does not fit the type asked for is a miss.
        assert_eq!(cache.get::<Vec<String>>("n").await.unwrap(), None);
        assert!(cache.delete("n").await.unwrap());
        assert!(!cache.delete("n").await.unwrap());
        assert!(!cache.has("n").await.unwrap());
    }

    #[tokio::test]
    async fn an_entry_expires_and_a_namespace_is_emptied_alone() {
        let cache = memory();
        let users = cache.namespace("users").unwrap();
        cache.set("k", &1).await.unwrap();
        users.set("k", &2).await.unwrap();
        cache.set_for("short", &3, 1).await.unwrap();

        users.clear().await.unwrap();
        assert_eq!(cache.get::<i32>("k").await.unwrap(), Some(1));
        assert_eq!(users.get::<i32>("k").await.unwrap(), None);

        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(cache.get::<i32>("short").await.unwrap(), None);
        cache.clear().await.unwrap();
        assert!(!cache.has("k").await.unwrap());
    }

    #[tokio::test]
    async fn names_that_cannot_be_keys_are_refused() {
        let cache = memory();
        for key in ["", "has space", "slash/", &"k".repeat(129)] {
            assert!(cache.set(key, &1).await.is_err(), "{key}");
        }
        for name in ["", "Upper", "a b", "-x"] {
            assert!(cache.namespace(name).is_err(), "{name}");
        }
        assert!(cache.namespace("a.b-c_d").is_ok());
    }

    #[tokio::test]
    async fn what_is_remembered_is_made_once() {
        let cache = memory();
        let made = std::sync::atomic::AtomicU32::new(0);
        for _ in 0..3 {
            let value = cache
                .remember("k", || async {
                    made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok("made".to_owned())
                })
                .await
                .unwrap();
            assert_eq!(value, "made");
        }
        assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A failure keeps nothing.
        let failed = cache
            .remember::<i32, _, _>("f", || async { Err(Error::internal("no")) })
            .await;
        assert!(failed.is_err() && !cache.has("f").await.unwrap());
    }

    #[tokio::test]
    async fn a_lock_is_held_by_one_and_freed_only_by_its_holder() {
        let cache = memory();
        let (first, second) = (cache.lock("job", 30).unwrap(), cache.lock("job", 30).unwrap());

        assert!(first.acquire().await.unwrap());
        assert!(!second.acquire().await.unwrap());
        assert!(second.block(Duration::from_millis(120)).await.is_err());
        // Not its holder: nothing is freed.
        assert!(!second.release().await.unwrap());
        assert!(!second.acquire().await.unwrap());
        assert!(first.release().await.unwrap());
        assert!(second.acquire().await.unwrap());
        assert!(second.release().await.unwrap());

        let ran = first.run(Duration::from_secs(1), || async { Ok(5) }).await.unwrap();
        assert_eq!(ran, 5);
        // Freed after work that fails.
        assert!(
            first
                .run::<(), _, _>(Duration::from_secs(1), || async { Err(Error::internal("x")) })
                .await
                .is_err()
        );
        assert!(second.acquire().await.unwrap());
    }

    #[tokio::test]
    async fn counters_keep_a_window_and_give_back() {
        let counters = memory().counters();

        for n in 1..=3 {
            assert_eq!(counters.hit("k", 60).await.unwrap().count, n);
        }
        counters.release("k").await.unwrap();
        let hit = counters.hit("k", 60).await.unwrap();
        assert_eq!(hit.count, 3);
        assert!((1..=60).contains(&hit.retry_after));
        counters.forget("k").await.unwrap();
        assert_eq!(counters.hit("k", 60).await.unwrap().count, 1);
    }

    #[tokio::test]
    async fn a_null_cache_keeps_nothing() {
        let cache = Cache::new(Arc::new(NullStore));
        cache.set("k", &1).await.unwrap();
        assert!(!cache.has("k").await.unwrap());
        assert!(!cache.lock("l", 5).unwrap().acquire().await.unwrap());
    }
}
