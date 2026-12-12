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

pub use conditions::{Conditions, Raw};
pub use grammar::{Capability, Dialect};
pub use join::{Aggregate, JoinClause};
pub use model::{Model, ModelId, Tracked, delete, find, group_by, index_by, insert_many, load, reseal, store};
pub use page::{CursorPage, Page};
pub use query::Query;
pub use schema::{Column, ForeignAction, ForeignKey, Planned, Rebuild, Table, Tables};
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

/// Whether the database `on` runs on can do `capability`. On MySQL and
/// MariaDB, where the answer can depend on the server's version, it is asked
/// for its `VERSION()`; anything else is answered by its [`Dialect`].
pub async fn supports(on: &mut dyn Executor, capability: Capability) -> Result<bool> {
    let dialect = on.dialect();
    if dialect != Dialect::Mysql || !capability.depends_on_version() {
        return Ok(dialect.supports(capability));
    }
    let rows = on.fetch("SELECT VERSION() AS \"version\"", Vec::new()).await?;
    let version = rows.first().map(|row| row.text("version")).transpose()?.unwrap_or("");
    Ok(dialect.supports_on(capability, version))
}

/// One adapter per driver implements this.
pub(crate) trait Driver: Send + Sync {
    fn dialect(&self) -> Dialect;
    fn fetch<'a>(&'a self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<Vec<Row>>>;
    fn execute<'a>(&'a self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<u64>>;
    fn insert<'a>(&'a self, sql: &'a str, bindings: Vec<Value>, key: &'a str) -> BoxFuture<'a, Result<i64>>;
    /// Checks the level first: one the database cannot give is refused.
    fn begin(&self, isolation: Option<Isolation>) -> BoxFuture<'_, Result<Box<dyn DriverTransaction>>>;
    /// Only SQLite has foreign keys that a connection can turn off.
    fn begin_without_foreign_keys(&self) -> BoxFuture<'_, Result<Box<dyn DriverTransaction>>> {
        Box::pin(async { Err(Error::internal("only SQLite begins a transaction without foreign keys")) })
    }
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
        self.start(None).await
    }

    /// A transaction at `isolation`. A level the database cannot give is
    /// refused before anything is sent, never replaced with another: SQLite
    /// has only [`Isolation::Serializable`].
    pub async fn begin_with(&self, isolation: Isolation) -> Result<Transaction> {
        self.start(Some(isolation)).await
    }

    /// A SQLite transaction on a connection with foreign keys off: nothing
    /// is checked, and no `ON DELETE` or `ON UPDATE` is carried out. For a
    /// migration that rebuilds a table ([`Rebuild`]), which checks what it
    /// rebuilt before committing; anything else is unchecked. Afterwards the
    /// connection checks again, or is closed. Refused on the servers.
    pub async fn begin_without_foreign_keys(&self) -> Result<Transaction> {
        Ok(Transaction {
            inner: self.driver.begin_without_foreign_keys().await?,
            cipher: self.cipher.clone(),
            log: None,
            watch: self.watch.clone(),
            depth: 0,
        })
    }

    async fn start(&self, isolation: Option<Isolation>) -> Result<Transaction> {
        Ok(Transaction {
            inner: self.driver.begin(isolation).await?,
            cipher: self.cipher.clone(),
            log: None,
            watch: self.watch.clone(),
            depth: 0,
        })
    }

    /// Runs `work` in a transaction and commits it, or rolls it back when
    /// `work` fails.
    ///
    /// ```ignore
    /// let options = TransactionOptions::default().isolation(Isolation::Serializable).retries(3);
    /// let id = db.transaction(options, |tx| Box::pin(async move {
    ///     let id = Query::table("invoices").insert(tx, row).await?;
    ///     Query::table("ledger").insert(tx, entry(id)).await?;
    ///     Ok(id)
    /// })).await?;
    /// ```
    ///
    /// **Retries** run the whole transaction again, from the start, when it
    /// fails with a deadlock or a serialization failure ([`Error::Conflict`]),
    /// and never for anything else: a constraint fails the same way twice.
    /// Each wait is 10 ms, doubling up to 200 ms, and a little more at random,
    /// so two transactions that deadlocked do not meet again.
    ///
    /// **With retries, `work` can run more than once.** What it does to this
    /// database is rolled back between attempts; nothing else is. An email
    /// sent, a payment taken or a job queued inside it happens once per
    /// attempt: do those after this returns.
    pub async fn transaction<T, F>(&self, options: TransactionOptions, mut work: F) -> Result<T>
    where
        F: for<'t> FnMut(&'t mut Transaction) -> BoxFuture<'t, Result<T>>,
    {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let outcome = async {
                let mut tx = self.start(options.isolation).await?;
                match work(&mut tx).await {
                    Ok(value) => tx.commit().await.map(|()| value),
                    Err(error) => {
                        // The error that explains it is the work's. A rollback that
                        // fails has lost the connection, which ends it all the same.
                        let _ = tx.rollback().await;
                        Err(error)
                    }
                }
            }
            .await;
            match outcome {
                Err(Error::Conflict(reason)) if attempt <= options.retries => {
                    tracing::warn!(target: "database", attempt, "transaction to be run again: {reason}");
                    tokio::time::sleep(pause(attempt)).await;
                }
                other => return other,
            }
        }
    }
}

