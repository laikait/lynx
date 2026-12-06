use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use bytes::Bytes;
use lynx_core::{BoxFuture, Error, Result};

use crate::{Driver, MAX_LISTED};

/// Files in this process's memory: gone when it stops, and not seen by other
/// instances. For tests, and for what is made again at once if lost.
pub struct MemoryDriver {
    capacity: u64,
    files: Mutex<BTreeMap<String, Bytes>>,
}

impl MemoryDriver {
    /// Keeps at most `capacity` bytes, in all.
    pub fn new(capacity: u64) -> Self {
        Self {
            capacity,
            files: Mutex::new(BTreeMap::new()),
        }
    }

    fn files(&self) -> MutexGuard<'_, BTreeMap<String, Bytes>> {
        self.files.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Driver for MemoryDriver {
    fn describe(&self) -> String {
        format!("memory, up to {} bytes", self.capacity)
    }

    fn put<'a>(&'a self, path: &'a str, content: Bytes) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut files = self.files();
            let others: u64 = files
                .iter()
                .filter(|(key, _)| key.as_str() != path)
                .map(|(_, value)| value.len() as u64)
                .sum();
            if others + content.len() as u64 > self.capacity {
                return Err(Error::internal(format!(
                    "the memory disk is full: it keeps {} bytes at most",
                    self.capacity
                )));
            }
            files.insert(path.to_owned(), content);
            Ok(())
        })
    }

    fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<Bytes>>> {
        Box::pin(async move { Ok(self.files().get(path).cloned()) })
    }

    fn size<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<u64>>> {
        Box::pin(async move { Ok(self.files().get(path).map(|content| content.len() as u64)) })
    }

    fn delete<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move { Ok(self.files().remove(path).is_some()) })
    }

    fn list<'a>(&'a self, prefix: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let folder = format!("{prefix}/");
            let found: Vec<String> = self
                .files()
                .keys()
                .filter(|key| prefix.is_empty() || key.starts_with(&folder))
                .take(MAX_LISTED + 1)
                .cloned()
                .collect();
            if found.len() > MAX_LISTED {
                return Err(Error::internal("too many files to list: ask for a longer prefix"));
            }
            Ok(found)
        })
    }

    fn shared(&self) -> bool {
        false
    }
}
