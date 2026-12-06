use std::sync::Arc;

use lynx_core::{BoxFuture, Error, Hit, Result};
use lynx_database::{Connections, Database, Executor, Query, Value};
use lynx_migration::Migration;
use sha2::{Digest, Sha256};

use crate::store::{Store, now};

const TABLE: &str = "cache";

pub const MIGRATION_NAME: &str = "2026_12_06_000000_create_cache";

pub const MIGRATION: Migration = Migration::new(|tables| {
    tables.create(TABLE, |t| {
        // The SHA-256 of the key: any key fits, and a key is never read back.
        t.string("id").unique();
        t.string("namespace").default_value("").index();
        t.text("value");
        t.big_integer("expires_at").nullable().index();
    });
})
.reversible(|tables| tables.drop(TABLE));

/// In the `cache` table, so that every instance of the application sees it.
/// Values are encrypted when the application has a key.
pub struct DatabaseStore {
    connections: Arc<Connections>,
    connection: Option<String>,
}

fn id(key: &str) -> String {
    Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn namespace_of(key: &str) -> &str {
    key.split_once(':').map_or("", |(namespace, _)| namespace)
}

fn entry(id: &str) -> Query {
    Query::table(TABLE).filter("id", "=", id)
}

fn expires(ttl: Option<u64>) -> Value {
    match ttl {
        Some(seconds) => Value::Int(now().saturating_add(i64::try_from(seconds).unwrap_or(i64::MAX))),
        None => Value::Null,
    }
}

impl DatabaseStore {
    pub fn new(connections: Arc<Connections>, connection: Option<String>) -> Self {
        Self {
            connections,
            connection,
        }
    }

    fn database(&self) -> Result<Database> {
        self.connections.get(self.connection.as_deref())
    }

    // What goes in the column. Bound to the row, so that a value copied to
    // another row does not open there.
    fn seal(db: &Database, id: &str, value: &str) -> Result<String> {
        match db.cipher() {
            Some(cipher) => cipher.seal(value, &format!("cache.{id}")),
            None => Ok(value.to_owned()),
        }
    }

    fn open(db: &Database, id: &str, stored: &str) -> Option<String> {
        match db.cipher() {
            Some(cipher) => cipher.open(stored, &format!("cache.{id}")),
            None => Some(stored.to_owned()),
        }
    }

    // The value in the row, if there is one that has not expired, as it is stored.
    async fn stored(db: &mut Database, id: &str) -> Result<Option<String>> {
        let Some(row) = entry(id).select(&["value", "expires_at"]).first(db).await? else {
            return Ok(None);
        };
        match row.get("expires_at")? {
            Value::Int(at) if *at <= now() => {
                entry(id).filter("expires_at", "<=", now()).delete(db).await?;
                Ok(None)
            }
            _ => Ok(Some(row.text("value")?.to_owned())),
        }
    }
}

impl Store for DatabaseStore {
    fn describe(&self) -> String {
        let connection = self.connection.as_deref().unwrap_or(self.connections.default_name());
        format!("database (table {TABLE} on {connection})")
    }

    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let mut db = self.database()?;
            let id = id(key);
            Ok(Self::stored(&mut db, &id)
                .await?
                .and_then(|stored| Self::open(&db, &id, &stored)))
        })
    }

    fn put<'a>(&'a self, key: &'a str, value: &'a str, ttl: Option<u64>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut db = self.database()?;
            let id = id(key);
            let row = vec![
                ("id", id.as_str().into()),
                ("namespace", namespace_of(key).into()),
                ("value", Self::seal(&db, &id, value)?.into()),
                ("expires_at", expires(ttl)),
            ];
            Query::table(TABLE)
                .upsert(&mut db, row, &["id"], &["namespace", "value", "expires_at"])
                .await?;
            Ok(())
        })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let mut db = self.database()?;
            let live = Self::stored(&mut db, &id(key)).await?.is_some();
            entry(&id(key)).delete(&mut db).await?;
            Ok(live)
        })
    }

    fn flush<'a>(&'a self, namespace: Option<&'a str>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut db = self.database()?;
            let query = match namespace {
                Some(namespace) => Query::table(TABLE).filter("namespace", "=", namespace),
                None => Query::table(TABLE).filter("id", "!=", ""),
            };
            query.delete(&mut db).await?;
            Ok(())
        })
    }

    fn add<'a>(&'a self, key: &'a str, value: &'a str, ttl: Option<u64>) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let mut db = self.database()?;
            let id = id(key);
            // What has expired is in the way of a new value, and of nothing else.
            entry(&id)
                .filter_not_null("expires_at")
                .filter("expires_at", "<=", now())
                .delete(&mut db)
                .await?;
            let row = vec![
                ("id", id.as_str().into()),
                ("namespace", namespace_of(key).into()),
                ("value", Self::seal(&db, &id, value)?.into()),
                ("expires_at", expires(ttl)),
            ];
            match Query::table(TABLE).insert(&mut db, row).await {
                Ok(_) => Ok(true),
                Err(Error::Duplicate(_)) => Ok(false),
                Err(other) => Err(other),
            }
        })
    }

    fn forget_if<'a>(&'a self, key: &'a str, value: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let mut db = self.database()?;
            let id = id(key);
            let Some(stored) = Self::stored(&mut db, &id).await? else {
                return Ok(false);
            };
            if Self::open(&db, &id, &stored).as_deref() != Some(value) {
                return Ok(false);
            }
            // Exactly the value that was read: if it was replaced since, it stays.
            Ok(entry(&id).filter("value", "=", stored).delete(&mut db).await? == 1)
        })
    }

    fn hit<'a>(&'a self, key: &'a str, window: u64) -> BoxFuture<'a, Result<Hit>> {
        Box::pin(async move {
            let db = self.database()?;
            let id = id(key);
            let mut tx = db.begin().await?;
            // Written first, so that of many at once the others wait here.
            entry(&id)
                .filter_not_null("expires_at")
                .filter("expires_at", "<=", now())
                .delete(&mut tx)
                .await?;
            let row = vec![
                ("id", id.as_str().into()),
                ("namespace", "".into()),
                ("value", "0".into()),
                ("expires_at", expires(Some(window))),
            ];
            Query::table(TABLE).insert_missing(&mut tx, row, &["id"]).await?;
            let row = entry(&id)
                .select(&["value", "expires_at"])
                .lock_for_update()
                .first(&mut tx)
                .await?
                .ok_or_else(|| Error::internal("a counter vanished"))?;
            let count = row.text("value")?.parse::<u64>().unwrap_or(0) + 1;
            let ends = row.int("expires_at").unwrap_or_else(|_| now());
            entry(&id)
                .update(&mut tx, vec![("value", count.to_string().into())])
                .await?;
            tx.commit().await?;
            Ok(Hit {
                count,
                retry_after: u64::try_from(ends - now()).unwrap_or(0).max(1),
            })
        })
    }

    fn release<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let db = self.database()?;
            let id = id(key);
            let mut tx = db.begin().await?;
            if let Some(row) = entry(&id).select(&["value"]).lock_for_update().first(&mut tx).await? {
                match row.text("value")?.parse::<u64>().unwrap_or(0) {
                    0 | 1 => entry(&id).delete(&mut tx).await?,
                    count => {
                        entry(&id)
                            .update(&mut tx, vec![("value", (count - 1).to_string().into())])
                            .await?
                    }
                };
            }
            tx.commit().await
        })
    }

    fn prune(&self) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move {
            let mut db = self.database()?;
            Query::table(TABLE)
                .filter_not_null("expires_at")
                .filter("expires_at", "<=", now())
                .delete(&mut db)
                .await
        })
    }

    fn shared(&self) -> bool {
        true
    }
}
