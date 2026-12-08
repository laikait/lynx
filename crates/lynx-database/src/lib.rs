//! SQL access: named connections, raw SQL, a query builder, transactions and schema.
//! Knows nothing about modules or migrations. Only `grammar` and `schema` write SQL.

mod conditions;
mod grammar;
mod join;
mod model;
mod mysql;
mod page;
mod postgres;
mod query;
mod read;
mod schema;
mod sqlite;
mod value;
mod write;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use lynx_core::{BoxFuture, Cipher, Config, Error, Result};

pub use conditions::Conditions;
pub use grammar::Dialect;
pub use join::{Aggregate, JoinClause};
pub use model::{Model, Tracked, delete, find, group_by, index_by, load, reseal, store};
pub use page::{CursorPage, Page};
pub use query::Query;
pub use schema::{Column, ForeignAction, ForeignKey, Table, Tables};
pub use value::{Row, Value};

/// Anything statements can run on: a database or an open transaction.
pub trait Executor: Send {
    fn dialect(&self) -> Dialect;
    fn fetch<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<Vec<Row>>>;
    fn execute<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<u64>>;

    /// Runs an `INSERT` of one row and returns the id the database gave it,
    /// which is in the column `key`.
    fn insert<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>, key: &'a str) -> BoxFuture<'a, Result<i64>>;

    /// A new transaction, for work that takes several statements and must not be
    /// left half done. `None` if statements here are in one already.
    fn begin_own(&self) -> Option<BoxFuture<'_, Result<Transaction>>>;

    /// What encrypts the encrypted fields of models stored through this.
    fn cipher(&self) -> Option<&dyn Cipher> {
        None
    }
}

/// One adapter per driver implements this.
pub(crate) trait Driver: Send + Sync {
    fn dialect(&self) -> Dialect;
    fn fetch<'a>(&'a self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<Vec<Row>>>;
    fn execute<'a>(&'a self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<u64>>;
    fn insert<'a>(&'a self, sql: &'a str, bindings: Vec<Value>, key: &'a str) -> BoxFuture<'a, Result<i64>>;
    fn begin(&self) -> BoxFuture<'_, Result<Box<dyn DriverTransaction>>>;
    fn migration_lock(&self) -> BoxFuture<'_, Result<Option<Guard>>>;
}

/// Held for as long as something must not happen twice at once.
pub type Guard = Box<dyn std::any::Any + Send>;

// An insert that says what it made, where the database can: the statement, and
// the id in what it returns.
fn returning(dialect: Dialect, sql: &str, key: &str) -> Result<String> {
    Ok(format!("{sql} RETURNING {}", dialect.name(key)?))
}

fn returned(rows: Vec<Row>, key: &str) -> Result<i64> {
    let row = rows
        .first()
        .ok_or_else(|| Error::internal("an insert returned no row"))?;
    row.int(key)
}

pub(crate) trait DriverTransaction: Executor {
    fn commit(self: Box<Self>) -> BoxFuture<'static, Result<()>>;
    fn rollback(self: Box<Self>) -> BoxFuture<'static, Result<()>>;
}

/// How long a statement may take before it is logged as slow, and under which
/// connection's name.
#[derive(Clone)]
struct Watch {
    slower_than: Duration,
    connection: Arc<str>,
}

// The statement's work, timed if something is watching. Only the SQL is logged:
// the bound values can be anything a user sent.
fn watched<'a, T: Send + 'a>(
    watch: &Option<Watch>,
    sql: &'a str,
    work: BoxFuture<'a, Result<T>>,
) -> BoxFuture<'a, Result<T>> {
    let Some(watch) = watch.clone() else {
        return work;
    };
    Box::pin(async move {
        let started = Instant::now();
        let outcome = work.await;
        let took = started.elapsed();
        if took >= watch.slower_than {
            let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
            tracing::warn!(target: "database", connection = %watch.connection, ms, sql, "slow query");
        }
        outcome
    })
}

/// A pooled connection. Cheap to clone.
#[derive(Clone)]
pub struct Database {
    driver: Arc<dyn Driver>,
    cipher: Option<Arc<dyn Cipher>>,
    watch: Option<Watch>,
}

impl Database {
    /// Opens nothing until the first statement.
    pub fn open(url: &str, max_connections: u32) -> Result<Self> {
        if url.starts_with("sqlite:") {
            return Ok(Self {
                driver: Arc::new(sqlite::Sqlite::open(url, max_connections)?),
                cipher: None,
                watch: None,
            });
        }
        if url.starts_with("postgres:") || url.starts_with("postgresql:") {
            return Ok(Self {
                driver: Arc::new(postgres::Postgres::open(url, max_connections)?),
                cipher: None,
                watch: None,
            });
        }
        if url.starts_with("mysql:") || url.starts_with("mariadb:") {
            return Ok(Self {
                driver: Arc::new(mysql::Mysql::open(url, max_connections)?),
                cipher: None,
                watch: None,
            });
        }
        // The URL is not echoed: it can hold a password.
        Err(Error::boot(
            "a database URL starts with sqlite:, postgres:, mysql: or mariadb:",
        ))
    }

