//! The schedule's locks in one file, for a machine that has no database to share
//! them through, or whose runners all are on it. Each task has what its row in
//! `schedule_locks` has.

use std::collections::BTreeMap;

use lynx_core::{Error, Result, SharedFile};
use serde::{Deserialize, Serialize};

use crate::store::{Claim, Want};

#[derive(Default, Serialize, Deserialize)]
struct Task {
    owner: Option<String>,
    locked_until: i64,
    last_minute: i64,
}

#[derive(Default, Serialize, Deserialize)]
struct Locks(BTreeMap<String, Task>);

fn locks(file: &SharedFile, bytes: Option<Vec<u8>>) -> Result<Locks> {
    match bytes {
        Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
            Error::internal(format!(
                "the lock file {} is not understood: {e}",
                file.path().display()
            ))
        }),
        None => Ok(Locks::default()),
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Error::internal("the lock file could not be read"))?
}

async fn changing<T: Send + 'static>(
    file: &SharedFile,
    change: impl FnOnce(&mut Locks) -> T + Send + 'static,
) -> Result<T> {
    let file = file.clone();
    blocking(move || {
        let found = file.clone();
        file.change(move |bytes| {
            let mut all = locks(&found, bytes)?;
            let result = change(&mut all);
            Ok((serde_json::to_vec(&all).map_err(Error::internal)?, result))
        })
    })
    .await
}

/// Takes a task, as the table's `UPDATE` does: only if nobody has.
pub(crate) async fn claim(file: &SharedFile, want: &Want<'_>, owner: String) -> Result<Claim> {
    let (task, now, minute, lock) = (want.task.to_owned(), want.now, want.minute, want.lock);
    changing(file, move |all| {
        let row = all.0.entry(task).or_default();
        let new_minute = minute.is_none_or(|minute| row.last_minute < minute);
        let unlocked = lock.is_none() || row.owner.is_none() || row.locked_until <= now;
        if !(new_minute && unlocked) {
            return match minute {
                Some(minute) if row.last_minute >= minute => Claim::AlreadyRan,
                _ => Claim::Running(row.locked_until),
            };
        }
        if let Some(minute) = minute {
            row.last_minute = minute;
        }
        let Some(hold) = lock else {
            return Claim::Taken(None);
        };
        let seconds = i64::try_from(hold.as_secs()).unwrap_or(i64::MAX);
        row.owner = Some(owner.clone());
        row.locked_until = now.saturating_add(seconds);
        Claim::Taken(Some(owner))
    })
    .await
}

/// Gives a task back, unless the lock lapsed and somebody else has it by now.
pub(crate) async fn release(file: &SharedFile, task: &str, owner: &str) -> Result<()> {
    let (task, owner) = (task.to_owned(), owner.to_owned());
    changing(file, move |all| {
        if let Some(row) = all
            .0
            .get_mut(&task)
            .filter(|row| row.owner.as_deref() == Some(owner.as_str()))
        {
            row.owner = None;
            row.locked_until = 0;
        }
    })
    .await
}

/// Whether there was a lock to take away.
pub(crate) async fn unlock(file: &SharedFile, task: &str) -> Result<bool> {
    let task = task.to_owned();
    changing(file, move |all| {
        match all.0.get_mut(&task).filter(|row| row.owner.is_some()) {
            Some(row) => {
                row.owner = None;
                row.locked_until = 0;
                true
            }
            None => false,
        }
    })
    .await
}

/// The tasks locked at `now`.
pub(crate) async fn held(file: &SharedFile, now: i64) -> Result<Vec<String>> {
    let file = file.clone();
    blocking(move || {
        let all = locks(&file, file.read()?)?;
        Ok(all
            .0
            .into_iter()
            .filter(|(_, row)| row.owner.is_some() && row.locked_until > now)
            .map(|(task, _)| task)
            .collect())
    })
    .await
}
