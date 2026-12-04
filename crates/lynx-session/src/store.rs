//! The `sessions` table. `id` is the SHA-256 of the id in the cookie. A row with a
//! `successor` is a pointer left by `regenerate`; `successor` is the one live id
//! stored in the clear, as in LPHP.

use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use lynx_core::{Error, Result};
use lynx_database::{Executor, Query, Value};
use lynx_migration::Migration;
use serde::{Deserialize, Serialize};
use serde_json::Map;
use sha2::{Digest, Sha256};

use crate::Sessions;
use crate::session::{Change, Session, State};

const TABLE: &str = "sessions";

pub const MIGRATION_NAME: &str = "2026_12_03_000000_create_sessions";

pub const MIGRATION: Migration = Migration::new(|tables| {
    tables.create(TABLE, |t| {
        t.string("id").unique();
        t.text("payload");
        t.string("successor").nullable();
        t.big_integer("created_at");
        t.big_integer("touched_at").index();
    });
})
.reversible(|tables| tables.drop(TABLE));

/// What the browser must be told after a save.
pub(crate) enum Browser {
    Keep,
    Send(String),
    Remove,
}

#[derive(Default, Serialize, Deserialize)]
struct Payload {
    data: Map<String, serde_json::Value>,
    /// Keys to drop after the next request that opens the session.
    flash: BTreeSet<String>,
}

struct Record {
    payload: String,
    successor: Option<String>,
    created_at: i64,
    touched_at: i64,
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn new_id() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(hex(&bytes))
}

fn hashed(id: &str) -> String {
    hex(&Sha256::digest(id.as_bytes()))
}

// Anything else did not come from `new_id` and is not worth a query.
fn is_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

async fn find(on: &mut dyn Executor, id: &str) -> Result<Option<Record>> {
    // Named, as every request with a session runs this: see `Model::COLUMNS`.
    let query = Query::table(TABLE).select(&["payload", "successor", "created_at", "touched_at"]);
    let Some(row) = query.filter("id", "=", hashed(id)).first(on).await? else {
        return Ok(None);
    };
    Ok(Some(Record {
        payload: row.text("payload")?.to_owned(),
        successor: match row.get("successor")? {
            Value::Text(successor) => Some(successor.clone()),
            _ => None,
        },
        created_at: row.int("created_at")?,
        touched_at: row.int("touched_at")?,
    }))
}

// Writes the row's own id back, which changes nothing but takes the write lock
// before anything is read. False if there is no such row.
async fn lock(on: &mut dyn Executor, id: &str) -> Result<bool> {
    let sql = "UPDATE \"sessions\" SET \"id\" = \"id\" WHERE \"id\" = ?";
    Ok(on.execute(sql, vec![hashed(id).into()]).await? > 0)
}

async fn insert(on: &mut dyn Executor, id: &str, payload: String, created_at: i64) -> Result<()> {
    let row = vec![
        ("id", hashed(id).into()),
        ("payload", payload.into()),
        ("created_at", created_at.into()),
        ("touched_at", now().into()),
    ];
    Query::table(TABLE).insert(on, row).await.map(drop)
}

async fn delete(on: &mut dyn Executor, id: &str) -> Result<()> {
    Query::table(TABLE)
        .filter("id", "=", hashed(id))
        .delete(on)
        .await
        .map(drop)
}

fn apply(stored: &mut Payload, state: &State) {
    if state.cleared {
        *stored = Payload::default();
    }
    for key in &state.expiring {
        // Only if nobody has since written it afresh.
        if stored.flash.remove(key) {
            stored.data.remove(key);
        }
    }
    for change in &state.changes {
        match change {
            Change::Set(key, value) => {
                stored.flash.remove(key);
                stored.data.insert(key.clone(), value.clone());
            }
            Change::Forget(key) => {
                stored.flash.remove(key);
                stored.data.remove(key);
            }
        }
    }
    stored.flash.extend(state.flashing.iter().cloned());
}