    /// Needed to store or load a model with encrypted fields.
    pub fn with_cipher(mut self, cipher: Arc<dyn Cipher>) -> Self {
        self.cipher = Some(cipher);
        self
    }

    /// Logs a warning on the `database` channel for each statement that takes
    /// `slower_than` or longer, naming the connection, the time and the SQL,
    /// and never the bound values.
    pub fn watching(mut self, connection: &str, slower_than: Duration) -> Self {
        self.watch = Some(Watch {
            slower_than,
            connection: connection.into(),
        });
        self
    }

    /// The same connection, with no statement timed: for the log's own writes,
    /// which would otherwise log about themselves when the database is slow.
    pub fn unwatched(&self) -> Self {
        Self {
            watch: None,
            ..self.clone()
        }
    }

    /// Waits up to ten seconds to be the only one running migrations, and stays
    /// so until the result is dropped. `None` on SQLite, which has one writer.
    pub async fn migration_lock(&self) -> Result<Option<Guard>> {
        self.driver.migration_lock().await
    }

    pub async fn begin(&self) -> Result<Transaction> {
        Ok(Transaction {
            inner: self.driver.begin().await?,
            cipher: self.cipher.clone(),
            log: None,
            watch: self.watch.clone(),
        })
    }
}

impl Executor for Database {
    fn dialect(&self) -> Dialect {
        self.driver.dialect()
    }

    fn fetch<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<Vec<Row>>> {
        watched(&self.watch, sql, self.driver.fetch(sql, bindings))
    }

    fn execute<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<u64>> {
        watched(&self.watch, sql, self.driver.execute(sql, bindings))
    }

    fn insert<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>, key: &'a str) -> BoxFuture<'a, Result<i64>> {
        watched(&self.watch, sql, self.driver.insert(sql, bindings, key))
    }

    fn begin_own(&self) -> Option<BoxFuture<'_, Result<Transaction>>> {
        Some(Box::pin(self.begin()))
    }

    fn cipher(&self) -> Option<&dyn Cipher> {
        self.cipher.as_deref()
    }
}

/// Rolls back when dropped without `commit`, including when a request is cancelled.
pub struct Transaction {
    inner: Box<dyn DriverTransaction>,
    cipher: Option<Arc<dyn Cipher>>,
    log: Option<Vec<Sent>>,
    watch: Option<Watch>,
}

/// A statement a recording transaction sent, with its values.
#[derive(Debug, Clone, PartialEq)]
pub struct Sent {
    pub sql: String,
    pub bindings: Vec<Value>,
}

impl Transaction {
    /// Keeps every statement sent from now on, for [`Transaction::take_log`].
    pub fn record(&mut self) {
        self.log.get_or_insert_with(Vec::new);
    }

