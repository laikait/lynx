//! One file that every process of a machine may change, one at a time. A `file`
//! store (the queue's, the scheduler's locks) is built on it.
//!
//! Changing takes a lock, which is a second file beside it, made only if it does
//! not exist. The new contents are written beside the file and moved over it, so
//! a reader sees the old contents or the new, never half. The calls block: from
//! async code, use `spawn_blocking`.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::{Error, Result};

// How long a lock may be held before whoever took it is taken to have died, and
// how long to wait for one.
const STALE: Duration = Duration::from_secs(30);
const PATIENCE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(5);

#[derive(Debug, Clone)]
pub struct SharedFile(PathBuf);

impl SharedFile {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    fn trouble(&self, what: &str, error: impl std::fmt::Display) -> Error {
        Error::internal(format!("{} could not be {what}: {error}", self.0.display()))
    }

    /// What the file holds. `None` if there is no file yet.
    pub fn read(&self) -> Result<Option<Vec<u8>>> {
        match fs::read(&self.0) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(self.trouble("read", error)),
        }
    }

    /// Changes the file while no other process does. `change` is given what is
    /// there now and returns what to write, and a result. If it fails, nothing is
    /// written.
    pub fn change<T>(&self, change: impl FnOnce(Option<Vec<u8>>) -> Result<(Vec<u8>, T)>) -> Result<T> {
        let _lock = self.lock()?;
        let (bytes, result) = change(self.read()?)?;
        let temporary = self.0.with_extension("tmp");
        fs::write(&temporary, bytes)
            .and_then(|()| fs::rename(&temporary, &self.0))
            .map_err(|e| self.trouble("written", e))?;
        Ok(result)
    }

    fn lock(&self) -> Result<Lock> {
        let lock = self.0.with_extension("lock");
        if let Some(folder) = lock.parent() {
            fs::create_dir_all(folder).map_err(|e| self.trouble("made", e))?;
        }
        let began = Instant::now();
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&lock) {
                Ok(_) => return Ok(Lock(lock)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    let age = fs::metadata(&lock)
                        .and_then(|meta| meta.modified())
                        .ok()
                        .and_then(|modified| SystemTime::now().duration_since(modified).ok());
                    if age.is_some_and(|age| age > STALE) {
                        // Whoever took it died with it.
                        let _ = fs::remove_file(&lock);
                    } else if began.elapsed() > PATIENCE {
                        return Err(self.trouble("changed", "another process holds its lock"));
                    } else {
                        std::thread::sleep(POLL);
                    }
                }
                Err(error) => return Err(self.trouble("changed", error)),
            }
        }
    }
}

struct Lock(PathBuf);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("lynx-shared-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        folder
    }

    #[test]
    fn a_change_is_made_alone_and_its_lock_is_given_back() {
        let folder = folder("change");
        let file = SharedFile::new(folder.join("data.json"));
        assert_eq!(file.read().unwrap(), None);

        let before = file.change(|old| Ok((b"one".to_vec(), old))).unwrap();
        let after = file.change(|old| Ok((b"two".to_vec(), old))).unwrap();

        assert_eq!((before, after), (None, Some(b"one".to_vec())));
        assert_eq!(file.read().unwrap(), Some(b"two".to_vec()));
        assert!(!folder.join("data.lock").exists());
        assert!(!folder.join("data.tmp").exists());
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_change_that_fails_writes_nothing_and_gives_the_lock_back() {
        let folder = folder("fails");
        let file = SharedFile::new(folder.join("data.json"));
        file.change(|_| Ok((b"kept".to_vec(), ()))).unwrap();

        let result: Result<()> = file.change(|_| Err(Error::internal("no")));

        assert!(result.is_err());
        assert_eq!(file.read().unwrap(), Some(b"kept".to_vec()));
        assert!(!folder.join("data.lock").exists());
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_lock_whose_holder_died_is_taken_over() {
        let folder = folder("stale");
        fs::create_dir_all(&folder).unwrap();
        let lock = folder.join("data.lock");
        let held = OpenOptions::new().write(true).create_new(true).open(&lock).unwrap();
        held.set_modified(SystemTime::now() - Duration::from_secs(120)).unwrap();

        let file = SharedFile::new(folder.join("data.json"));
        file.change(|_| Ok((b"mine".to_vec(), ()))).unwrap();

        assert_eq!(file.read().unwrap(), Some(b"mine".to_vec()));
        let _ = fs::remove_dir_all(&folder);
    }
}