fn encode(payload: &Payload) -> Result<String> {
    serde_json::to_string(payload).map_err(Error::internal)
}

// A payload that cannot be read is an empty session, not a failed request.
fn decode(payload: &str) -> Payload {
    serde_json::from_str(payload).unwrap_or_default()
}

impl Sessions {
    fn expired(&self, record: &Record) -> bool {
        let now = now();
        now.saturating_sub(record.touched_at) >= self.idle
            || (self.absolute > 0 && now.saturating_sub(record.created_at) >= self.absolute)
    }

    pub(crate) async fn read(&self, cookie: Option<&str>) -> Result<Session> {
        let Some(id) = cookie.filter(|id| is_id(id)) else {
            return Ok(Session::new(State::default()));
        };
        let mut database = self.database()?;
        let mut id = id.to_owned();
        let mut record = find(&mut database, &id).await?;
        let mut resend = false;

        // A pointer is followed once: never to another pointer.
        if let Some((successor, since)) = record.as_ref().and_then(|r| Some((r.successor.clone()?, r.touched_at))) {
            record = None;
            if now().saturating_sub(since) < self.grace {
                record = find(&mut database, &successor).await?.filter(|r| r.successor.is_none());
                id = successor;
                resend = true;
            }
        }

        let Some(record) = record.filter(|r| !self.expired(r)) else {
            return Ok(Session::new(State::default()));
        };
        let payload = decode(&record.payload);
        Ok(Session::new(State {
            id: Some(id),
            data: payload.data,
            expiring: payload.flash,
            resend,
            ..State::default()
        }))
    }

    pub(crate) async fn write(&self, session: &Session) -> Result<Browser> {
        let state = session.state().clone();
        let database = self.database()?;

        if let Some(id) = state.id.as_deref().filter(|_| !state.invalidated) {
            return self.update(id, &state).await;
        }

        // A new session, or one that has just been thrown away.
        if let Some(id) = &state.id {
            self.destroy(id).await?;
        }
        let mut payload = Payload::default();
        apply(&mut payload, &state);
        if payload.data.is_empty() {
            return Ok(if state.invalidated {
                Browser::Remove
            } else {
                Browser::Keep
            });
        }
        let id = new_id()?;
        insert(&mut database.clone(), &id, encode(&payload)?, now()).await?;
        Ok(Browser::Send(id))
    }

    // Deletes a session and whatever it was renamed to: a request that
    // regenerated meanwhile must not leave it alive under the new id.
    async fn destroy(&self, id: &str) -> Result<()> {
        let mut transaction = self.database()?.begin().await?;
        let mut next = Some(id.to_owned());
        while let Some(id) = next.take() {
            if lock(&mut transaction, &id).await? {
                next = find(&mut transaction, &id).await?.and_then(|r| r.successor);
                delete(&mut transaction, &id).await?;
            }
        }
        transaction.commit().await
    }

