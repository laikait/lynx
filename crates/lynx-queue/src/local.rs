//! The `memory` and `file` stores. Both are the `jobs` table as a list: in this
//! process, or as one JSON file that every process of the machine reads and
//! writes under a lock. They do what the table does, so a worker cannot tell.

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use lynx_core::{Error, Result, SharedFile};
use serde::{Deserialize, Serialize};

use crate::store::{Claimed, Count, Failed, after, now, shortened};

#[derive(Clone, Serialize, Deserialize)]
struct Row {
    id: i64,
    queue: String,
    name: String,
    payload: String,
    attempts: i64,
    available_at: i64,
    reserved_until: Option<i64>,
    reservation: Option<String>,
    failed_at: Option<i64>,
    error: Option<String>,
    correlation_id: Option<String>,
}

impl Row {
    // Due, not given up on and in nobody's hands.
    fn free(&self, now: i64) -> bool {
        self.failed_at.is_none() && self.reserved_until.is_none_or(|until| until <= now)
    }

    fn held_by(&self, job: &Claimed) -> bool {
        self.id == job.id && self.reservation.as_deref() == Some(job.reservation.as_str())
    }
}

/// Every job, as the `jobs` table holds them.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Jobs {
    last: i64,
    rows: Vec<Row>,
}

impl Jobs {
    pub fn insert(
        &mut self,
        queue: String,
        name: String,
        payload: String,
        delay: Duration,
        correlation: Option<String>,
    ) -> i64 {
        self.last += 1;
        self.rows.push(Row {
            id: self.last,
            queue,
            name,
            payload,
            attempts: 0,
            available_at: after(delay),
            reserved_until: None,
            reservation: None,
            failed_at: None,
            error: None,
            correlation_id: correlation,
        });
        self.last
    }

    /// The next due job of a queue, held for `hold` by whoever has `token`.
    pub fn claim(&mut self, queue: &str, hold: Duration, token: String) -> Option<Claimed> {
        let now = now();
        let row = self
            .rows
            .iter_mut()
            .filter(|row| row.queue == queue && row.available_at <= now && row.free(now))
            .min_by_key(|row| (row.available_at, row.id))?;
        let claimed = Claimed {
            id: row.id,
            name: row.name.clone(),
            payload: row.payload.clone(),
            attempts: row.attempts,
            correlation_id: row.correlation_id.clone(),
            reservation: token.clone(),
        };
        row.attempts += 1;
        row.reserved_until = Some(after(hold));
        row.reservation = Some(token);
        Some(claimed)
    }

    // Only the claim that is still current may end a job.
    fn held(&mut self, job: &Claimed) -> Option<&mut Row> {
        self.rows.iter_mut().find(|row| row.held_by(job))
    }

    pub fn delete(&mut self, job: &Claimed) {
        self.rows.retain(|row| !row.held_by(job));
    }

    pub fn release(&mut self, job: &Claimed, delay: Duration, error: &str) {
        if let Some(row) = self.held(job) {
            row.available_at = after(delay);
            row.reserved_until = None;
            row.reservation = None;
            row.error = Some(shortened(error));
        }
    }

    pub fn fail(&mut self, job: &Claimed, error: &str) {
        if let Some(row) = self.held(job) {
            row.failed_at = Some(now());
            row.reserved_until = None;
            row.reservation = None;
            row.error = Some(shortened(error));
        }
    }

    pub fn counts(&self) -> Vec<Count> {
        let mut by_queue: std::collections::BTreeMap<&str, Count> = std::collections::BTreeMap::new();
        for row in &self.rows {
            let count = by_queue.entry(&row.queue).or_insert_with(|| Count {
                queue: row.queue.clone(),
                waiting: 0,
                running: 0,
                failed: 0,
            });
            match (row.failed_at.is_some(), row.reserved_until.is_some()) {
                (true, _) => count.failed += 1,
                (false, true) => count.running += 1,
                (false, false) => count.waiting += 1,
            }
        }
        by_queue.into_values().collect()
    }

    pub fn failed(&self, limit: u64) -> Vec<Failed> {
        let mut failed: Vec<&Row> = self.rows.iter().filter(|row| row.failed_at.is_some()).collect();
        failed.sort_by_key(|row| std::cmp::Reverse((row.failed_at, row.id)));
        failed
            .into_iter()
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .map(|row| Failed {
                id: row.id,
                queue: row.queue.clone(),
                name: row.name.clone(),
                attempts: row.attempts,
                failed_at: row.failed_at.unwrap_or_default(),
                error: row.error.clone(),
                correlation_id: row.correlation_id.clone(),
            })
            .collect()
    }

    pub fn retry(&mut self, id: Option<i64>) -> u64 {
        let mut queued = 0;
        for row in &mut self.rows {
            if row.failed_at.is_some() && id.is_none_or(|id| id == row.id) {
                row.failed_at = None;
                row.attempts = 0;
                row.available_at = now();
                row.error = None;
                queued += 1;
            }
        }
        queued
    }

    pub fn forget(&mut self, id: i64) -> bool {
        let before = self.rows.len();
        self.rows.retain(|row| !(row.id == id && row.failed_at.is_some()));
        self.rows.len() < before
    }
}

