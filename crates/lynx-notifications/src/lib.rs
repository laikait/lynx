//! Private in-app notifications with an unread count. A notice is written for
//! one account, and only that account lists, reads and marks it. Any module sends
//! one with [`Notifications::send`], or [`Notifications::send_in`] inside its own
//! transaction; the engine serves the inbox under `notifications.path`.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lynx_auth::Identity;
use lynx_core::{Config, Error, Result};
use lynx_database::{Connections, Database, Query, Transaction, Value};
use lynx_migration::Migration;
use lynx_routing::Urls;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

mod http;

pub use http::routes;

pub const TABLE: &str = "notifications";

pub const MIGRATION_NAME: &str = "2026_12_07_000200_create_notifications";

pub const MIGRATION: Migration = Migration::new(|tables| {
    tables.create(TABLE, |t| {
        // 64 hex digits: random, or the hash of its recipient and `once` key.
        t.string("id").unique();
        // The SHA-256 of the recipient's account id.
        t.string("recipient_key");
        t.string("title");
        t.text("message");
        // A named route of this application and its parameters, as JSON.
        t.string("target_route").nullable();
        t.text("target_parameters");
        t.big_integer("created_at");
        t.big_integer("read_at").nullable();
        t.index(&["recipient_key", "created_at", "id"]);
        t.index(&["recipient_key", "read_at"]);
    });
})
.reversible(|tables| tables.drop(TABLE));
const LONGEST_TITLE: usize = 200;
const LONGEST_ROUTE: usize = 191;
const LONGEST_MESSAGE: usize = 65_535;

/// A notice to send: who to, what it says, and optionally where it leads.
#[derive(Clone, Debug)]
pub struct Notice {
    recipient: String,
    title: String,
    message: String,
    route: Option<String>,
    parameters: Vec<(String, String)>,
    once: Option<String>,
}

impl Notice {
    /// For the account with id `recipient`.
    pub fn new(recipient: impl Into<String>, title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            recipient: recipient.into(),
            title: title.into(),
            message: message.into(),
            route: None,
            parameters: Vec::new(),
            once: None,
        }
    }

    /// Leads to the named route of this application. The address is made each
    /// time the notice is read, so it follows the route if its path changes.
    pub fn link(mut self, route: &str, parameters: &[(&str, &str)]) -> Self {
        self.route = Some(route.to_owned());
        self.parameters = parameters
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        self
    }

    /// Sent at most once per recipient for `key`: sending it again does nothing
    /// and gives the same id, so a retried job never notifies twice.
    pub fn once(mut self, key: impl Into<String>) -> Self {
        self.once = Some(key.into());
        self
    }
}

/// A notice as its recipient reads it.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Shown {
    pub id: String,
    pub title: String,
    pub message: String,
    /// A path on this site, or none when the route is gone.
    pub url: Option<String>,
    pub created_at: i64,
    pub read_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Page {
    pub notifications: Vec<Shown>,
    pub next_offset: Option<u64>,
}

#[derive(Deserialize)]
struct Stored {
    id: String,
    title: String,
    message: String,
    target_route: Option<String>,
    target_parameters: String,
    created_at: i64,
    read_at: Option<i64>,
}

pub struct Notifications {
    connections: Arc<Connections>,
    urls: Arc<Urls>,
    page_size: u64,
}

impl Notifications {
    pub fn new(connections: Arc<Connections>, urls: Arc<Urls>, config: &Config) -> Self {
        Self {
            connections,
            urls,
            page_size: config.u64("notifications.page_size", 20).clamp(1, 100),
        }
    }

    fn db(&self) -> Result<Database> {
        self.connections.get(None)
    }

