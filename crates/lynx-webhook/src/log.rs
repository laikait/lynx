//! A log of the attempts to send each webhook, so that a subscriber can be shown
//! what was sent to their address and what it answered.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use lynx_core::Result;
use lynx_database::{Connections, Database, Query, Value};
use lynx_migration::Migration;
use serde::{Deserialize, Serialize};

pub const ATTEMPTS_TABLE: &str = "webhook_attempts";
pub const ATTEMPTS_MIGRATION_NAME: &str = "2026_12_10_000100_create_webhook_attempts";

pub const ATTEMPTS_MIGRATION: Migration = Migration::new(|tables| {
    tables.create(ATTEMPTS_TABLE, |t| {
        t.id();
        t.string("message_id").index();
        t.string("endpoint_key").nullable();
        t.string("event");
        t.string("host");
        t.big_integer("attempt");
        t.big_integer("attempted_at").index();
        t.big_integer("status").nullable();
        t.string("outcome");
        t.text("error").nullable();
        t.big_integer("milliseconds");
        t.index(&["endpoint_key", "attempted_at"]);
    });
})
.reversible(|tables| tables.drop(ATTEMPTS_TABLE));

const PRUNE_EVERY: i64 = 3600;
const LONGEST_ERROR: usize = 500;
const COLUMNS: &[&str] = &[
    "message_id",
    "endpoint_key",
    "event",
    "host",
    "attempt",
    "attempted_at",
    "status",
    "outcome",
    "error",
    "milliseconds",
];

/// How an attempt ended.
pub mod outcome {
    /// A 2xx answer.
    pub const DELIVERED: &str = "delivered";
    /// No answer, a 5xx, a 408 or a 429: the queue tries again while it has tries.
    pub const FAILED: &str = "failed";
    /// Any other answer of 400 or more: not sent again.
    pub const REFUSED: &str = "refused";
}

/// One attempt to send one webhook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    /// The message's `webhook-id`, the same on every attempt.
    pub message_id: String,
    /// The [`crate::Endpoint`]'s `key`, if it was given one.
    pub endpoint_key: Option<String>,
    /// The event's type, such as `invoice.paid`.
    pub event: String,
    /// The receiver's host. Never the path or query, which can hold a key.
    pub host: String,
    /// 1 for the first attempt at a message, then 2...
    pub attempt: i64,
    /// Unix seconds.
    pub attempted_at: i64,
    /// What the receiver answered, if it did.
    pub status: Option<i64>,
    /// One of [`outcome`]'s.
    pub outcome: String,
    /// Why there was no answer: no address, no connection, too slow.
    pub error: Option<String>,
    pub milliseconds: i64,
}

/// Where attempts are kept, and read back. Take `Arc<WebhookLog>`.
pub struct WebhookLog {
    connections: Arc<Connections>,
    keep_days: u32,
    pruned_at: AtomicI64,
}

impl WebhookLog {
    /// Attempts older than `keep_days` are deleted, at most once an hour as new
    /// ones are written; 0 keeps them.
    pub fn new(connections: Arc<Connections>, keep_days: u32) -> Self {
        Self {
            connections,
            keep_days,
            pruned_at: AtomicI64::new(0),
        }
    }

    fn db(&self) -> Result<Database> {
        self.connections.get(None)
    }

    /// Writes an attempt; its `attempt` is worked out from those before it.
    pub(crate) async fn record(&self, mut attempt: Attempt) -> Result<()> {
        let mut db = self.db()?;
        let before = Query::table(ATTEMPTS_TABLE)
            .filter("message_id", "=", attempt.message_id.as_str())
            .count(&mut db)
            .await?;
        attempt.attempt = i64::try_from(before).unwrap_or(i64::MAX - 1) + 1;
        if let Some(error) = &mut attempt.error
            && error.len() > LONGEST_ERROR
        {
            let mut end = LONGEST_ERROR;
            while !error.is_char_boundary(end) {
                end -= 1;
            }
            error.truncate(end);
        }
        let now = attempt.attempted_at;
        Query::table(ATTEMPTS_TABLE)
            .insert(
                &mut db,
                vec![
                    ("message_id", attempt.message_id.into()),
                    ("endpoint_key", attempt.endpoint_key.map_or(Value::Null, Into::into)),
                    ("event", attempt.event.into()),
                    ("host", attempt.host.into()),
                    ("attempt", attempt.attempt.into()),
                    ("attempted_at", attempt.attempted_at.into()),
                    ("status", attempt.status.map_or(Value::Null, Into::into)),
                    ("outcome", attempt.outcome.into()),
                    ("error", attempt.error.map_or(Value::Null, Into::into)),
                    ("milliseconds", attempt.milliseconds.into()),
                ],
            )
            .await?;
        let last = self.pruned_at.load(Ordering::Relaxed);
        if self.keep_days > 0
            && now - last >= PRUNE_EVERY
            && self
                .pruned_at
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.prune(now).await?;
        }
        Ok(())
    }

    /// Deletes the attempts older than the days kept, counted back from `now`
    /// (Unix seconds). How many went.
    pub async fn prune(&self, now: i64) -> Result<u64> {
        if self.keep_days == 0 {
            return Ok(0);
        }
        Query::table(ATTEMPTS_TABLE)
            .filter("attempted_at", "<", now - i64::from(self.keep_days) * 86_400)
            .delete(&mut self.db()?)
            .await
    }

    /// The attempts to the endpoint with this key, newest first, at most
    /// `limit` (up to 1000). What to show a subscriber.
    pub async fn for_endpoint(&self, key: &str, limit: u64) -> Result<Vec<Attempt>> {
        Query::table(ATTEMPTS_TABLE)
            .select(COLUMNS)
            .filter("endpoint_key", "=", key)
            .order_by_desc("attempted_at")
            .order_by_desc("id")
            .limit(limit.clamp(1, 1000))
            .get_as(&mut self.db()?)
            .await
    }

    /// The latest attempts to any endpoint, newest first, at most `limit` (up
    /// to 1000); only those that ended as `outcome` when one is given. What an
    /// operator looks at first.
    pub async fn recent(&self, outcome: Option<&str>, limit: u64) -> Result<Vec<Attempt>> {
        let mut query = Query::table(ATTEMPTS_TABLE).select(COLUMNS);
        if let Some(outcome) = outcome {
            query = query.filter("outcome", "=", outcome);
        }
        query
            .order_by_desc("attempted_at")
            .order_by_desc("id")
            .limit(limit.clamp(1, 1000))
            .get_as(&mut self.db()?)
            .await
    }

    /// Every attempt at one message, oldest first.
    pub async fn for_message(&self, message_id: &str) -> Result<Vec<Attempt>> {
        Query::table(ATTEMPTS_TABLE)
            .select(COLUMNS)
            .filter("message_id", "=", message_id)
            .order_by("id")
            .limit(1000)
            .get_as(&mut self.db()?)
            .await
    }
}