    // Reads and writes one record under a lock, applying only what changed.
    async fn update(&self, id: &str, state: &State) -> Result<Browser> {
        let mut transaction = self.database()?.begin().await?;
        let mut id = id.to_owned();
        let mut followed = false;
        let record = loop {
            // Gone means another request logged out: do not bring it back.
            if !lock(&mut transaction, &id).await? {
                return Ok(Browser::Keep);
            }
            let Some(record) = find(&mut transaction, &id).await? else {
                return Ok(Browser::Keep);
            };
            match &record.successor {
                None => break record,
                // Another request regenerated meanwhile; its response carries the new id.
                Some(successor) if !followed => {
                    id = successor.clone();
                    followed = true;
                }
                Some(_) => return Ok(Browser::Keep),
            }
        };

        let mut payload = decode(&record.payload);
        apply(&mut payload, state);
        let payload = encode(&payload)?;
        let this = || Query::table(TABLE).filter("id", "=", hashed(&id));

        // A change of privilege gets a new id even if another request has just
        // regenerated; a plain `regenerate` has then already happened.
        let renew = state.renew.filter(|followable| !followed || !*followable);
        let browser = match renew {
            None => {
                let changes = vec![("payload", payload.into()), ("touched_at", now().into())];
                this().update(&mut transaction, changes).await?;
                // A cookie with a lifetime is renewed while the session is in use.
                if !followed && (state.resend || self.cookie.max_age.is_some()) {
                    Browser::Send(id.clone())
                } else {
                    Browser::Keep
                }
            }
            Some(followable) => {
                let new = new_id()?;
                // A change of privilege, such as a login, starts a new lifetime.
                let created_at = if followable { record.created_at } else { now() };
                insert(&mut transaction, &new, payload, created_at).await?;
                // The pointer is left even with no grace period, for `destroy`.
                if followable {
                    let pointer = vec![
                        ("payload", "".into()),
                        ("successor", new.clone().into()),
                        ("touched_at", now().into()),
                    ];
                    this().update(&mut transaction, pointer).await?;
                } else {
                    delete(&mut transaction, &id).await?;
                }
                Browser::Send(new)
            }
        };
        transaction.commit().await?;
        Ok(browser)
    }

    /// Deletes what is past its lifetime. Expiry is decided on read, so running
    /// this late costs disk space, not correctness.
    pub async fn sweep(&self) -> Result<u64> {
        let mut database = self.database()?;
        let idle = Query::table(TABLE).filter("touched_at", "<=", now().saturating_sub(self.idle));
        let mut swept = idle.delete(&mut database).await?;
        if self.absolute > 0 {
            let old = Query::table(TABLE).filter("created_at", "<=", now().saturating_sub(self.absolute));
            swept += old.delete(&mut database).await?;
        }
        Ok(swept)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lynx_core::Config;
    use lynx_database::Connections;
    use lynx_migration::{Migrator, Owned};

    use super::*;

    fn file(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("lynx_session_{name}-{}.db", std::process::id()))
    }

    // The URLs to test against, each an empty database of its own: always a
    // SQLite file, so that several connections really do contend, a schema of
    // the PostgreSQL database `LYNX_TEST_POSTGRES_URL` names, and a database on
    // the server `LYNX_TEST_MYSQL_URL` names, where they name one.
    async fn databases(name: &str) -> Vec<String> {
        let file = file(name);
        let name = format!("lynx_session_{name}");
        let _ = std::fs::remove_file(&file);
        let mut urls = vec![format!("sqlite://{}", file.display().to_string().replace('\\', "/"))];
        if let Ok(server) = std::env::var("LYNX_TEST_POSTGRES_URL") {
            let mut database = lynx_database::Database::open(&server, 1).unwrap();
            for statement in [
                format!("DROP SCHEMA IF EXISTS {name} CASCADE"),
                format!("CREATE SCHEMA {name}"),
            ] {
                database.execute(&statement, Vec::new()).await.unwrap();
            }
            let join = if server.contains('?') { '&' } else { '?' };
            urls.push(format!("{server}{join}options[search_path]={name}"));
        }
        if let Ok(server) = std::env::var("LYNX_TEST_MYSQL_URL") {
            urls.push(mysql(&server, &name).await);
        }
        urls
    }

    // An emptied database of the name on the MySQL or MariaDB server whose URL is
    // given, and its URL.
    async fn mysql(server: &str, name: &str) -> String {
        let mut database = lynx_database::Database::open(server, 1).unwrap();
        for statement in [
            format!("DROP DATABASE IF EXISTS {name}"),
            format!("CREATE DATABASE {name}"),
        ] {
            database.execute(&statement, Vec::new()).await.unwrap();
        }
        // mysql://user:password@host:port/database?options
        let (address, options) = server.split_at(server.find('?').unwrap_or(server.len()));
        let host = address.find("//").unwrap() + 2;
        let path = address[host..].find('/').map_or(address.len(), |at| host + at);
        format!("{}/{name}{options}", &address[..path])
    }