    /// Sends a notice on its own. Its id.
    pub async fn send(&self, notice: Notice) -> Result<String> {
        let mut tx = self.db()?.begin().await?;
        let id = self.send_in(&mut tx, notice).await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Sends a notice with the rest of `tx`: it is kept only if `tx` commits.
    pub async fn send_in(&self, tx: &mut Transaction, notice: Notice) -> Result<String> {
        let title_length = notice.title.chars().count();
        if notice.recipient.is_empty() || notice.title.trim().is_empty() || title_length > LONGEST_TITLE {
            return Err(Error::internal(
                "a notification needs a recipient and a title of up to 200 characters",
            ));
        }
        if notice.message.len() > LONGEST_MESSAGE {
            return Err(Error::internal("a notification's message is at most 64 KiB"));
        }
        if let Some(route) = &notice.route {
            if route.is_empty() || route.len() > LONGEST_ROUTE {
                return Err(Error::internal(
                    "a notification links to a named route of up to 191 characters",
                ));
            }
            // A link that cannot be made now is a mistake of the sender's.
            self.urls.to(route, &pairs(&notice.parameters))?;
        }
        let recipient = recipient_key(&notice.recipient);
        let id = match &notice.once {
            // The key is fixed in length, so no two pairs make the same text.
            Some(key) => hex(&Sha256::digest(format!("{recipient}{key}"))),
            None => random_id()?,
        };
        let parameters: serde_json::Map<String, serde_json::Value> = notice
            .parameters
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v)))
            .collect();
        let row = vec![
            ("id", id.as_str().into()),
            ("recipient_key", recipient.into()),
            ("title", notice.title.into()),
            ("message", notice.message.into()),
            ("target_route", notice.route.map_or(Value::Null, Into::into)),
            (
                "target_parameters",
                serde_json::Value::Object(parameters).to_string().into(),
            ),
            ("created_at", now()?.into()),
        ];
        tx.insert_unique(TABLE, row).await?;
        Ok(id)
    }

    /// The newest first, a page at a time.
    pub async fn listing(&self, actor: &Identity, offset: u64) -> Result<Page> {
        let rows: Vec<Stored> = owned(actor)?
            .order_by_desc("created_at")
            .order_by_desc("id")
            .limit(self.page_size + 1)
            .offset(offset)
            .get_as(&mut self.db()?)
            .await?;
        let more = rows.len() as u64 > self.page_size;
        Ok(Page {
            notifications: rows
                .into_iter()
                .take(self.page_size as usize)
                .map(|row| self.present(row))
                .collect(),
            next_offset: more.then_some(offset + self.page_size),
        })
    }

    pub async fn show(&self, actor: &Identity, id: &str) -> Result<Shown> {
        let row: Stored = owned(actor)?
            .filter("id", "=", id)
            .first_as(&mut self.db()?)
            .await?
            .ok_or_else(Error::not_found)?;
        Ok(self.present(row))
    }

    pub async fn unread_count(&self, actor: &Identity) -> Result<u64> {
        owned(actor)?.filter_null("read_at").count(&mut self.db()?).await
    }

    /// Marks one read; reading it again changes nothing. Not found for anybody
    /// else's.
    pub async fn mark_read(&self, actor: &Identity, id: &str) -> Result<()> {
        let notice = owned(actor)?.filter("id", "=", id);
        let mut db = self.db()?;
        let updated = notice
            .clone()
            .filter_null("read_at")
            .update(&mut db, vec![("read_at", now()?.into())])
            .await?;
        if updated == 0 && !notice.exists(&mut db).await? {
            return Err(Error::not_found());
        }
        Ok(())
    }

    /// How many were unread.
    pub async fn mark_all_read(&self, actor: &Identity) -> Result<u64> {
        owned(actor)?
            .filter_null("read_at")
            .update(&mut self.db()?, vec![("read_at", now()?.into())])
            .await
    }

    pub fn page_size(&self) -> u64 {
        self.page_size
    }

    fn present(&self, row: Stored) -> Shown {
        Shown {
            url: self.target(row.target_route.as_deref(), &row.target_parameters),
            id: row.id,
            title: row.title,
            message: row.message,
            created_at: row.created_at,
            read_at: row.read_at,
        }
    }

    // Only ever a path of this site: whatever was stored, a notice never sends
    // anybody elsewhere.
    fn target(&self, route: Option<&str>, stored: &str) -> Option<String> {
        let parameters: serde_json::Map<String, serde_json::Value> = serde_json::from_str(stored).ok()?;
        let mut values = Vec::with_capacity(parameters.len());
        for (key, value) in &parameters {
            values.push((key.as_str(), value.as_str()?));
        }
        let url = self.urls.to(route?, &values).ok()?;
        (url.starts_with('/') && !url.starts_with("//") && !url.contains('\\')).then_some(url)
    }
}

fn owned(actor: &Identity) -> Result<Query> {
    if actor.is_guest() {
        return Err(Error::http(401, "You need to be logged in."));
    }
    Ok(Query::table(TABLE).filter("recipient_key", "=", recipient_key(&actor.id)))
}

fn pairs(parameters: &[(String, String)]) -> Vec<(&str, &str)> {
    parameters.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

fn recipient_key(id: &str) -> String {
    hex(&Sha256::digest(id.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_id() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(hex(&bytes))
}

fn now() -> Result<i64> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(Error::internal)?
        .as_secs();
    i64::try_from(secs).map_err(Error::internal)
}
