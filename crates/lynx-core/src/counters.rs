use crate::{BoxFuture, Result};

/// What a count in a window came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    /// Including this one.
    pub count: u64,
    /// Seconds until the window ends, at least 1.
    pub retry_after: u64,
}

/// Counters that every instance of an application shares, where it is run more
/// than once. A window starts with its first hit and is not extended by later ones.
pub trait Counters: Send + Sync {
    /// Counts one, starting a window of `window` seconds if there is none.
    fn hit<'a>(&'a self, key: &'a str, window: u64) -> BoxFuture<'a, Result<Hit>>;

    /// Takes back one hit, for a caller that counts only what then fails.
    fn release<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>>;

    /// Forgets a key.
    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>>;
}