    /// What was sent since [`Transaction::record`] or the last call, in order.
    pub fn take_log(&mut self) -> Vec<Sent> {
        self.log.as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn note(&mut self, sql: &str, bindings: &[Value]) {
        if let Some(log) = &mut self.log {
            log.push(Sent {
                sql: sql.to_owned(),
                bindings: bindings.to_vec(),
            });
        }
    }

    pub async fn commit(self) -> Result<()> {
        self.inner.commit().await
    }

    pub async fn rollback(self) -> Result<()> {
        self.inner.rollback().await
    }

    /// Marks a point to go back to, so that part of the work can be undone
    /// while the rest is kept. A name is letters, digits and `_`; using one
    /// again moves the point. After a failed statement PostgreSQL refuses
    /// everything until [`Transaction::rollback_to`] a point from before it.
    pub async fn savepoint(&mut self, name: &str) -> Result<()> {
        self.point("SAVEPOINT", name).await
    }

    /// Undoes everything since the savepoint, and keeps the savepoint itself.
    pub async fn rollback_to(&mut self, name: &str) -> Result<()> {
        self.point("ROLLBACK TO SAVEPOINT", name).await
    }

    /// Forgets the savepoint and keeps what was done since.
    pub async fn release(&mut self, name: &str) -> Result<()> {
        self.point("RELEASE SAVEPOINT", name).await
    }

    /// Inserts a row that may already be there, and says whether it was new. A
    /// duplicate of a unique key leaves the transaction usable: the insert runs
    /// behind a savepoint, because PostgreSQL refuses everything after a failed
    /// statement. This is how to claim a key, such as a delivery id, once.
    pub async fn insert_unique(&mut self, table: &str, row: Vec<(&str, Value)>) -> Result<bool> {
        const POINT: &str = "unique_claim";
        self.savepoint(POINT).await?;
        match Query::table(table).insert(self, row).await {
            Ok(_) => {
                self.release(POINT).await?;
                Ok(true)
            }
            Err(Error::Duplicate(_)) => {
                self.rollback_to(POINT).await?;
                self.release(POINT).await?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    async fn point(&mut self, statement: &str, name: &str) -> Result<()> {
        let name = self.inner.dialect().alias(name)?;
        let sql = format!("{statement} {name}");
        self.note(&sql, &[]);
        watched(&self.watch, &sql, self.inner.execute(&sql, Vec::new()))
            .await
            .map(|_| ())
    }
}

impl Executor for Transaction {
    fn dialect(&self) -> Dialect {
        self.inner.dialect()
    }

    fn fetch<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<Vec<Row>>> {
        self.note(sql, &bindings);
        watched(&self.watch, sql, self.inner.fetch(sql, bindings))
    }

    fn execute<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<u64>> {
        self.note(sql, &bindings);
        watched(&self.watch, sql, self.inner.execute(sql, bindings))
    }

    fn insert<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>, key: &'a str) -> BoxFuture<'a, Result<i64>> {
        self.note(sql, &bindings);
        watched(&self.watch, sql, self.inner.insert(sql, bindings, key))
    }

    fn begin_own(&self) -> Option<BoxFuture<'_, Result<Transaction>>> {
        None
    }

    fn cipher(&self) -> Option<&dyn Cipher> {
        self.cipher.as_deref()
    }
}

struct Declared {
    url: String,
    max_connections: u32,
    opened: OnceLock<Database>,
}

/// Named connections from `database.connections.<name>.url`.
#[derive(Default)]
pub struct Connections {
    declared: HashMap<String, Declared>,
    default: String,
    cipher: Option<Arc<dyn Cipher>>,
    slower_than: Option<Duration>,
}

impl Connections {
    pub fn from_config(config: &Config) -> Self {
        let mut connections = Self {
            declared: HashMap::new(),
            default: config.str("database.default").unwrap_or("default").to_owned(),
            cipher: None,
            // 0, the default, is off.
            slower_than: Some(config.u64("database.slow_query_ms", 0))
                .filter(|ms| *ms > 0)
                .map(Duration::from_millis),
        };
        if let Some(map) = config.get("database.connections").and_then(|v| v.as_object()) {
            for (name, options) in map {
                if let Some(url) = options.get("url").and_then(|v| v.as_str()) {
                    let max = options.get("max_connections").and_then(|v| v.as_u64()).unwrap_or(10);
                    connections.declared.insert(
                        name.clone(),
                        Declared {
                            url: url.to_owned(),
                            max_connections: max.clamp(1, 1000) as u32,
                            opened: OnceLock::new(),
                        },
                    );
                }
            }
        }
        connections
    }

    /// Gives every connection opened from here this cipher.
    pub fn with_cipher(mut self, cipher: Arc<dyn Cipher>) -> Self {
        self.cipher = Some(cipher);
        self
    }

    pub fn default_name(&self) -> &str {
        &self.default
    }

    pub fn get(&self, name: Option<&str>) -> Result<Database> {
        let name = name.unwrap_or(&self.default);
        let declared = self
            .declared
            .get(name)
            .ok_or_else(|| Error::internal(format!("no database connection \"{name}\" is configured")))?;
        if let Some(database) = declared.opened.get() {
            return Ok(database.clone());
        }
        let mut database = Database::open(&declared.url, declared.max_connections)?;
        if let Some(cipher) = &self.cipher {
            database = database.with_cipher(cipher.clone());
        }
        if let Some(slower_than) = self.slower_than {
            database = database.watching(name, slower_than);
        }
        Ok(declared.opened.get_or_init(|| database).clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_dropped_transaction_rolls_back() {
        let mut database = Database::open("sqlite::memory:", 1).unwrap();
        database.execute("CREATE TABLE t (n BIGINT)", Vec::new()).await.unwrap();

        // What a request timeout does: the future holding the transaction is dropped.
        let work = async {
            let mut transaction = database.begin().await.unwrap();
            Query::table("t")
                .insert(&mut transaction, vec![("n", 1.into())])
                .await
                .unwrap();
            std::future::pending::<()>().await;
            transaction.commit().await.unwrap();
        };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), work)
                .await
                .is_err()
        );

        assert!(Query::table("t").get(&mut database).await.unwrap().is_empty());
    }
}
