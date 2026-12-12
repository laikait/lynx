//! A webhook delivery is handed to the queue once, however often it is sent.
//!
//! `Webhooks::receive` remembers deliveries in the cache, which can lose them: a
//! flushed cache lets a replay through, and a crash between remembering a delivery
//! and queuing its job loses it. The inbox keeps them in the database instead, in
//! the transaction that queues the job.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lynx_core::{RequestContext, Result};
use lynx_database::{Query, Value};
use lynx_queue::{Job, Queue};
use lynx_webhook::Delivery;
use sha2::{Digest, Sha256};

pub(crate) const TABLE: &str = "webhook_inbox";

pub struct Inbox {
    queue: Arc<Queue>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Inbox {
    pub fn new(queue: Arc<Queue>) -> Self {
        Self { queue }
    }

    /// Forgets deliveries received more than `days` ago. A sender that repeats a
    /// delivery later than that would have it handled again, so keep this longer
    /// than its retries last.
    pub async fn prune(&self, days: u64) -> Result<u64> {
        Query::table(TABLE)
            .filter("received_at", "<", crate::audit::cutoff(days))
            .delete(&mut self.queue.database()?)
            .await
    }

    /// Queues `job` for a delivery that `Webhooks::verify` accepted, unless this
    /// delivery was accepted before. `true` for a new one; `false` for a duplicate,
    /// which should be answered 200 and nothing more.
    ///
    /// The delivery and its job are written together, so one is never kept without
    /// the other. With the `sync` queue there is no table to write the job to: the
    /// delivery is claimed and committed, the job runs, and if it fails the claim
    /// is let go so that the sender's retry is a new delivery.
    pub async fn accept<J: Job>(&self, ctx: &RequestContext, delivery: &Delivery, job: &J) -> Result<bool> {
        let id = hex(&Sha256::digest(delivery.key().as_bytes()));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let row = vec![
            ("id", id.as_str().into()),
            ("source", delivery.source.as_str().into()),
            ("received_at", Value::Int(i64::try_from(now).unwrap_or(i64::MAX))),
        ];
        let mut db = self.queue.database()?;
        let mut tx = db.begin().await?;
        if !tx.insert_unique(TABLE, row).await? {
            return Ok(false);
        }
        if self.queue.transactional() {
            self.queue.push_in(ctx, &mut tx, job).await?;
            tx.commit().await?;
            return Ok(true);
        }
        tx.commit().await?;
        if let Err(error) = self.queue.push(ctx, job).await {
            // Let it go, or the sender's retry would be taken for a duplicate.
            if let Err(release) = Query::table(TABLE).filter("id", "=", id.as_str()).delete(&mut db).await {
                tracing::error!(error = %release, "a webhook delivery could not be let go");
            }
            return Err(error);
        }
        Ok(true)
    }
}