/// Where the jobs are kept.
pub(crate) enum Local {
    Memory(Mutex<Jobs>),
    File(SharedFile),
}

impl Local {
    pub fn memory() -> Self {
        Self::Memory(Mutex::default())
    }

    pub fn file(path: PathBuf) -> Self {
        Self::File(SharedFile::new(path))
    }

    /// Looks at the jobs.
    pub async fn look<T: Send + 'static>(&self, see: impl FnOnce(&Jobs) -> T + Send + 'static) -> Result<T> {
        match self {
            Self::Memory(jobs) => Ok(see(&jobs.lock().unwrap_or_else(PoisonError::into_inner))),
            Self::File(file) => {
                let file = file.clone();
                blocking(move || Ok(see(&jobs_in(&file, file.read()?)?))).await
            }
        }
    }

    /// Changes the jobs, alone: no other worker or pusher changes them meanwhile.
    pub async fn change<T: Send + 'static>(&self, change: impl FnOnce(&mut Jobs) -> T + Send + 'static) -> Result<T> {
        match self {
            Self::Memory(jobs) => Ok(change(&mut jobs.lock().unwrap_or_else(PoisonError::into_inner))),
            Self::File(file) => {
                let file = file.clone();
                blocking(move || {
                    let found = file.clone();
                    file.change(move |bytes| {
                        let mut jobs = jobs_in(&found, bytes)?;
                        let result = change(&mut jobs);
                        let bytes = serde_json::to_vec(&jobs).map_err(Error::internal)?;
                        Ok((bytes, result))
                    })
                })
                .await
            }
        }
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Error::internal("the queue file could not be read"))?
}

fn jobs_in(file: &SharedFile, bytes: Option<Vec<u8>>) -> Result<Jobs> {
    match bytes {
        Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
            Error::internal(format!(
                "the queue file {} is not understood: {e}",
                file.path().display()
            ))
        }),
        None => Ok(Jobs::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(jobs: &mut Jobs, queue: &str, name: &str, delay: u64) -> i64 {
        jobs.insert(queue.into(), name.into(), "{}".into(), Duration::from_secs(delay), None)
    }

    #[test]
    fn jobs_are_taken_in_the_order_they_are_due_from_their_own_queue() {
        let mut jobs = Jobs::default();
        let later = push(&mut jobs, "default", "later", 3600);
        let first = push(&mut jobs, "default", "first", 0);
        let second = push(&mut jobs, "default", "second", 0);
        let other = push(&mut jobs, "mail", "other", 0);

        let one = jobs.claim("default", Duration::from_secs(60), "a".into()).unwrap();
        let two = jobs.claim("default", Duration::from_secs(60), "b".into()).unwrap();

        assert_eq!((one.id, two.id), (first, second));
        assert!(jobs.claim("default", Duration::from_secs(60), "c".into()).is_none());
        assert_eq!(
            jobs.claim("mail", Duration::from_secs(60), "d".into()).unwrap().id,
            other
        );
        assert_ne!(later, other);
    }

    #[test]
    fn a_claim_that_lapsed_is_free_and_only_the_current_claim_ends_a_job() {
        let mut jobs = Jobs::default();
        push(&mut jobs, "default", "x", 0);
        let old = jobs.claim("default", Duration::ZERO, "old".into()).unwrap();
        assert_eq!(old.attempts, 0);

        let new = jobs.claim("default", Duration::from_secs(60), "new".into()).unwrap();
        assert_eq!(new.attempts, 1);

        jobs.delete(&old);
        assert_eq!(jobs.counts()[0].running, 1, "the lapsed claim cannot end it");
        jobs.delete(&new);
        assert!(jobs.counts().is_empty());
    }

    #[test]
    fn what_is_waiting_running_and_failed_is_counted_and_a_failure_can_be_tried_again() {
        let mut jobs = Jobs::default();
        for name in ["a", "b", "c"] {
            push(&mut jobs, "default", name, 0);
        }
        let held = jobs.claim("default", Duration::from_secs(60), "t1".into()).unwrap();
        let broken = jobs.claim("default", Duration::from_secs(60), "t2".into()).unwrap();
        jobs.fail(&broken, &"x".repeat(5000));

        let counts = jobs.counts();
        assert_eq!((counts[0].waiting, counts[0].running, counts[0].failed), (1, 1, 1));
        let failed = jobs.failed(10);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].error.as_deref().map(str::len), Some(2000));

        jobs.release(&held, Duration::from_secs(3600), "later");
        assert_eq!(jobs.retry(Some(broken.id)), 1);
        assert_eq!(jobs.retry(None), 0);
        assert!(!jobs.forget(broken.id), "only a failed job is forgotten");
        let again = jobs.claim("default", Duration::from_secs(60), "t3".into()).unwrap();
        assert_eq!((again.id, again.attempts), (broken.id, 0));
    }

    #[test]
    fn a_file_that_is_not_the_jobs_is_refused() {
        let file = SharedFile::new("queue/jobs.json");
        assert!(jobs_in(&file, Some(b"not json".to_vec())).is_err());
        assert_eq!(jobs_in(&file, None).unwrap().counts().len(), 0);
    }
}
