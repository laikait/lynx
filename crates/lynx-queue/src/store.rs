//! The `jobs` table. Waiting, claimed and failed jobs share it: `failed_at` says
//! a job was given up on, `reserved_until` that a worker has it for now.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lynx_core::{Error, Result};
use lynx_database::{Aggregate, Database, Executor, Query, Value};
use lynx_migration::Migration;
use serde::Deserialize;

const TABLE: &str = "jobs";
// How many due jobs a worker looks at, so that several do not all reach for one.
const CANDIDATES: u64 = 10;
const LONGEST_ERROR: usize = 2000;

pub const MIGRATION_NAME: &str = "2026_12_05_000000_create_jobs";

pub const MIGRATION: Migration = Migration::new(|tables| {
    tables.create(TABLE, |t| {
        t.id();
        t.string("queue");
        t.string("name");
        t.text("payload");
        t.big_integer("attempts");
        t.big_integer("available_at");
        t.big_integer("reserved_until").nullable();
        t.string("reservation").nullable();
        t.big_integer("failed_at").nullable();
        t.text("error").nullable();
        t.big_integer("created_at");
        t.index(&["queue", "failed_at", "available_at"]);
    });
})
.reversible(|tables| tables.drop(TABLE));

pub const CORRELATION_MIGRATION_NAME: &str = "2026_12_08_000000_add_correlation_to_jobs";

/// The correlation id of the work that queued a job, so that what the job logs
/// can be found with what caused it.
pub const CORRELATION_MIGRATION: Migration = Migration::new(|tables| {
    tables.alter(TABLE, |t| {
        t.string("correlation_id").nullable();
    });
})
.reversible(|tables| tables.alter(TABLE, |t| t.drop_column("correlation_id")));

/// How many jobs a queue holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Count {
    pub queue: String,
    pub waiting: i64,
    /// Held by a worker, or by one that died and whose claim has yet to lapse.
    pub running: i64,
    pub failed: i64,
}

/// A job that was given up on.
#[derive(Debug, Clone, Deserialize)]
pub struct Failed {
    pub id: i64,
    pub queue: String,
    pub name: String,
    pub attempts: i64,
    /// Seconds since 1970.
    pub failed_at: i64,
    pub error: Option<String>,
    /// The correlation id of the work that queued it.
    pub correlation_id: Option<String>,
}

// A job a worker has made its own.
#[derive(Deserialize)]
pub(crate) struct Claimed {
    pub id: i64,
    pub name: String,
    pub payload: String,
    /// How often it had been started before this.
    pub attempts: i64,
    pub correlation_id: Option<String>,
    #[serde(skip)]
    pub reservation: String,
}

pub(crate) fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
}

// Seconds from now, a part of one counted as a whole.
pub(crate) fn after(delay: Duration) -> i64 {
    let seconds = delay.as_secs() + u64::from(delay.subsec_nanos() > 0);
    now().saturating_add(i64::try_from(seconds).unwrap_or(i64::MAX))
}

pub(crate) fn reservation() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub(crate) async fn insert(
    database: &mut dyn Executor,
    queue: &str,
    name: &str,
    payload: String,
    delay: Duration,
    correlation: Option<&str>,
) -> Result<i64> {
    let row = vec![
        ("correlation_id", correlation.map_or(Value::Null, Into::into)),
        ("queue", queue.into()),
        ("name", name.into()),
        ("payload", payload.into()),
        ("attempts", 0.into()),
        ("available_at", after(delay).into()),
        ("created_at", now().into()),
    ];
    Query::table(TABLE).insert_id(database, row).await
}

// Due, not given up on and in nobody's hands.
fn free(query: Query, now: i64) -> Query {
    query
        .filter_null("failed_at")
        .filter_any(|any| any.filter_null("reserved_until").filter("reserved_until", "<=", now))
}

