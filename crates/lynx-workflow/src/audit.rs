//! Who changed what, written in the transaction of the change.

use std::time::{SystemTime, UNIX_EPOCH};

use lynx_core::{Config, Error, Result};
use lynx_database::{Connections, Executor, Query, Transaction};
use serde::Deserialize;
use serde_json::Value;

pub(crate) const TABLE: &str = "audit_history";
const LONGEST: u64 = 1000;

/// One thing that happened to a record.
#[derive(Debug, Clone, Deserialize)]
pub struct Entry {
    pub reference: String,
    pub actor: String,
    pub action: String,
    pub entity: String,
    pub entity_id: String,
    /// Seconds since 1970.
    pub occurred_at: i64,
    before_data: String,
    after_data: String,
}

impl Entry {
    /// The record as it was, with secrets hidden. `null` if the change made it.
    pub fn before(&self) -> Value {
        serde_json::from_str(&self.before_data).unwrap_or(Value::Null)
    }

    /// The record as it became, with secrets hidden. `null` if the change deleted it.
    pub fn after(&self) -> Value {
        serde_json::from_str(&self.after_data).unwrap_or(Value::Null)
    }
}

/// What happened to a record. `before` is `null` for a change that created it and
/// `after` for one that deleted it.
pub struct Change {
    actor: String,
    action: String,
    entity: String,
    entity_id: String,
    before: Value,
    after: Value,
}

impl Change {
    pub fn new(actor: &str, action: &str, entity: &str, entity_id: impl ToString) -> Self {
        Self {
            actor: actor.to_owned(),
            action: action.to_owned(),
            entity: entity.to_owned(),
            entity_id: entity_id.to_string(),
            before: Value::Null,
            after: Value::Null,
        }
    }

    /// The record as it was.
    pub fn before(mut self, value: Value) -> Self {
        self.before = value;
        self
    }

    /// The record as it became.
    pub fn after(mut self, value: Value) -> Self {
        self.after = value;
        self
    }
}

/// The audit trail. Fields whose names look like secrets are never kept, by the
/// rules of the log (`logging.redact` names more).
pub struct Audit {
    redact: Vec<String>,
    connection: Option<String>,
}

pub(crate) fn cutoff(days: u64) -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    i64::try_from(now.saturating_sub(days.saturating_mul(86_400))).unwrap_or(i64::MAX)
}

fn reference() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

impl Audit {
    pub fn from_config(config: &Config) -> Self {
        Self {
            redact: config
                .strings("logging.redact")
                .into_iter()
                .map(|word| word.to_ascii_lowercase())
                .filter(|word| !word.is_empty())
                .collect(),
            connection: config
                .str("audit.connection")
                .filter(|c| !c.is_empty())
                .map(str::to_owned),
        }
    }

    /// Deletes entries older than `days`, from `audit.connection` (the default
    /// one if unset), which should be the connection the changes are written on.
    pub async fn prune(&self, connections: &Connections, days: u64) -> Result<u64> {
        let mut db = connections.get(self.connection.as_deref())?;
        Query::table(TABLE)
            .filter("occurred_at", "<", cutoff(days))
            .delete(&mut db)
            .await
    }

    /// Writes an entry as a part of `tx`, so that it exists if the change commits
    /// and not if it rolls back. Returns the entry's reference.
    pub async fn record(&self, tx: &mut Transaction, change: Change) -> Result<String> {
        let reference = reference()?;
        let safe = |value: Value| {
            let value = lynx_log::made_safe(value, &self.redact);
            serde_json::to_string(&value).map_err(Error::internal)
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let row = vec![
            ("reference", reference.as_str().into()),
            ("actor", change.actor.into()),
            ("action", change.action.into()),
            ("entity", change.entity.into()),
            ("entity_id", change.entity_id.into()),
            ("occurred_at", i64::try_from(now).unwrap_or(i64::MAX).into()),
            ("before_data", safe(change.before)?.into()),
            ("after_data", safe(change.after)?.into()),
        ];
        Query::table(TABLE).insert(tx, row).await?;
        Ok(reference)
    }

    /// The latest entries about one record, newest first. At most 1000.
    pub async fn history(
        &self,
        on: &mut dyn Executor,
        entity: &str,
        entity_id: impl ToString,
        limit: u64,
    ) -> Result<Vec<Entry>> {
        Query::table(TABLE)
            .filter("entity", "=", entity)
            .filter("entity_id", "=", entity_id.to_string())
            .order_by_desc("occurred_at")
            .order_by_desc("id")
            .limit(limit.clamp(1, LONGEST))
            .get_as(on)
            .await
    }
}