/// How much of other transactions' work a transaction can see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl Isolation {
    pub fn name(self) -> &'static str {
        match self {
            Self::ReadUncommitted => "READ UNCOMMITTED",
            Self::ReadCommitted => "READ COMMITTED",
            Self::RepeatableRead => "REPEATABLE READ",
            Self::Serializable => "SERIALIZABLE",
        }
    }

    pub(crate) fn begin_postgres(self) -> &'static str {
        match self {
            Self::ReadUncommitted => "BEGIN ISOLATION LEVEL READ UNCOMMITTED",
            Self::ReadCommitted => "BEGIN ISOLATION LEVEL READ COMMITTED",
            Self::RepeatableRead => "BEGIN ISOLATION LEVEL REPEATABLE READ",
            Self::Serializable => "BEGIN ISOLATION LEVEL SERIALIZABLE",
        }
    }

    pub(crate) fn begin_mysql(self) -> &'static str {
        match self {
            Self::ReadUncommitted => "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED; START TRANSACTION",
            Self::ReadCommitted => "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; START TRANSACTION",
            Self::RepeatableRead => "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; START TRANSACTION",
            Self::Serializable => "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; START TRANSACTION",
        }
    }

    pub(crate) fn unsupported(self, database: &str) -> Error {
        Error::internal(format!(
            "{database} cannot run a transaction at {}, and another level is not used in its place. \
             Choose a level this database has.",
            self.name()
        ))
    }
}

/// How [`Database::transaction`] runs: at which level, and how many more
/// times after a deadlock or a serialization failure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransactionOptions {
    pub isolation: Option<Isolation>,
    pub retries: u32,
}

impl TransactionOptions {
    pub fn isolation(mut self, isolation: Isolation) -> Self {
        self.isolation = Some(isolation);
        self
    }

    pub fn retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }
}

// 10 ms, 20, 40 ... up to 200, plus up to 5 more.
fn pause(attempt: u32) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let base = 10u64.saturating_mul(1 << attempt.saturating_sub(1).min(5)).min(200);
    let jitter = std::collections::hash_map::RandomState::new().build_hasher().finish() % 5_000;
    Duration::from_millis(base) + Duration::from_micros(jitter)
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
    // Savepoints `nested` has open.
    depth: u32,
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

    /// Runs `work` behind a savepoint: kept when it succeeds, undone when it
    /// fails, with the rest of the transaction left as it was and open. The
    /// error is returned all the same.
    ///
    /// Catch it deliberately or not at all: a caller that drops the error
    /// commits the transaction without what `work` did.
    pub async fn nested<T, F>(&mut self, work: F) -> Result<T>
    where
        F: for<'t> FnOnce(&'t mut Transaction) -> BoxFuture<'t, Result<T>>,
    {
        self.depth += 1;
        let point = format!("lynx_nested_{}", self.depth);
        let outcome = async {
            self.savepoint(&point).await?;
            match work(self).await {
                Ok(value) => {
                    self.release(&point).await?;
                    Ok(value)
                }
                Err(error) => {
                    self.rollback_to(&point).await?;
                    self.release(&point).await?;
                    Err(error)
                }
            }
        }
        .await;
        self.depth -= 1;
        outcome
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
