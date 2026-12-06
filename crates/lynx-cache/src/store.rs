//! Where cached values are kept. A store holds text (the JSON of a value), and
//! knows nothing of types: [`crate::Cache`] does.

use lynx_core::{BoxFuture, Hit, Result};

/// Seconds, as time goes: for the expiry of a row and the age of an entry.
pub(crate) fn now() -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
}

pub trait Store: Send + Sync {
    /// Says where it is, for a person reading `cache:status`.
    fn describe(&self) -> String;

    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>>>;

    /// Replaces what is there. `None` keeps it until it is forgotten.
    fn put<'a>(&'a self, key: &'a str, value: &'a str, ttl: Option<u64>) -> BoxFuture<'a, Result<()>>;

    /// Whether there was a value.
    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool>>;

    /// Every key of the namespace, which is what comes before the first `:`.
    /// Nothing means every key there is.
    fn flush<'a>(&'a self, namespace: Option<&'a str>) -> BoxFuture<'a, Result<()>>;

    /// Stores the value only if there is none, in one step: of any number
    /// trying at once, one gets `true`.
    fn add<'a>(&'a self, key: &'a str, value: &'a str, ttl: Option<u64>) -> BoxFuture<'a, Result<bool>>;

    /// Forgets the key only if it still holds exactly this value.
    fn forget_if<'a>(&'a self, key: &'a str, value: &'a str) -> BoxFuture<'a, Result<bool>>;

    /// A counter in a window: see [`lynx_core::Counters`].
    fn hit<'a>(&'a self, key: &'a str, window: u64) -> BoxFuture<'a, Result<Hit>>;

    fn release<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>>;

    /// Deletes what has expired and returns how many.
    fn prune(&self) -> BoxFuture<'_, Result<u64>>;

    /// Whether other instances of the application see what is stored here.
    fn shared(&self) -> bool;

    /// Whether anything put here is kept at all. Only the `null` store says no.
    fn remembers(&self) -> bool {
        true
    }
}
