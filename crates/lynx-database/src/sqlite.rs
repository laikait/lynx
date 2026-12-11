use std::str::FromStr;
use std::sync::Arc;

use lynx_core::{BoxFuture, Error, Result};
use sqlx::sqlite::{SqliteArguments, SqliteConnectOptions, SqlitePoolOptions, SqliteRow};
use sqlx::{AssertSqlSafe, Column as _, Row as _, TypeInfo as _, ValueRef as _};

use crate::{
    Dialect, Driver, DriverTransaction, Executor, Guard, Isolation, Row, Transaction, Value, returned, returning,
};

pub(crate) struct Sqlite {
    pool: sqlx::SqlitePool,
    memory: bool,
}

impl Sqlite {
    pub fn open(url: &str, max_connections: u32) -> Result<Self> {
        let options = SqliteConnectOptions::from_str(url)
            .map_err(|_| Error::boot("the sqlite URL is not valid"))?
            .create_if_missing(true)
            .foreign_keys(true);
        // Every connection to :memory: is a separate database, so keep exactly one alive.
        let memory = url.contains(":memory:");
        let mut pool = SqlitePoolOptions::new().max_connections(if memory { 1 } else { max_connections });
        if memory {
            pool = pool
                .min_connections(1)
                .idle_timeout(None)
                .max_lifetime(None)
                // A query dropped while the pool was still checking the connection
                // would close it, and the database with it.
                .test_before_acquire(false)
                // The one connection cannot be closed without losing the
                // database, so foreign keys turned off for a migration are
                // turned on again when it goes back, however it ended.
                .after_release(|connection, _| {
                    Box::pin(async move {
                        sqlx::query("PRAGMA foreign_keys = ON")
                            .execute(&mut *connection)
                            .await?;
                        Ok(true)
                    })
                });
        }
        Ok(Self {
            pool: pool.connect_lazy_with(options),
            memory,
        })
    }
}

type Statement = sqlx::query::Query<'static, sqlx::Sqlite, SqliteArguments>;

// A connection learns that another has changed a table only when it next runs
// something, and the driver lists a statement's columns before running it: rows
// of the old list would be misread, or panic. So what selects with `*` first
// reads the schema, in the same call, and is never kept. Nothing else can have
// its columns change under it.
const REFRESH: &str = "SELECT count(*) FROM sqlite_master;";

fn selects_all(sql: &str) -> bool {
    sql.contains('*')
}

async fn rows<'e>(
    on: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    sql: &str,
    bindings: Vec<Value>,
) -> Result<Vec<Row>> {
    let bound = bindings.len();
    let refresh = selects_all(sql);
    let sent = match refresh {
        true => format!("{REFRESH}{sql}"),
        false => sql.to_owned(),
    };
    let mut rows = statement(&sent, bindings)
        .fetch_all(on)
        .await
        .map_err(|e| failure(sql, bound, e))?;
    if refresh {
        // The row of the schema's count, always there.
        rows.remove(0);
    }
    decode(rows)
}

// SQL here is either written by `grammar`/`schema` or is the application's own
// raw statement; values only ever arrive as bindings.
fn statement(sql: &str, bindings: Vec<Value>) -> Statement {
    let mut query = sqlx::query(AssertSqlSafe(sql.to_owned())).persistent(!selects_all(sql));
    for value in bindings {
        query = match value {
            Value::Null => query.bind(None::<i64>),
            Value::Bool(v) => query.bind(v),
            Value::Int(v) => query.bind(v),
            Value::Float(v) => query.bind(v),
            Value::Text(v) => query.bind(v),
            Value::Bytes(v) => query.bind(v),
        };
    }
    query
}

// The database's message is kept; bound values are only counted.
fn failure(sql: &str, bound: usize, error: sqlx::Error) -> Error {
    let duplicate = error.as_database_error().is_some_and(|e| e.is_unique_violation());
    let message = format!("query failed: {error} [sql: {sql}] [bound values: {bound}]");
    match duplicate {
        true => Error::Duplicate(message),
        false => Error::internal(message),
    }
}

