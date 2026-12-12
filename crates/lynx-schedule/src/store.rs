//! The `schedule_locks` table: one row for each task that has run. `owner` says
//! who is running it and until when that is believed; `last_minute` is the
//! latest minute somebody took it for.

use std::time::Duration;

use lynx_core::{Error, Result};
use lynx_database::{Database, Query, Value};
use lynx_migration::Migration;

const TABLE: &str = "schedule_locks";

pub const MIGRATION_NAME: &str = "2026_12_06_000000_create_schedule_locks";

pub const MIGRATION: Migration = Migration::new(|tables| {
    tables.create(TABLE, |t| {
        t.string("task").unique();
        t.string("owner").nullable();
        t.big_integer("locked_until");
        t.big_integer("last_minute");
    });
})
.reversible(|tables| tables.drop(TABLE));

/// What a runner wants before it starts a task.
pub(crate) struct Want<'a> {
    pub task: &'a str,
    /// Seconds since 1970.
    pub now: i64,
    /// The minute this run is for. None when forced: the clock is not asked.
    pub minute: Option<i64>,
    /// How long to hold the task. None lets it run beside itself.
    pub lock: Option<Duration>,
}

pub(crate) enum Claim {
    /// Run it. With a lock, the owner to release afterwards.
    Taken(Option<String>),
    AlreadyRan,
    /// Locked until then.
    Running(i64),
}

fn row(task: &str) -> Query {
    Query::table(TABLE).filter("task", "=", task)
}

async fn ensure(database: &mut Database, task: &str) -> Result<()> {
    if row(task).count(database).await? > 0 {
        return Ok(());
    }
    let values = vec![
        ("task", task.into()),
        ("locked_until", 0.into()),
        ("last_minute", 0.into()),
    ];
    match Query::table(TABLE).insert(database, values).await {
        Ok(_) => Ok(()),
        // Another runner may have written it first.
        Err(_) if row(task).count(database).await? > 0 => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn owner() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Takes a task. It is one `UPDATE` that only succeeds if nobody has, so of two
/// runners one gets it.
pub(crate) async fn claim(database: &mut Database, want: &Want<'_>) -> Result<Claim> {
    ensure(database, want.task).await?;
    let mut free = row(want.task);
    let mut changes: Vec<(&str, Value)> = Vec::new();
    if let Some(minute) = want.minute {
        free = free.filter("last_minute", "<", minute);
        changes.push(("last_minute", minute.into()));
    }
    let mine = match want.lock {
        Some(hold) => {
            let now = want.now;
            free = free.filter_any(|any| any.filter_null("owner").filter("locked_until", "<=", now));
            let mine = owner()?;
            let seconds = i64::try_from(hold.as_secs()).unwrap_or(i64::MAX);
            changes.push(("owner", mine.clone().into()));
            changes.push(("locked_until", now.saturating_add(seconds).into()));
            Some(mine)
        }
        None => None,
    };
    // Forced and unlocked: there is nothing to write.
    if changes.is_empty() || free.update(database, changes).await? == 1 {
        return Ok(Claim::Taken(mine));
    }
    let rows = row(want.task)
        .select(&["last_minute", "locked_until"])
        .get(database)
        .await?;
    let found = rows
        .first()
        .ok_or_else(|| Error::internal("a schedule's lock row vanished"))?;
    match want.minute {
        Some(minute) if found.int("last_minute")? >= minute => Ok(Claim::AlreadyRan),
        _ => Ok(Claim::Running(found.int("locked_until")?)),
    }
}

fn unlocked() -> Vec<(&'static str, Value)> {
    vec![("owner", Value::Null), ("locked_until", 0.into())]
}

/// Gives a task back, unless the lock lapsed and somebody else has it by now.
pub(crate) async fn release(database: &mut Database, task: &str, owner: &str) -> Result<()> {
    let mine = row(task).filter("owner", "=", owner);
    mine.update(database, unlocked()).await.map(drop)
}

/// Whether there was a lock to take away.
pub(crate) async fn unlock(database: &mut Database, task: &str) -> Result<bool> {
    let locked = row(task).filter_not_null("owner");
    Ok(locked.update(database, unlocked()).await? > 0)
}

/// The tasks locked at `now`.
pub(crate) async fn held(database: &mut Database, now: i64) -> Result<Vec<String>> {
    let rows = Query::table(TABLE)
        .select(&["task"])
        .filter_not_null("owner")
        .filter("locked_until", ">", now)
        .order_by("task")
        .get(database)
        .await?;
    rows.iter().map(|row| Ok(row.text("task")?.to_owned())).collect()
}