    async fn sessions(url: &str, grace: u64) -> Arc<Sessions> {
        let mut config = Config::default();
        config.set("session.grace", grace);
        config.set("database.connections.default.url", url);
        let connections = Arc::new(Connections::from_config(&config));
        let migration = [Owned {
            module: "Engine",
            name: MIGRATION_NAME,
            item: MIGRATION,
        }];
        Migrator::new(connections.get(None).unwrap(), &migration)
            .migrate()
            .await
            .unwrap();
        Arc::new(Sessions::from_config(&config, connections).unwrap())
    }

    async fn stored(sessions: &Sessions, id: &str) -> Map<String, serde_json::Value> {
        sessions.read(Some(id)).await.unwrap().state().data.clone()
    }

    async fn start(sessions: &Sessions) -> String {
        let session = sessions.read(None).await.unwrap();
        session.set("a", 1).unwrap();
        match sessions.write(&session).await.unwrap() {
            Browser::Send(id) => id,
            _ => panic!("a new session sends its id"),
        }
    }

    #[tokio::test]
    async fn logging_out_ends_a_session_another_request_has_renamed() {
        for grace in [30, 0] {
            for url in databases(&format!("logout{grace}")).await {
                logging_out_of_a_renamed_session(&url, grace).await;
            }
            let _ = std::fs::remove_file(file(&format!("logout{grace}")));
        }
    }

    async fn logging_out_of_a_renamed_session(url: &str, grace: u64) {
        let sessions = sessions(url, grace).await;
        let id = start(&sessions).await;

        // Both requests opened the session before either saved, and it is
        // renamed twice before the logout is saved.
        let logging_out = sessions.read(Some(&id)).await.unwrap();
        let mut latest = id.clone();
        for _ in 0..2 {
            let renaming = sessions.read(Some(&latest)).await.unwrap();
            renaming.regenerate();
            let Browser::Send(renamed) = sessions.write(&renaming).await.unwrap() else {
                panic!("regenerating sends the new id");
            };
            latest = renamed;
        }
        logging_out.invalidate();
        sessions.write(&logging_out).await.unwrap();

        assert!(stored(&sessions, &latest).await.is_empty(), "grace {grace} on {url}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_connections_lose_no_write_and_a_login_always_gets_a_new_id() {
        for url in databases("parallel").await {
            parallel_writes(&url).await;
        }
        let _ = std::fs::remove_file(file("parallel"));
    }

    async fn parallel_writes(url: &str) {
        let sessions = sessions(url, 30).await;
        let id = start(&sessions).await;

        let writers: Vec<_> = (0..20)
            .map(|n| {
                let (sessions, id) = (sessions.clone(), id.clone());
                tokio::spawn(async move {
                    let session = sessions.read(Some(&id)).await.unwrap();
                    session.set(&format!("k{n}"), n).unwrap();
                    sessions.write(&session).await.unwrap();
                })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap();
        }
        assert_eq!(stored(&sessions, &id).await.len(), 21);

        // Both requests opened the session before either saved.
        let regenerating = sessions.read(Some(&id)).await.unwrap();
        let signing_in = sessions.read(Some(&id)).await.unwrap();
        regenerating.regenerate();
        signing_in.set("user", 7).unwrap();
        signing_in.regenerate_for_privilege_change();
        let Browser::Send(successor) = sessions.write(&regenerating).await.unwrap() else {
            panic!("regenerating sends the new id");
        };
        let Browser::Send(signed_in) = sessions.write(&signing_in).await.unwrap() else {
            panic!("signing in sends a new id");
        };

        assert_ne!(signed_in, successor);
        assert_eq!(stored(&sessions, &signed_in).await["user"], 7);
        assert!(stored(&sessions, &successor).await.is_empty());
        assert!(stored(&sessions, &id).await.is_empty());
    }
}
