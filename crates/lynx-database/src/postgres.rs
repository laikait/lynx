use std::str::FromStr;
use std::sync::Arc;

use lynx_core::{BoxFuture, Error, Invalid, Result};
use sqlx::error::BoxDynError;
use sqlx::postgres::types::Oid;
use sqlx::postgres::{
    PgArgumentBuffer, PgArguments, PgConnectOptions, PgPoolOptions, PgRow, PgTypeInfo, PgValueFormat,
};
use sqlx::{AssertSqlSafe, Column as _, Row as _, TypeInfo as _, ValueRef as _};

use crate::value::decimal;
use crate::{
    Dialect, Driver, DriverTransaction, Executor, Guard, Isolation, Row, Transaction, Value, returned, returning,
};

pub(crate) struct Postgres {
    pool: sqlx::PgPool,
}

impl Postgres {
    pub fn open(url: &str, max_connections: u32) -> Result<Self> {
        // The URL is not echoed: it can hold a password.
        let options = PgConnectOptions::from_str(url).map_err(|_| Error::boot("the postgres URL is not valid"))?;
        Ok(Self {
            pool: PgPoolOptions::new()
                .max_connections(max_connections)
                .connect_lazy_with(options),
        })
    }
}

type Statement = sqlx::query::Query<'static, sqlx::Postgres, PgArguments>;

// A NULL of no declared type, so that the server takes the column's.
struct Null;

impl sqlx::Type<sqlx::Postgres> for Null {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(Oid(0))
    }
}

impl<'q> sqlx::Encode<'q, sqlx::Postgres> for Null {
    fn encode_by_ref(&self, _: &mut PgArgumentBuffer) -> Result<sqlx::encode::IsNull, BoxDynError> {
        Ok(sqlx::encode::IsNull::Yes)
    }
}

// Statements are written with `?`, as everywhere in LYNX; PostgreSQL counts
// them. A `?` in a string, a quoted name or a comment is left alone, and `??`
// is one `?`, for the operators spelled with it.
fn numbered(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    let find = |from: usize, what: &str| sql[from..].find(what).map_or(sql.len(), |at| from + at + what.len());

    let mut out = String::with_capacity(sql.len() + 8);
    let (mut copied, mut at, mut count) = (0, 0, 0);
    while at < bytes.len() {
        let next = bytes.get(at + 1).copied();
        match bytes[at] {
            quote @ (b'\'' | b'"') => {
                // Only an E'..' string has backslash escapes.
                let escapes = quote == b'\''
                    && at > 0
                    && matches!(bytes[at - 1], b'e' | b'E')
                    && (at < 2 || !word(bytes[at - 2]));
                at += 1;
                while at < bytes.len() && bytes[at] != quote {
                    at += if escapes && bytes[at] == b'\\' { 2 } else { 1 };
                }
                at += 1;
            }
            b'-' if next == Some(b'-') => at = find(at + 2, "\n"),
            b'/' if next == Some(b'*') => {
                // These nest.
                let mut depth = 0;
                while at < bytes.len() {
                    match (bytes[at], bytes.get(at + 1)) {
                        (b'/', Some(b'*')) => (depth, at) = (depth + 1, at + 2),
                        (b'*', Some(b'/')) => (depth, at) = (depth - 1, at + 2),
                        _ => at += 1,
                    }
                    if depth == 0 {
                        break;
                    }
                }
            }
            // $tag$ .. $tag$, but not the `$` within a name, nor `$1`.
            b'$' if (at == 0 || !word(bytes[at - 1])) && !next.is_some_and(|b| b.is_ascii_digit()) => {
                let tag = bytes[at + 1..].iter().take_while(|b| word(**b)).count();
                if bytes.get(at + 1 + tag) == Some(&b'$') {
                    let delimiter = &sql[at..at + tag + 2];
                    at = find(at + delimiter.len(), delimiter);
                } else {
                    at += 1;
                }
            }
            b'?' => {
                out.push_str(&sql[copied..at]);
                if next == Some(b'?') {
                    out.push('?');
                    at += 2;
                } else {
                    count += 1;
                    out.push_str(&format!("${count}"));
                    at += 1;
                }
                copied = at;
            }
            _ => at += 1,
        }
    }
    out.push_str(&sql[copied..]);
    out
}

