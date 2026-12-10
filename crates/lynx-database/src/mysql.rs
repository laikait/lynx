//! MySQL and MariaDB.

use std::str::FromStr;
use std::sync::Arc;

use lynx_core::{BoxFuture, Error, Invalid, Result};
use sqlx::mysql::{MySqlArguments, MySqlConnectOptions, MySqlDatabaseError, MySqlPoolOptions, MySqlRow};
use sqlx::{AssertSqlSafe, Column as _, Executor as _, Row as _, TypeInfo as _, ValueRef as _};

use crate::value::decimal;
use crate::{Dialect, Driver, DriverTransaction, Executor, Guard, Isolation, Row, Transaction, Value};

// So that statements mean here what they mean on the other databases: "double
// quotes" name things, a backslash is an ordinary character, a value that does
// not fit is refused rather than cut, and a statement sees what others have
// committed before it.
const SESSION: &str = "SET SESSION sql_mode = CONCAT(@@sql_mode, ',ANSI_QUOTES,NO_BACKSLASH_ESCAPES,STRICT_ALL_TABLES'); \
                       SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED";

pub(crate) struct Mysql {
    pool: sqlx::MySqlPool,
}

impl Mysql {
    pub fn open(url: &str, max_connections: u32) -> Result<Self> {
        // The URL is not echoed: it can hold a password.
        let options = MySqlConnectOptions::from_str(url).map_err(|_| Error::boot("the mysql URL is not valid"))?;
        let pool = MySqlPoolOptions::new()
            .max_connections(max_connections)
            .after_connect(|connection, _| {
                Box::pin(async move {
                    connection.execute(sqlx::raw_sql(SESSION)).await?;
                    Ok(())
                })
            });
        Ok(Self {
            pool: pool.connect_lazy_with(options),
        })
    }
}

type Statement = sqlx::query::Query<'static, sqlx::MySql, MySqlArguments>;

// SQL here is either written by `grammar`/`schema` or is the application's own
// raw statement; values only ever arrive as bindings.
fn statement(sql: &str, bindings: Vec<Value>) -> Statement {
    let mut query = sqlx::query(AssertSqlSafe(sql.to_owned()));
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

fn number(error: &sqlx::Error) -> Option<u16> {
    let database = error.as_database_error()?;
    Some(database.try_downcast_ref::<MySqlDatabaseError>()?.number())
}

fn failure(sql: &str, bound: usize, error: sqlx::Error) -> Error {
    // Data too long for a column: the sender's doing.
    if number(&error) == Some(1406) {
        let mut problems = Invalid::default();
        problems.add("", "a value is too long to be stored");
        return Error::Invalid(problems);
    }
    let database = error.as_database_error();
    let duplicate = database.is_some_and(|e| e.is_unique_violation());
    // The server's messages quote values, except about the statement itself.
    let reason = match database.and_then(|e| e.code()) {
        Some(state) if !state.starts_with("42") => {
            format!("error {} (SQLSTATE {state})", number(&error).unwrap_or_default())
        }
        _ => error.to_string(),
    };
    let message = format!("query failed: {reason} [sql: {sql}] [bound values: {bound}]");
    // 40001 is a serialization failure, which MySQL also reports its
    // deadlocks as; 1213 is InnoDB's deadlock, whatever state it comes with.
    // A lock not got is one too: 3572 is MySQL's NOWAIT, and 1205 the wait
    // that ran out, which is also how MariaDB answers NOWAIT.
    let conflict = matches!(number(&error), Some(1213 | 1205 | 3572))
        || database.and_then(|e| e.code()).as_deref() == Some("40001");
    match (duplicate, conflict) {
        (true, _) => Error::Duplicate(message),
        (_, true) => Error::Conflict(message),
        _ => Error::internal(message),
    }
}

fn decode(rows: Vec<MySqlRow>) -> Result<Vec<Row>> {
    let Some(first) = rows.first() else {
        return Ok(Vec::new());
    };
    let columns: Arc<[String]> = first.columns().iter().map(|c| c.name().to_owned()).collect();
    rows.iter()
        .map(|row| {
            let values = (0..columns.len())
                .map(|index| value(row, index, &columns[index]))
                .collect::<Result<Vec<_>>>()?;
            Ok(Row {
                columns: columns.clone(),
                values,
            })
        })
        .collect()
}

fn value(row: &MySqlRow, index: usize, column: &str) -> Result<Value> {
    let raw = row.try_get_raw(index).map_err(Error::internal)?;
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let kind = raw.type_info();
    // Text and bytes share their types; the character set tells them apart.
    let text = <String as sqlx::Type<sqlx::MySql>>::compatible(&kind);
    let value = match kind.name() {
        "BOOLEAN" | "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => {
            row.try_get_unchecked(index).map(Value::Int)
        }
        "TINYINT UNSIGNED" | "SMALLINT UNSIGNED" | "MEDIUMINT UNSIGNED" | "INT UNSIGNED" | "BIGINT UNSIGNED" => {
            let unsigned: u64 = row.try_get_unchecked(index).map_err(Error::internal)?;
            return i64::try_from(unsigned)
                .map(Value::Int)
                .map_err(|_| Error::internal(format!("column \"{column}\" is too large a number")));
        }
        "FLOAT" => row.try_get::<f32, _>(index).map(|v| Value::Float(v.into())),
        "DOUBLE" => row.try_get(index).map(Value::Float),
        "DECIMAL" => row.try_get_unchecked(index).map(decimal),
        _ if text => row.try_get_unchecked(index).map(Value::Text),
        "BINARY" | "VARBINARY" | "TINYBLOB" | "BLOB" | "MEDIUMBLOB" | "LONGBLOB" => {
            row.try_get_unchecked(index).map(Value::Bytes)
        }
        other => {
            return Err(Error::internal(format!(
                "column \"{column}\" is {other}, which cannot be read: cast it, to char for one"
            )));
        }
    };
    value.map_err(Error::internal)
}