fn decode(rows: Vec<SqliteRow>) -> Result<Vec<Row>> {
    let Some(first) = rows.first() else {
        return Ok(Vec::new());
    };
    let columns: Arc<[String]> = first.columns().iter().map(|c| c.name().to_owned()).collect();
    rows.iter()
        .map(|row| {
            let values = (0..columns.len())
                .map(|index| {
                    let raw = row.try_get_raw(index).map_err(Error::internal)?;
                    if raw.is_null() {
                        return Ok(Value::Null);
                    }
                    let kind = raw.type_info().name().to_owned();
                    match kind.as_str() {
                        "INTEGER" | "BOOLEAN" => row.try_get_unchecked(index).map(Value::Int),
                        "REAL" => row.try_get_unchecked(index).map(Value::Float),
                        "BLOB" => row.try_get_unchecked(index).map(Value::Bytes),
                        _ => row.try_get_unchecked(index).map(Value::Text),
                    }
                    .map_err(Error::internal)
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Row {
                columns: columns.clone(),
                values,
            })
        })
        .collect()
}

impl Driver for Sqlite {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn fetch<'a>(&'a self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<Vec<Row>>> {
        Box::pin(rows(&self.pool, sql, bindings))
    }

    fn execute<'a>(&'a self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            let bound = bindings.len();
            let done = statement(sql, bindings)
                .execute(&self.pool)
                .await
                .map_err(|e| failure(sql, bound, e))?;
            Ok(done.rows_affected())
        })
    }

    fn insert<'a>(&'a self, sql: &'a str, bindings: Vec<Value>, key: &'a str) -> BoxFuture<'a, Result<i64>> {
        Box::pin(async move {
            let sql = returning(Dialect::Sqlite, sql, key)?;
            returned(self.fetch(&sql, bindings).await?, key)
        })
    }

    fn migration_lock(&self) -> BoxFuture<'_, Result<Option<Guard>>> {
        Box::pin(async { Ok(None) })
    }

    fn begin(&self, isolation: Option<Isolation>) -> BoxFuture<'_, Result<Box<dyn DriverTransaction>>> {
        Box::pin(async move {
            // One writer at a time: every transaction is serializable. A weaker
            // level is not quietly made stronger, as the code asking for it
            // may count on not waiting.
            if let Some(level) = isolation.filter(|l| *l != Isolation::Serializable) {
                return Err(level.unsupported("SQLite"));
            }
            let transaction = self.pool.begin().await.map_err(Error::internal)?;
            Ok(Box::new(SqliteTransaction(transaction)) as Box<dyn DriverTransaction>)
        })
    }

    fn begin_without_foreign_keys(&self) -> BoxFuture<'_, Result<Box<dyn DriverTransaction>>> {
        Box::pin(self.begin_unchecked())
    }
}

impl Sqlite {
    // Foreign keys can only be turned off outside a transaction, so on a
    // connection of its own. A file's connection is closed afterwards rather
    // than going back to the pool unchecked; the next is opened checking.
    async fn begin_unchecked(&self) -> Result<Box<dyn DriverTransaction>> {
        let mut connection = self.pool.acquire().await.map_err(Error::internal)?;
        if !self.memory {
            connection.close_on_drop();
        }
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *connection)
            .await
            .map_err(Error::internal)?;
        let on: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&mut *connection)
            .await
            .map_err(Error::internal)?;
        if on != 0 {
            return Err(Error::internal("SQLite did not turn foreign keys off"));
        }
        let transaction = sqlx::Transaction::<'static, sqlx::Sqlite>::begin(connection, None)
            .await
            .map_err(Error::internal)?;
        Ok(Box::new(SqliteTransaction(transaction)))
    }
}

struct SqliteTransaction(sqlx::Transaction<'static, sqlx::Sqlite>);

impl Executor for SqliteTransaction {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn fetch<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<Vec<Row>>> {
        Box::pin(rows(&mut *self.0, sql, bindings))
    }

    fn execute<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            let bound = bindings.len();
            let done = statement(sql, bindings)
                .execute(&mut *self.0)
                .await
                .map_err(|e| failure(sql, bound, e))?;
            Ok(done.rows_affected())
        })
    }

    fn insert<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>, key: &'a str) -> BoxFuture<'a, Result<i64>> {
        Box::pin(async move {
            let sql = returning(Dialect::Sqlite, sql, key)?;
            returned(self.fetch(&sql, bindings).await?, key)
        })
    }

    fn begin_own(&self) -> Option<BoxFuture<'_, Result<Transaction>>> {
        None
    }
}

impl DriverTransaction for SqliteTransaction {
    fn commit(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move { self.0.commit().await.map_err(Error::internal) })
    }

    fn rollback(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move { self.0.rollback().await.map_err(Error::internal) })
    }
}