// SQL here is either written by `grammar`/`schema` or is the application's own
// raw statement; values only ever arrive as bindings.
fn statement(sql: &str, bindings: Vec<Value>) -> Statement {
    // A prepared statement is cached by its text alone, with the parameter types
    // it was first sent. The types are made part of the text, or the same SQL
    // with a number and then a string would be read as the first.
    let mut text = String::from("/*");
    text.extend(bindings.iter().map(|value| match value {
        Value::Null => 'n',
        Value::Bool(_) => 'b',
        Value::Int(_) => 'i',
        Value::Float(_) => 'f',
        Value::Text(_) => 't',
        Value::Bytes(_) => 'y',
    }));
    text.push_str("*/ ");
    text.push_str(&numbered(sql));

    // A kept statement that selects with `*` is refused by the server once the
    // table has changed shape ("cached plan must not change result type"), and
    // stays refused on that connection. So those are prepared each time.
    let mut query = sqlx::query(AssertSqlSafe(text)).persistent(!sql.contains('*'));
    for value in bindings {
        query = match value {
            Value::Null => query.bind(Null),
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
    let database = error.as_database_error();
    let duplicate = database.is_some_and(|e| e.is_unique_violation());
    let code = database.and_then(|e| e.code()).unwrap_or_default();
    // Text with a zero byte, or that is otherwise not text: the sender's doing.
    if code == "22021" {
        let mut problems = Invalid::default();
        problems.add("", "a value holds a character that cannot be stored");
        return Error::Invalid(problems);
    }
    // The message of a data exception can quote the value.
    let reason = match code.starts_with("22") {
        true => format!("SQLSTATE {code}"),
        false => error.to_string(),
    };
    let message = format!("query failed: {reason} [sql: {sql}] [bound values: {bound}]");
    // 40001 is a serialization failure, 40P01 a deadlock, and 55P03 a lock
    // not got, as NOWAIT and lock_timeout give.
    match (duplicate, code.as_ref()) {
        (true, _) => Error::Duplicate(message),
        (_, "40001" | "40P01" | "55P03") => Error::Conflict(message),
        _ => Error::internal(message),
    }
}

fn decode(rows: Vec<PgRow>) -> Result<Vec<Row>> {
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

fn value(row: &PgRow, index: usize, column: &str) -> Result<Value> {
    let raw = row.try_get_raw(index).map_err(Error::internal)?;
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let kind = raw.type_info().name().to_owned();
    let value = match kind.as_str() {
        "BOOL" => row.try_get(index).map(Value::Bool),
        "INT2" => row.try_get::<i16, _>(index).map(|v| Value::Int(v.into())),
        "INT4" => row.try_get::<i32, _>(index).map(|v| Value::Int(v.into())),
        "INT8" => row.try_get(index).map(Value::Int),
        "FLOAT4" => row.try_get::<f32, _>(index).map(|v| Value::Float(v.into())),
        "FLOAT8" => row.try_get(index).map(Value::Float),
        "BYTEA" => row.try_get(index).map(Value::Bytes),
        "NUMERIC" => {
            let unread = || Error::internal(format!("column \"{column}\" is a numeric that cannot be read"));
            let text = match raw.format() {
                PgValueFormat::Binary => numeric(raw.as_bytes().map_err(Error::internal)?),
                PgValueFormat::Text => raw.as_str().ok().map(str::to_owned),
            };
            return text.map(decimal).ok_or_else(unread);
        }
        "TEXT" | "VARCHAR" | "CHAR" | "NAME" | "UNKNOWN" => row.try_get_unchecked(index).map(Value::Text),
        // What a function that returns nothing returns.
        "VOID" => Ok(Value::Null),
        _ => {
            return Err(Error::internal(format!(
                "column \"{column}\" is {kind}, which cannot be read: cast it, to text for one"
            )));
        }
    };
    value.map_err(Error::internal)
}

// A `numeric` as PostgreSQL sends it, written out in full: the number of digits
// of base 10000, the power of the first, the sign, the decimal places, and then
// the digits.
fn numeric(bytes: &[u8]) -> Option<String> {
    let mut words = bytes.as_chunks::<2>().0.iter().map(|word| u16::from_be_bytes(*word));
    let count = words.next()?;
    let weight = i32::from(words.next()?.cast_signed());
    let sign = words.next()?;
    let places = usize::from(words.next()?);
    let digits: Vec<u16> = words.take(usize::from(count)).collect();
    if digits.len() != usize::from(count) {
        return None;
    }
    let mut text = match sign {
        0x0000 => String::new(),
        0x4000 => "-".to_owned(),
        0xC000 => return Some("NaN".to_owned()),
        0xD000 => return Some("Infinity".to_owned()),
        0xF000 => return Some("-Infinity".to_owned()),
        _ => return None,
    };
    // Digits not sent are zeros.
    let digit = |power: i32| {
        let at = usize::try_from(weight - power).ok();
        at.and_then(|at| digits.get(at)).copied().unwrap_or(0)
    };
    text.push_str(&digit(weight.max(0)).to_string());
    for power in (0..weight.max(0)).rev() {
        text.push_str(&format!("{:04}", digit(power)));
    }
    if places > 0 {
        let mut fraction = String::new();
        let mut power = -1;
        while fraction.len() < places {
            fraction.push_str(&format!("{:04}", digit(power)));
            power -= 1;
        }
        text.push('.');
        text.push_str(&fraction[..places]);
    }
    Some(text)
}

impl Driver for Postgres {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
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

    fn insert<'a>(&'a self, sql: &'a str, bindings: Vec<Value>, key: &'a str) -> BoxFuture<'a, Result<i64>> {
        Box::pin(async move {
            let sql = returning(Dialect::Postgres, sql, key)?;
            returned(self.fetch(&sql, bindings).await?, key)
        })
    }

    fn migration_lock(&self) -> BoxFuture<'_, Result<Option<Guard>>> {
        Box::pin(async move {
            // A connection of its own, outside the pool: closing it lets go.
            let mut connection = self.pool.acquire().await.map_err(Error::internal)?.detach();
            // Any number every LYNX agrees on: "LYNX" in ASCII.
            for statement in ["SET lock_timeout = '10s'", "SELECT pg_advisory_lock(1280920152)"] {
                sqlx::query(statement)
                    .execute(&mut connection)
                    .await
                    .map_err(|e| Error::internal(format!("another migration run holds the lock: {e}")))?;
            }
            Ok(Some(Box::new(connection) as Guard))
        })
    }

    fn begin(&self, isolation: Option<Isolation>) -> BoxFuture<'_, Result<Box<dyn DriverTransaction>>> {
        Box::pin(async move {
            let begun = match isolation {
                None => self.pool.begin().await,
                // The level is part of BEGIN, and ends with the transaction.
                Some(level) => self.pool.begin_with(level.begin_postgres()).await,
            };
            let transaction = begun.map_err(Error::internal)?;
            Ok(Box::new(PostgresTransaction(transaction)) as Box<dyn DriverTransaction>)
        })
    }
}