// What `LAST_INSERT_ID()` would say; there is no RETURNING before MariaDB 10.5,
// nor in MySQL at all.
fn id(last: u64) -> Result<i64> {
    match i64::try_from(last) {
        Ok(id) if id > 0 => Ok(id),
        _ => Err(Error::internal("an insert was given no id by the database")),
    }
}

impl Driver for Mysql {
    fn dialect(&self) -> Dialect {
        Dialect::Mysql
    }

    fn fetch<'a>(&'a self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<Vec<Row>>> {
        Box::pin(async move {
            let bound = bindings.len();
            let rows = statement(sql, bindings)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| failure(sql, bound, e))?;
            decode(rows)
        })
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

    fn insert<'a>(&'a self, sql: &'a str, bindings: Vec<Value>, _: &'a str) -> BoxFuture<'a, Result<i64>> {
        Box::pin(async move {
            let bound = bindings.len();
            let done = statement(sql, bindings)
                .execute(&self.pool)
                .await
                .map_err(|e| failure(sql, bound, e))?;
            id(done.last_insert_id())
        })
    }

    fn begin(&self, isolation: Option<Isolation>) -> BoxFuture<'_, Result<Box<dyn DriverTransaction>>> {
        Box::pin(async move {
            let begun = match isolation {
                None => self.pool.begin().await,
                // Before the transaction, on the same connection, in one text
                // query. Without SESSION it applies to the next transaction
                // only, so there is nothing to put back.
                Some(level) => self.pool.begin_with(level.begin_mysql()).await,
            };
            let transaction = begun.map_err(Error::internal)?;
            Ok(Box::new(MysqlTransaction {
                inner: transaction,
                lost: false,
            }) as Box<dyn DriverTransaction>)
        })
    }

    fn migration_lock(&self) -> BoxFuture<'_, Result<Option<Guard>>> {
        Box::pin(async move {
            // A connection of its own, outside the pool: closing it lets go.
            let mut connection = self.pool.acquire().await.map_err(Error::internal)?.detach();
            // Locks are the server's, not the database's, and a name has 64 bytes.
            let taken: Option<i64> = sqlx::query_scalar("SELECT GET_LOCK(LEFT(CONCAT('lynx:', DATABASE()), 64), 10)")
                .fetch_one(&mut connection)
                .await
                .map_err(Error::internal)?;
            match taken {
                Some(1) => Ok(Some(Box::new(connection) as Guard)),
                _ => Err(Error::internal("another migration run holds the lock")),
            }
        })
    }
}

struct MysqlTransaction {
    inner: sqlx::Transaction<'static, sqlx::MySql>,
    // The server threw the transaction away. Anything sent after that would be
    // committed on its own, so nothing more is sent.
    lost: bool,
}

impl MysqlTransaction {
    fn usable(&self) -> Result<()> {
        match self.lost {
            true => Err(Error::internal(
                "the transaction was rolled back: a statement in it had failed",
            )),
            false => Ok(()),
        }
    }

    // A deadlock ends the whole transaction; a lock wait that times out does so
    // on a server set up that way.
    fn failed(&mut self, sql: &str, bound: usize, error: sqlx::Error) -> Error {
        self.lost |= matches!(number(&error), Some(1205 | 1213));
        failure(sql, bound, error)
    }
}

impl Executor for MysqlTransaction {
    fn dialect(&self) -> Dialect {
        Dialect::Mysql
    }

    fn fetch<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<Vec<Row>>> {
        Box::pin(async move {
            self.usable()?;
            let bound = bindings.len();
            let rows = statement(sql, bindings).fetch_all(&mut *self.inner).await;
            decode(rows.map_err(|e| self.failed(sql, bound, e))?)
        })
    }

    fn execute<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            self.usable()?;
            let bound = bindings.len();
            // The server cannot prepare a SAVEPOINT. With nothing to bind, send it as it is.
            let done = match bindings.is_empty() {
                true => {
                    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
                        .execute(&mut *self.inner)
                        .await
                }
                false => statement(sql, bindings).execute(&mut *self.inner).await,
            };
            Ok(done.map_err(|e| self.failed(sql, bound, e))?.rows_affected())
        })
    }

    fn insert<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>, _: &'a str) -> BoxFuture<'a, Result<i64>> {
        Box::pin(async move {
            self.usable()?;
            let bound = bindings.len();
            let done = statement(sql, bindings).execute(&mut *self.inner).await;
            id(done.map_err(|e| self.failed(sql, bound, e))?.last_insert_id())
        })
    }

    fn begin_own(&self) -> Option<BoxFuture<'_, Result<Transaction>>> {
        None
    }
}

impl DriverTransaction for MysqlTransaction {
    fn commit(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            if let Err(lost) = self.usable() {
                self.inner.rollback().await.map_err(Error::internal)?;
                return Err(lost);
            }
            self.inner.commit().await.map_err(|e| failure("COMMIT", 0, e))
        })
    }

    fn rollback(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move { self.inner.rollback().await.map_err(Error::internal) })
    }
}