/// Takes the next due job of a queue for `hold`. No lock is held between the
/// read and the claim: the claim is one `UPDATE` that only succeeds if the job
/// is still as it was read, so of two workers one gets it.
pub(crate) async fn claim(database: &mut Database, queue: &str, hold: Duration) -> Result<Option<Claimed>> {
    loop {
        let now = now();
        let due = Query::table(TABLE)
            .select(&["id", "name", "payload", "attempts", "correlation_id"])
            .filter("queue", "=", queue)
            .filter("available_at", "<=", now);
        let candidates: Vec<Claimed> = free(due, now)
            .order_by("available_at")
            .order_by("id")
            .limit(CANDIDATES)
            .get_as(database)
            .await?;
        if candidates.is_empty() {
            return Ok(None);
        }
        for mut job in candidates {
            let token = reservation()?;
            let still = Query::table(TABLE)
                .filter("id", "=", job.id)
                .filter("attempts", "=", job.attempts);
            let changes = vec![
                ("attempts", (job.attempts + 1).into()),
                ("reserved_until", after(hold).into()),
                ("reservation", token.clone().into()),
            ];
            if free(still, now).update(database, changes).await? == 1 {
                job.reservation = token;
                return Ok(Some(job));
            }
        }
        // Others took them all: they are no longer free, so look again.
    }
}

// Only the claim that is still current may end a job.
fn held(job: &Claimed) -> Query {
    Query::table(TABLE)
        .filter("id", "=", job.id)
        .filter("reservation", "=", job.reservation.clone())
}

pub(crate) async fn delete(database: &mut Database, job: &Claimed) -> Result<()> {
    held(job).delete(database).await.map(drop)
}

/// As much of an error as is kept.
pub(crate) fn shortened(error: &str) -> String {
    error.chars().take(LONGEST_ERROR).collect()
}

fn kept(error: &str) -> Value {
    shortened(error).into()
}

pub(crate) async fn release(database: &mut Database, job: &Claimed, delay: Duration, error: &str) -> Result<()> {
    let changes = vec![
        ("available_at", after(delay).into()),
        ("reserved_until", Value::Null),
        ("reservation", Value::Null),
        ("error", kept(error)),
    ];
    held(job).update(database, changes).await.map(drop)
}

pub(crate) async fn fail(database: &mut Database, job: &Claimed, error: &str) -> Result<()> {
    let changes = vec![
        ("failed_at", now().into()),
        ("reserved_until", Value::Null),
        ("reservation", Value::Null),
        ("error", kept(error)),
    ];
    held(job).update(database, changes).await.map(drop)
}

pub(crate) async fn counts(database: &mut Database) -> Result<Vec<Count>> {
    let rows = Query::table(TABLE)
        .select(&["queue"])
        .aggregate(Aggregate::count(), "total")
        .aggregate(Aggregate::count_of("reserved_until"), "running")
        .aggregate(Aggregate::count_of("failed_at"), "failed")
        .group_by(&["queue"])
        .order_by("queue")
        .get(database)
        .await?;
    rows.iter()
        .map(|row| {
            let (running, failed) = (row.int("running")?, row.int("failed")?);
            Ok(Count {
                queue: row.text("queue")?.to_owned(),
                waiting: row.int("total")? - running - failed,
                running,
                failed,
            })
        })
        .collect()
}

pub(crate) async fn failed(database: &mut Database, limit: u64) -> Result<Vec<Failed>> {
    Query::table(TABLE)
        .select(&[
            "id",
            "queue",
            "name",
            "attempts",
            "failed_at",
            "error",
            "correlation_id",
        ])
        .filter_not_null("failed_at")
        .order_by_desc("failed_at")
        .order_by_desc("id")
        .limit(limit)
        .get_as(database)
        .await
}

fn given_up(id: Option<i64>) -> Query {
    let query = Query::table(TABLE).filter_not_null("failed_at");
    match id {
        Some(id) => query.filter("id", "=", id),
        None => query,
    }
}

pub(crate) async fn retry(database: &mut Database, id: Option<i64>) -> Result<u64> {
    let changes = vec![
        ("failed_at", Value::Null),
        ("attempts", 0.into()),
        ("available_at", now().into()),
        ("error", Value::Null),
    ];
    given_up(id).update(database, changes).await
}

pub(crate) async fn forget(database: &mut Database, id: i64) -> Result<bool> {
    Ok(given_up(Some(id)).delete(database).await? > 0)
}