struct PostgresTransaction(sqlx::Transaction<'static, sqlx::Postgres>);

impl Executor for PostgresTransaction {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn fetch<'a>(&'a mut self, sql: &'a str, bindings: Vec<Value>) -> BoxFuture<'a, Result<Vec<Row>>> {
        Box::pin(async move {
            let bound = bindings.len();
            let rows = statement(sql, bindings)
                .fetch_all(&mut *self.0)
                .await
                .map_err(|e| failure(sql, bound, e))?;
            decode(rows)
        })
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
            let sql = returning(Dialect::Postgres, sql, key)?;
            returned(self.fetch(&sql, bindings).await?, key)
        })
    }

    fn begin_own(&self) -> Option<BoxFuture<'_, Result<Transaction>>> {
        None
    }
}

impl DriverTransaction for PostgresTransaction {
    fn commit(mut self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            // After a failed statement PostgreSQL answers COMMIT by rolling back
            // and calls that success. Ask first, so nobody is told it was saved.
            if sqlx::query("SELECT 1").execute(&mut *self.0).await.is_err() {
                self.0.rollback().await.map_err(Error::internal)?;
                return Err(Error::internal(
                    "the transaction was rolled back: a statement in it had failed",
                ));
            }
            // A serializable transaction can fail at COMMIT, and be run again.
            self.0.commit().await.map_err(|e| failure("COMMIT", 0, e))
        })
    }

    fn rollback(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move { self.0.rollback().await.map_err(Error::internal) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_placeholder_is_numbered() {
        for (written, sent) in [
            ("a = ? AND b IN (?, ?)", "a = $1 AND b IN ($2, $3)"),
            ("'?' || \"?\" || ?", "'?' || \"?\" || $1"),
            ("'it''s ?' = ?", "'it''s ?' = $1"),
            // A backslash ends nothing in a plain string, and does in an E one.
            ("'\\' = ?", "'\\' = $1"),
            ("E'\\' ?' = ?", "E'\\' ?' = $1"),
            ("name'?' = ?", "name'?' = $1"),
            ("? -- why?\n, ?", "$1 -- why?\n, $2"),
            ("? /* a /* ? */ ? */ ?", "$1 /* a /* ? */ ? */ $2"),
            ("$$ ? $$ || $a$ ? $$ ? $a$ || ?", "$$ ? $$ || $a$ ? $$ ? $a$ || $1"),
            ("a$b$ = ? AND $1 = ?", "a$b$ = $1 AND $1 = $2"),
            ("data ?? 'k' AND id = ?", "data ? 'k' AND id = $1"),
            ("é = ? AND 'é?' = ?", "é = $1 AND 'é?' = $2"),
            // Left unfinished, for the server to refuse.
            ("'? ", "'? "),
            ("/* ?", "/* ?"),
            ("$x$ ?", "$x$ ?"),
            ("E'\\", "E'\\"),
        ] {
            assert_eq!(numbered(written), sent, "{written}");
        }
    }
}
