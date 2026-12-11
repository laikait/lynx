use lynx_core::{Error, Result};
use serde::de::DeserializeOwned;

use crate::conditions::Condition;
use crate::join::{Join, JoinKind};
use crate::page::{self, CursorPage, Page};
use crate::{Aggregate, Conditions, Dialect, Executor, JoinClause, Raw, Row, Value};

// The most values one statement of a bulk insert binds.
const PLACEHOLDERS: usize = 999;

// What a read does to the rows it finds, until the transaction ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lock {
    Update,
    Shared,
}

// What a locked read does about a row somebody else has locked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    Wait,
    Fail,
    Skip,
}

impl Lock {
    // SQLite has one writer, so there is nothing to lock.
    fn clause(self, dialect: Dialect, busy: Busy) -> &'static str {
        match (dialect, self, busy) {
            (Dialect::Sqlite, _, _) => "",
            (_, Lock::Update, Busy::Wait) => " FOR UPDATE",
            (_, Lock::Update, Busy::Fail) => " FOR UPDATE NOWAIT",
            (_, Lock::Update, Busy::Skip) => " FOR UPDATE SKIP LOCKED",
            (Dialect::Postgres, Lock::Shared, Busy::Wait) => " FOR SHARE",
            // MariaDB 10.4 has no `FOR SHARE`.
            (Dialect::Mysql, Lock::Shared, Busy::Wait) => " LOCK IN SHARE MODE",
            // MySQL takes no NOWAIT or SKIP LOCKED after LOCK IN SHARE MODE.
            (_, Lock::Shared, Busy::Fail) => " FOR SHARE NOWAIT",
            (_, Lock::Shared, Busy::Skip) => " FOR SHARE SKIP LOCKED",
        }
    }
}

/// An immutable query builder: every method returns a new query. Values are
/// always bound; names and operators are checked.
#[derive(Clone)]
#[must_use]
pub struct Query {
    table: String,
    columns: Vec<String>,
    // Written as they are, after the columns.
    raw_columns: Vec<Raw>,
    // Columns an insert or update sets to SQL written by hand.
    sets: Vec<(String, Raw)>,
    // Selected after the columns, each under its name.
    aggregates: Vec<(Aggregate, String)>,
    joins: Vec<Join>,
    conditions: Conditions,
    groups: Vec<String>,
    havings: Conditions,
    // The unique column that breaks ties when walking by cursor.
    key: String,
    order: Vec<(String, bool)>,
    limit: Option<u64>,
    offset: u64,
    lock: Option<Lock>,
    busy: Busy,
    // The first mistake made while building, reported when the query runs.
    invalid: Option<String>,
}

impl Query {
    pub fn table(table: &str) -> Self {
        Self {
            table: table.to_owned(),
            columns: Vec::new(),
            raw_columns: Vec::new(),
            sets: Vec::new(),
            aggregates: Vec::new(),
            joins: Vec::new(),
            conditions: Conditions::default(),
            groups: Vec::new(),
            havings: Conditions::default(),
            key: "id".to_owned(),
            order: Vec::new(),
            limit: None,
            offset: 0,
            lock: None,
            busy: Busy::Wait,
            invalid: None,
        }
    }

    /// The columns to read: `name`, `orders.total`, `orders.*` or
    /// `total AS amount`. None means all of them.
    pub fn select(mut self, columns: &[&str]) -> Self {
        self.columns = columns.iter().map(|c| (*c).to_owned()).collect();
        self
    }

    /// Also selects SQL written by hand, after the columns:
    /// `select_raw(Raw::new("COALESCE(nickname, name) AS shown"))`. With no
    /// [`Query::select`] only what is written by hand is read. See [`Raw`].
    pub fn select_raw(mut self, raw: Raw) -> Self {
        self.raw_columns.push(raw);
        self
    }

    /// Has the next `insert`, `insert_many`, `upsert` or `update` set
    /// `column` to SQL written by hand, after the values it is given:
    ///
    /// ```ignore
    /// Query::table("stock")
    ///     .filter("id", "=", id)
    ///     .set_raw("count", Raw::new("count - ?").bind(2))
    ///     .update(&mut tx, vec![("checked_at", now.into())])
    /// ```
    ///
    /// The SQL goes in brackets, once in every row inserted. A column given
    /// a value too is refused, and so is a read or delete with one. See [`Raw`].
    pub fn set_raw(mut self, column: &str, raw: Raw) -> Self {
        self.sets.push((column.to_owned(), raw));
        self
    }

    /// A column compared with a value: `=`, `!=`, `<>`, `<`, `<=`, `>`, `>=`,
    /// `like` or `not like`. Every filter on a query has to hold.
    pub fn filter(self, column: &str, op: &str, value: impl Into<Value>) -> Self {
        self.narrowed(|all| all.filter(column, op, value))
    }

    /// Any of these. An empty list matches no row.
    pub fn filter_in<V: Into<Value>>(self, column: &str, values: impl IntoIterator<Item = V>) -> Self {
        self.narrowed(|all| all.filter_in(column, values))
    }

    /// None of these. An empty list excludes no row.
    pub fn filter_not_in<V: Into<Value>>(self, column: &str, values: impl IntoIterator<Item = V>) -> Self {
        self.narrowed(|all| all.filter_not_in(column, values))
    }

    pub fn filter_null(self, column: &str) -> Self {
        self.narrowed(|all| all.filter_null(column))
    }

    pub fn filter_not_null(self, column: &str) -> Self {
        self.narrowed(|all| all.filter_not_null(column))
    }

    /// From `low` to `high`, both included.
    pub fn filter_between(self, column: &str, low: impl Into<Value>, high: impl Into<Value>) -> Self {
        self.narrowed(|all| all.filter_between(column, low, high))
    }

    /// Below `low` or above `high`. A `NULL` column is neither.
    pub fn filter_not_between(self, column: &str, low: impl Into<Value>, high: impl Into<Value>) -> Self {
        self.narrowed(|all| all.filter_not_between(column, low, high))
    }

    /// One column compared with another: `filter_column("updated_at", ">",
    /// "created_at")`.
    pub fn filter_column(self, first: &str, op: &str, second: &str) -> Self {
        self.narrowed(|all| all.filter_column(first, op, second))
    }

    /// At least one of a group, which is how `OR` is written:
    ///
    /// ```ignore
    /// .filter("owner_id", "=", me)
    /// .filter_any(|any| any.filter("title", "like", &term).filter("body", "like", &term))
    /// ```
    ///
    /// The group is bracketed, so it cannot widen what is outside it. A group
    /// with nothing in it matches no row.
    pub fn filter_any(self, group: impl FnOnce(Conditions) -> Conditions) -> Self {
        self.narrowed(|all| all.filter_any(group))
    }

    /// Every one of a group. On a query this says no more than the filters one
    /// by one; inside a group, [`Conditions::filter_all`] is how `a OR (b AND c)`
    /// is written.
    pub fn filter_all(self, group: impl FnOnce(Conditions) -> Conditions) -> Self {
        self.narrowed(|all| all.filter_all(group))
    }

    /// A condition written by hand, in brackets:
    /// `filter_raw(Raw::new("LOWER(email) = LOWER(?)").bind(&email))`. It
    /// counts as a condition for an update or delete. See [`Raw`].
    pub fn filter_raw(self, raw: Raw) -> Self {
        self.narrowed(|all| all.filter_raw(raw))
    }

    fn narrowed(mut self, add: impl FnOnce(Conditions) -> Conditions) -> Self {
        self.conditions = add(self.conditions);
        self
    }

    /// An inner join, only rows with a match on both sides:
    /// `join("orders AS o", "o.customer_id", "=", "c.id")`. For reads.
    ///
    /// Select the columns wanted: tables often share names, and `*` returns
    /// both.
    pub fn join(self, table: &str, first: &str, op: &str, second: &str) -> Self {
        self.join_with(table, |join| join.on(first, op, second))
    }

    /// [`Query::join`] on more than one thing.
    pub fn join_with(self, table: &str, clause: impl FnOnce(JoinClause) -> JoinClause) -> Self {
        self.joining(JoinKind::Inner, table, clause(JoinClause::default()))
    }

    /// Every row on the left, the other side's columns `NULL` where nothing
    /// matched.
    pub fn left_join(self, table: &str, first: &str, op: &str, second: &str) -> Self {
        self.left_join_with(table, |join| join.on(first, op, second))
    }

    /// [`Query::left_join`] on more than one thing.
    pub fn left_join_with(self, table: &str, clause: impl FnOnce(JoinClause) -> JoinClause) -> Self {
        self.joining(JoinKind::Left, table, clause(JoinClause::default()))
    }

    /// Every row of the joined table, this one's columns `NULL` where nothing
    /// matched. A left join with the tables the other way round says the same,
    /// and reads more easily.
    pub fn right_join(self, table: &str, first: &str, op: &str, second: &str) -> Self {
        self.right_join_with(table, |join| join.on(first, op, second))
    }

    /// [`Query::right_join`] on more than one thing.
    pub fn right_join_with(self, table: &str, clause: impl FnOnce(JoinClause) -> JoinClause) -> Self {
        self.joining(JoinKind::Right, table, clause(JoinClause::default()))
    }

    fn joining(mut self, kind: JoinKind, table: &str, clause: JoinClause) -> Self {
        let join = Join {
            kind,
            table: table.to_owned(),
            clause,
        };
        if let Some(problem) = join.problem() {
            self.invalid = Some(problem);
        }
        self.joins.push(join);
        self
    }

    /// Also selects an aggregate, read by the name given. With no
    /// [`Query::select`] only aggregates are read.
    pub fn aggregate(mut self, aggregate: Aggregate, name: &str) -> Self {
        self.aggregates.push((aggregate, name.to_owned()));
        self
    }

    /// One row for each distinct value of these columns. Select no column that
    /// is not among them: SQLite and some servers would pick any row's.
    pub fn group_by(mut self, columns: &[&str]) -> Self {
        self.groups.extend(columns.iter().map(|c| (*c).to_owned()));
        self
    }

    /// Only the groups whose aggregate compares so. A condition on a grouped
    /// column is a `filter`. Every `having` has to hold.
    pub fn having(mut self, aggregate: Aggregate, op: &str, value: impl Into<Value>) -> Self {
        self.havings = self.havings.having(aggregate, op, value);
        self
    }

    /// The groups that meet at least one of a group of conditions, which is
    /// how `OR` is written in `HAVING`:
    ///
    /// ```ignore
    /// .having_any(|any| any.having(Aggregate::count(), ">", 10).having(Aggregate::sum("total"), ">", 1000))
    /// ```
    ///
    /// The group takes the conditions a filter does as well, for grouped
    /// columns. A group with nothing in it matches no group.
    pub fn having_any(mut self, group: impl FnOnce(Conditions) -> Conditions) -> Self {
        self.havings = self.havings.filter_any(group);
        self
    }

    /// A `HAVING` condition written by hand, in brackets:
    /// `having_raw(Raw::new("COUNT(DISTINCT customer_id) > ?").bind(5))`.
    pub fn having_raw(mut self, raw: Raw) -> Self {
        self.havings = self.havings.filter_raw(raw);
        self
    }

    // Whether a result row is something other than a row of the tables.
    fn is_grouped(&self) -> bool {
        !(self.aggregates.is_empty() && self.groups.is_empty() && self.havings.list.is_empty())
    }

    /// The unique column [`Query::cursor`] orders by last. `id` unless said.
    pub fn key(mut self, column: &str) -> Self {
        self.key = column.to_owned();
        self
    }

    pub fn order_by(mut self, column: &str) -> Self {
        self.order.push((column.to_owned(), false));
        self
    }

    pub fn order_by_desc(mut self, column: &str) -> Self {
        self.order.push((column.to_owned(), true));
        self
    }

    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn offset(mut self, offset: u64) -> Self {
        self.offset = offset;
        self
    }

    /// Locks the rows [`Query::get`] reads, and the ones [`Query::first`],
    /// [`Query::column`] and [`Query::value`] read, against change by others
    /// until the transaction ends: `SELECT ... FOR UPDATE`. Others that try
    /// to lock or change them wait. Needs a transaction. SQLite has one writer
    /// and locks nothing.
    pub fn lock_for_update(mut self) -> Self {
        self.lock = Some(Lock::Update);
        self
    }

    /// Like [`Query::lock_for_update`], but others may read and lock the rows
    /// the same way: they only wait to change them.
    pub fn lock_shared(mut self) -> Self {
        self.lock = Some(Lock::Shared);
        self
    }

    /// Instead of waiting for rows somebody else has locked, fails at once
    /// with [`Error::Conflict`]: `NOWAIT`. With a lock only, on PostgreSQL,
    /// MySQL 8 and MariaDB 10.3 or later. A shared lock that does not wait is
    /// `FOR SHARE NOWAIT`, which MariaDB does not have.
    pub fn no_wait(mut self) -> Self {
        self.busy = Busy::Fail;
        self
    }

    /// Instead of waiting for rows somebody else has locked, leaves them out:
    /// `SKIP LOCKED`, for taking work from a table that several workers share.
    /// With a lock only, on PostgreSQL, MySQL 8 and MariaDB 10.6 or later. A
    /// shared lock that skips is `FOR SHARE SKIP LOCKED`, which MariaDB does
    /// not have.
    pub fn skip_locked(mut self) -> Self {
        self.busy = Busy::Skip;
        self
    }

    pub fn compile(&self, dialect: Dialect) -> Result<(String, Vec<Value>)> {
        let mut columns = self
            .columns
            .iter()
            .map(|c| dialect.column(c))
            .collect::<Result<Vec<_>>>()?;
        let mut bindings = Vec::new();
        for raw in &self.raw_columns {
            columns.push(raw.sql.to_owned());
            bindings.extend(raw.bindings.iter().cloned());
        }
        for (aggregate, name) in &self.aggregates {
            columns.push(format!("{} AS {}", aggregate.write(dialect)?, dialect.alias(name)?));
        }
        if columns.is_empty() {
            columns.push("*".to_owned());
        }
        let (mut sql, rest) = self.write_select(dialect, &columns.join(", "))?;
        bindings.extend(rest);
        if let Some(lock) = self.lock {
            sql.push_str(lock.clause(dialect, self.busy));
        }
        Ok((sql, bindings))
    }

    // A lock is for the rows a read returns: a count or a total has none.
    fn unlocked(&self) -> Result<()> {
        match self.lock {
            Some(_) => Err(Error::internal(
                "a lock is for reading rows: count, sum and the like take none",
            )),
            None => Ok(()),
        }
    }

    // Whether nothing has been said about which columns to read.
    pub(crate) fn selects_every_column(&self) -> bool {
        self.columns.is_empty() && self.raw_columns.is_empty() && self.aggregates.is_empty()
    }

    // What stands for a result row where its columns are not wanted. Aggregates
    // with no grouping make one row of all that match, so one is kept.
    fn placeholder(&self) -> &'static str {
        match self.aggregates.is_empty() {
            true => "1",
            false => "COUNT(1)",
        }
    }

    // FROM, the joins, WHERE, GROUP BY and HAVING.
    fn write_body(&self, dialect: Dialect, sql: &mut String, bindings: &mut Vec<Value>) -> Result<()> {
        self.reads_only()?;
        sql.push_str(&format!(" FROM {}", dialect.table(&self.table)?));
        for join in &self.joins {
            join.write(dialect, sql, bindings)?;
        }
        self.conditions.write_where(dialect, sql, bindings)?;
        if !self.groups.is_empty() {
            let groups = self
                .groups
                .iter()
                .map(|c| dialect.name(c))
                .collect::<Result<Vec<_>>>()?;
            sql.push_str(&format!(" GROUP BY {}", groups.join(", ")));
        }
        self.havings.write_clause(" HAVING ", dialect, sql, bindings)
    }

    // The whole SELECT, of what is given in place of a list of columns.
    fn write_select(&self, dialect: Dialect, columns: &str) -> Result<(String, Vec<Value>)> {
        self.check()?;
        let mut sql = format!("SELECT {columns}");
        let mut bindings = Vec::new();
        self.write_body(dialect, &mut sql, &mut bindings)?;
        if !self.order.is_empty() {
            let order = self
                .order
                .iter()
                .map(|(c, desc)| Ok(format!("{}{}", dialect.name(c)?, if *desc { " DESC" } else { "" })))
                .collect::<Result<Vec<_>>>()?;
            sql.push_str(&format!(" ORDER BY {}", order.join(", ")));
        }
        match (self.limit, self.offset) {
            (Some(limit), 0) => sql.push_str(&format!(" LIMIT {limit}")),
            (Some(limit), offset) => sql.push_str(&format!(" LIMIT {limit} OFFSET {offset}")),
            (None, 0) => {}
            (None, offset) => sql.push_str(&dialect.offset_only(offset)),
        }
        Ok((sql, bindings))
    }

    pub async fn get(&self, on: &mut dyn Executor) -> Result<Vec<Row>> {
        // Outside a transaction the lock would be let go before it was used.
        if self.lock.is_some() && on.begin_own().is_some() {
            return Err(Error::internal("a row lock needs a transaction"));
        }
        let (sql, bindings) = self.compile(on.dialect())?;
        on.fetch(&sql, bindings).await
    }

    pub async fn first(&self, on: &mut dyn Executor) -> Result<Option<Row>> {
        Ok(self.clone().limit(1).get(on).await?.into_iter().next())
    }

    /// `get`, each row read into a `T`.
    pub async fn get_as<T: DeserializeOwned>(&self, on: &mut dyn Executor) -> Result<Vec<T>> {
        self.get(on).await?.iter().map(Row::read).collect()
    }

    /// `first`, read into a `T`.
    pub async fn first_as<T: DeserializeOwned>(&self, on: &mut dyn Executor) -> Result<Option<T>> {
        self.first(on).await?.as_ref().map(Row::read).transpose()
    }

    /// One column of the matching rows, reading nothing else.
    pub async fn column(&self, on: &mut dyn Executor, column: &str) -> Result<Vec<Value>> {
        let rows = self.clone().select(&[column]).get(on).await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| row.values.into_iter().next())
            .collect())
    }

    /// One column of the first matching row.
    pub async fn value(&self, on: &mut dyn Executor, column: &str) -> Result<Option<Value>> {
        Ok(self.clone().limit(1).column(on, column).await?.into_iter().next())
    }

    /// How many rows [`Query::get`] would return with no limit or offset. A
    /// grouped query counts its groups.
    pub async fn count(&self, on: &mut dyn Executor) -> Result<u64> {
        self.check()?;
        self.unlocked()?;
        let dialect = on.dialect();
        let mut body = String::new();
        let mut bindings = Vec::new();
        self.write_body(dialect, &mut body, &mut bindings)?;
        let sql = match self.is_grouped() {
            false => format!("SELECT COUNT(1) AS \"total\"{body}"),
            true => format!(
                "SELECT COUNT(1) AS \"total\" FROM (SELECT {} AS \"grouped_row\"{body}) AS \"grouped_rows\"",
                self.placeholder()
            ),
        };
        let rows = on.fetch(&sql, bindings).await?;
        let row = rows.first().ok_or_else(|| Error::internal("a count returned no row"))?;
        u64::try_from(row.int("total")?).map_err(Error::internal)
    }

    /// Whether [`Query::first`] would find a row, reading none of its columns.
    pub async fn exists(&self, on: &mut dyn Executor) -> Result<bool> {
        self.unlocked()?;
        let found = format!("{} AS \"found\"", self.placeholder());
        // Order makes no difference, and may name a column no longer selected.
        let mut any = self.clone().limit(1);
        any.order.clear();
        let (sql, bindings) = any.write_select(on.dialect(), &found)?;
        Ok(!on.fetch(&sql, bindings).await?.is_empty())
    }

    /// The total of a column over every matching row. `None` if no row has a
    /// value, as in SQL. A decimal that is not a whole number is text.
    pub async fn sum(&self, on: &mut dyn Executor, column: &str) -> Result<Option<Value>> {
        self.one_aggregate(on, Aggregate::sum(column)).await
    }

    /// The mean of a column: a float on SQLite, and on the servers a decimal as
    /// text. Both read into an `f64` field with [`Query::aggregate`].
    pub async fn avg(&self, on: &mut dyn Executor, column: &str) -> Result<Option<Value>> {
        self.one_aggregate(on, Aggregate::avg(column)).await
    }

    pub async fn min(&self, on: &mut dyn Executor, column: &str) -> Result<Option<Value>> {
        self.one_aggregate(on, Aggregate::min(column)).await
    }

    pub async fn max(&self, on: &mut dyn Executor, column: &str) -> Result<Option<Value>> {
        self.one_aggregate(on, Aggregate::max(column)).await
    }

    async fn one_aggregate(&self, on: &mut dyn Executor, aggregate: Aggregate) -> Result<Option<Value>> {
        self.check()?;
        self.unlocked()?;
        if self.is_grouped() {
            return Err(Error::internal(
                "a grouped query has an aggregate for each group: select it with aggregate",
            ));
        }
        let dialect = on.dialect();
        let mut sql = format!("SELECT {} AS \"result\"", aggregate.write(dialect)?);
        let mut bindings = Vec::new();
        self.write_body(dialect, &mut sql, &mut bindings)?;
        let rows = on.fetch(&sql, bindings).await?;
        let value = rows.into_iter().next().and_then(|row| row.values.into_iter().next());
        Ok(value.filter(|v| *v != Value::Null))
    }

    /// Page `page`, counting from 1 (0 is taken as 1), with the total. Order
    /// the query, or rows may move between pages.
    pub async fn page(&self, on: &mut dyn Executor, page: u64, per_page: u64) -> Result<Page<Row>> {
        if per_page == 0 {
            return Err(Error::internal("a page needs room for at least one row"));
        }
        let page = page.max(1);
        let total = self.count(on).await?;
        let offset = (page - 1).saturating_mul(per_page).min(i64::MAX as u64);
        // Past the end there is nothing to ask for.
        let items = if offset < total {
            self.clone().limit(per_page).offset(offset).get(on).await?
        } else {
            Vec::new()
        };
        Ok(Page {
            items,
            total,
            page,
            per_page,
            pages: total.div_ceil(per_page),
        })
    }

    /// The page after (or before) a cursor, in the query's order with the key
    /// last so that no two rows tie. `None` or `""` is the first page. Index
    /// the order columns, and order by none that can be NULL. A cursor made
    /// for another order is [`Error::Invalid`].
    ///
    /// A query with joins or groups has no key that is sure to be unique, so it
    /// is refused: use [`Query::page`].
    pub async fn cursor(&self, on: &mut dyn Executor, per_page: u64, cursor: Option<&str>) -> Result<CursorPage<Row>> {
        if per_page == 0 {
            return Err(Error::internal("a page needs room for at least one row"));
        }
        if !self.joins.is_empty() || self.is_grouped() {
            return Err(Error::internal(
                "a query with joins or groups cannot be walked by cursor",
            ));
        }
        let mut order = self.order.clone();
        if !order.iter().any(|(column, _)| *column == self.key) {
            let descending = order.last().is_some_and(|(_, desc)| *desc);
            order.push((self.key.clone(), descending));
        }
        let position = match cursor.filter(|c| !c.is_empty()) {
            Some(cursor) => Some(page::decode(cursor, &order)?),
            None => None,
        };
        let backward = position.as_ref().is_some_and(|p| p.backward);
        let started = position.is_some();

        // Backward is the same walk with every direction flipped.
        let mut walk = self.clone();
        walk.order = order.iter().map(|(c, desc)| (c.clone(), *desc != backward)).collect();
        if let Some(position) = position {
            walk.conditions
                .list
                .push(Condition::After(walk.order.clone(), position.values));
        }
        if !walk.columns.is_empty() || !walk.raw_columns.is_empty() {
            for (column, _) in &order {
                if !walk.columns.contains(column) {
                    walk.columns.push(column.clone());
                }
            }
        }
        // One row more than a page says whether there is another.
        walk.limit = Some(per_page.saturating_add(1).min(i64::MAX as u64));
        walk.offset = 0;
        let mut items = match walk.get(on).await {
            Ok(items) => items,
            // A cursor is not signed, and a server refuses one whose values do
            // not suit the columns: PostgreSQL by type, MySQL by character set.
            // If the list reads without it, it was that.
            Err(error) if started && on.dialect() != Dialect::Sqlite => {
                walk.conditions.list.pop();
                return match walk.get(on).await {
                    Ok(_) => Err(page::refused()),
                    Err(_) => Err(error),
                };
            }
            Err(error) => return Err(error),
        };
        let more = items.len() as u64 > per_page;
        items.truncate(usize::try_from(per_page).unwrap_or(usize::MAX));
        if backward {
            items.reverse();
        }

        let (has_next, has_previous) = if backward { (started, more) } else { (more, started) };
        let next = match items.last() {
            Some(row) if has_next => Some(page::encode(&order, row, false)?),
            _ => None,
        };
        let previous = match items.first() {
            Some(row) if has_previous => Some(page::encode(&order, row, true)?),
            _ => None,
        };
        Ok(CursorPage {
            items,
            per_page,
            next,
            previous,
        })
    }

    pub async fn insert(&self, on: &mut dyn Executor, row: Vec<(&str, Value)>) -> Result<u64> {
        let dialect = on.dialect();
        let (sql, bindings) = self.compile_insert(dialect, vec![row])?;
        on.execute(&sql, bindings).await
    }

    /// `insert`, returning the `id` the database gave the row.
    pub async fn insert_id(&self, on: &mut dyn Executor, row: Vec<(&str, Value)>) -> Result<i64> {
        let dialect = on.dialect();
        // An id the caller chose is not one the database gives back everywhere.
        let chosen = row.iter().find_map(|(column, value)| match value {
            Value::Int(id) if *column == self.key => Some(*id),
            _ => None,
        });
        let (sql, bindings) = self.compile_insert(dialect, vec![row])?;
        match chosen {
            Some(id) => on.execute(&sql, bindings).await.map(|_| id),
            None => on.insert(&sql, bindings, &self.key).await,
        }
    }

    /// Many rows in as few statements as fit. Every row names the same columns
    /// in the same order. No transaction is opened: pass one to make it all or
    /// nothing.
    pub async fn insert_many(&self, on: &mut dyn Executor, rows: Vec<Vec<(&str, Value)>>) -> Result<u64> {
        let Some(width) = rows.first().map(Vec::len) else {
            return Ok(0);
        };
        let first: Vec<&str> = rows[0].iter().map(|(c, _)| *c).collect();
        // Checked before any is written.
        if rows
            .iter()
            .any(|row| !row.iter().map(|(c, _)| *c).eq(first.iter().copied()))
        {
            return Err(Error::internal("the rows of a bulk insert name different columns"));
        }
        let dialect = on.dialect();
        let raw: usize = self.sets.iter().map(|(_, raw)| raw.bindings.len()).sum();
        let per_statement = (PLACEHOLDERS / (width + raw).max(1)).max(1);
        let mut written = 0;
        let mut rows = rows.into_iter().peekable();
        while rows.peek().is_some() {
            let batch = rows.by_ref().take(per_statement).collect();
            let (sql, bindings) = self.compile_insert(dialect, batch)?;
            written += on.execute(&sql, bindings).await?;
        }
        Ok(written)
    }

    // Every row has the columns of the first.
    fn compile_insert(&self, dialect: Dialect, rows: Vec<Vec<(&str, Value)>>) -> Result<(String, Vec<Value>)> {
        self.check()?;
        let reads = !self.joins.is_empty() || self.is_grouped();
        if reads
            || !self.conditions.list.is_empty()
            || !self.order.is_empty()
            || self.limit.is_some()
            || self.offset != 0
        {
            return Err(Error::internal(
                "an insert takes no joins, groups, conditions, order or limit",
            ));
        }
        let Some(first) = rows.first().filter(|row| !row.is_empty() || !self.sets.is_empty()) else {
            return Err(Error::internal("an insert needs at least one column"));
        };
        let given: Vec<&str> = first.iter().map(|(c, _)| *c).collect();
        self.check_sets(&given)?;
        let mut names = given.iter().map(|c| dialect.name(c)).collect::<Result<Vec<_>>>()?;
        let mut places = vec!["?".to_owned(); given.len()];
        for (column, raw) in &self.sets {
            names.push(dialect.name(column)?);
            places.push(format!("({})", raw.sql));
        }
        let one = format!("({})", places.join(", "));
        let sql = format!(
            "INSERT INTO {} ({}) VALUES {}",
            dialect.name(&self.table)?,
            names.join(", "),
            vec![one; rows.len()].join(", ")
        );
        let mut bindings = Vec::new();
        for row in rows {
            bindings.extend(row.into_iter().map(|(_, v)| v));
            for (_, raw) in &self.sets {
                bindings.extend(raw.bindings.iter().cloned());
            }
        }
        Ok((sql, bindings))
    }

    // Each column set once, whether by a value or by hand.
    fn check_sets(&self, given: &[&str]) -> Result<()> {
        let mut seen: Vec<&str> = given.to_vec();
        for (column, _) in &self.sets {
            if seen.contains(&column.as_str()) {
                return Err(Error::internal(format!("the column \"{column}\" is set twice")));
            }
            seen.push(column);
        }
        Ok(())
    }

    // A read or delete has nothing to set.
    fn reads_only(&self) -> Result<()> {
        match self.sets.is_empty() {
            true => Ok(()),
            false => Err(Error::internal("set_raw goes with an insert or update")),
        }
    }

    /// Inserts the row, or where it meets a row with the same `conflict`
    /// columns, sets the `update` columns of that row to the values given.
    /// One statement, so two at once cannot both insert. `conflict` must be
    /// a unique or primary key; MySQL and MariaDB react to any unique key of
    /// the table and ignore which. They also count a changed row as two, so
    /// compare the result with 0 only.
    pub async fn upsert(
        &self,
        on: &mut dyn Executor,
        row: Vec<(&str, Value)>,
        conflict: &[&str],
        update: &[&str],
    ) -> Result<u64> {
        if update.is_empty() {
            return Err(Error::internal(
                "an upsert updates a column: use insert_missing to leave a row be",
            ));
        }
        let (sql, bindings) = self.compile_upsert(on.dialect(), row, conflict, update)?;
        on.execute(&sql, bindings).await
    }

    /// Inserts the row unless one with the same `conflict` columns is there,
    /// and then leaves that one as it is. Returns how many rows were
    /// inserted: 1 or 0, and on MySQL and MariaDB 0 or 1 as well.
    pub async fn insert_missing(
        &self,
        on: &mut dyn Executor,
        row: Vec<(&str, Value)>,
        conflict: &[&str],
    ) -> Result<u64> {
        let (sql, bindings) = self.compile_upsert(on.dialect(), row, conflict, &[])?;
        on.execute(&sql, bindings).await
    }

    // No columns to update means to leave the row there alone.
    fn compile_upsert(
        &self,
        dialect: Dialect,
        row: Vec<(&str, Value)>,
        conflict: &[&str],
        update: &[&str],
    ) -> Result<(String, Vec<Value>)> {
        if conflict.is_empty() {
            return Err(Error::internal("an upsert names the columns that make a row the same"));
        }
        if update
            .iter()
            .any(|c| !row.iter().any(|(given, _)| given == c) && !self.sets.iter().any(|(set, _)| set == c))
        {
            return Err(Error::internal("an upsert can only update a column it inserts"));
        }
        let (mut sql, bindings) = self.compile_insert(dialect, vec![row])?;
        let names = |columns: &[&str]| columns.iter().map(|c| dialect.name(c)).collect::<Result<Vec<_>>>();
        // MySQL does not send them, and they are checked all the same.
        let conflict = names(conflict)?;
        match dialect {
            Dialect::Sqlite | Dialect::Postgres => {
                sql.push_str(&format!(" ON CONFLICT ({})", conflict.join(", ")));
                match update.is_empty() {
                    true => sql.push_str(" DO NOTHING"),
                    false => {
                        let sets = names(update)?
                            .into_iter()
                            .map(|c| format!("{c} = excluded.{c}"))
                            .collect::<Vec<_>>();
                        sql.push_str(&format!(" DO UPDATE SET {}", sets.join(", ")));
                    }
                }
            }
            Dialect::Mysql => {
                let sets = match update.is_empty() {
                    // Sets a column to what it is: INSERT IGNORE would hide other mistakes too.
                    true => vec![format!("{0} = {0}", conflict[0])],
                    false => names(update)?
                        .into_iter()
                        .map(|c| format!("{c} = VALUES({c})"))
                        .collect::<Vec<_>>(),
                };
                sql.push_str(&format!(" ON DUPLICATE KEY UPDATE {}", sets.join(", ")));
            }
        }
        Ok((sql, bindings))
    }

    /// Refuses to run without a condition.
    pub async fn update(&self, on: &mut dyn Executor, changes: Vec<(&str, Value)>) -> Result<u64> {
        self.check_write()?;
        let dialect = on.dialect();
        let given: Vec<&str> = changes.iter().map(|(c, _)| *c).collect();
        self.check_sets(&given)?;
        if given.is_empty() && self.sets.is_empty() {
            return Err(Error::internal("an update needs at least one column"));
        }
        let mut sets = given
            .iter()
            .map(|c| Ok(format!("{} = ?", dialect.name(c)?)))
            .collect::<Result<Vec<_>>>()?;
        let mut bindings: Vec<Value> = changes.into_iter().map(|(_, v)| v).collect();
        for (column, raw) in &self.sets {
            sets.push(format!("{} = ({})", dialect.name(column)?, raw.sql));
            bindings.extend(raw.bindings.iter().cloned());
        }
        let mut sql = format!("UPDATE {} SET {}", dialect.name(&self.table)?, sets.join(", "));
        self.conditions.write_where(dialect, &mut sql, &mut bindings)?;
        on.execute(&sql, bindings).await
    }

    /// Refuses to run without a condition.
    pub async fn delete(&self, on: &mut dyn Executor) -> Result<u64> {
        self.check_write()?;
        self.reads_only()?;
        let dialect = on.dialect();
        let mut sql = format!("DELETE FROM {}", dialect.name(&self.table)?);
        let mut bindings = Vec::new();
        self.conditions.write_where(dialect, &mut sql, &mut bindings)?;
        on.execute(&sql, bindings).await
    }

    fn check(&self) -> Result<()> {
        let problem = self
            .invalid
            .as_ref()
            .or(self.conditions.invalid.as_ref())
            .or(self.havings.invalid.as_ref());
        if let Some(problem) = problem {
            return Err(Error::internal(problem));
        }
        if self.conditions.has_aggregate() {
            return Err(Error::internal("an aggregate is compared in having, not in a filter"));
        }
        if self.busy != Busy::Wait && self.lock.is_none() {
            return Err(Error::internal("no_wait and skip_locked go with a row lock"));
        }
        Ok(())
    }

    fn check_write(&self) -> Result<()> {
        self.check()?;
        // A condition every row meets, such as "not in nothing", does not count.
        if self.conditions.list.iter().all(Condition::matches_every_row) {
            return Err(Error::internal("an update or delete needs a condition"));
        }
        if !self.order.is_empty()
            || self.limit.is_some()
            || self.offset != 0
            || !self.columns.is_empty()
            || !self.raw_columns.is_empty()
        {
            return Err(Error::internal("an update or delete takes no columns, order or limit"));
        }
        if !self.joins.is_empty() || self.is_grouped() {
            return Err(Error::internal("an update or delete takes no joins or groups"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_bound_and_the_base_query_is_untouched() {
        let base = Query::table("notes").select(&["id", "title"]);
        let narrowed = base.clone().filter("id", ">", 3).order_by_desc("id").limit(5);

        let (sql, bindings) = narrowed.compile(Dialect::Sqlite).unwrap();

        assert_eq!(
            sql,
            "SELECT `id`, `title` FROM `notes` WHERE `id` > ? ORDER BY `id` DESC LIMIT 5"
        );
        assert_eq!(bindings, [Value::Int(3)]);
        assert_eq!(
            base.compile(Dialect::Postgres).unwrap().0,
            r#"SELECT "id", "title" FROM "notes""#
        );
    }

    #[test]
    fn lists_nulls_and_what_comes_after_a_row() {
        let mut query = Query::table("t")
            .filter_in("a", [1, 2])
            .filter_not_in("b", Vec::<i64>::new())
            .filter_null("c");
        query.conditions.list.push(Condition::After(
            vec![("d".into(), true), ("id".into(), false)],
            vec![Value::Int(5), Value::Int(9)],
        ));

        let (sql, bindings) = query.compile(Dialect::Sqlite).unwrap();

        assert_eq!(
            sql,
            "SELECT * FROM `t` WHERE `a` IN (?, ?) AND 1 = 1 AND `c` IS NULL AND `d` <= ? AND ((`d` < ?) OR (`d` = ? AND `id` > ?))"
        );
        assert_eq!(bindings, [1, 2, 5, 5, 5, 9].map(Value::Int));
        let everything = Query::table("t").filter_not_in("a", Vec::<i64>::new());
        assert!(everything.check_write().is_err());
    }

    #[test]
    fn groups_are_bracketed_so_that_or_stays_inside_them() {
        let query = Query::table("t")
            .filter("a", "=", 1)
            .filter_any(|any| {
                any.filter("b", "=", 2)
                    .filter_all(|all| all.filter_between("c", 3, 4).filter_null("d"))
            })
            .filter_not_between("e", 5, 6);

        let (sql, bindings) = query.compile(Dialect::Sqlite).unwrap();

        assert_eq!(
            sql,
            "SELECT * FROM `t` WHERE `a` = ? AND (`b` = ? OR (`c` BETWEEN ? AND ? AND `d` IS NULL)) \
             AND `e` NOT BETWEEN ? AND ?"
        );
        assert_eq!(bindings, [1, 2, 3, 4, 5, 6].map(Value::Int));

        let none = Query::table("t").filter_any(|any| any).filter_all(|all| all);
        assert_eq!(
            none.compile(Dialect::Sqlite).unwrap().0,
            "SELECT * FROM `t` WHERE 1 = 0 AND 1 = 1"
        );
    }

    #[test]
    fn a_write_needs_a_condition_that_leaves_some_row_out() {
        let nothing: [i64; 0] = [];
        for every_row in [
            Query::table("t"),
            Query::table("t").filter_all(|all| all),
            Query::table("t").filter_all(|all| all.filter_not_in("a", nothing)),
            Query::table("t").filter_any(|any| any.filter("a", "=", 1).filter_not_in("b", nothing)),
            Query::table("t").filter_any(|any| any.filter_all(|all| all)),
        ] {
            assert!(every_row.check_write().is_err());
        }
        for some_rows in [
            // Any of nothing is no row at all, which is safe to write to.
            Query::table("t").filter_any(|any| any),
            Query::table("t").filter_any(|any| any.filter("a", "=", 1).filter("a", "=", 2)),
            Query::table("t").filter_not_in("a", nothing).filter_between("b", 1, 2),
        ] {
            assert!(some_rows.check_write().is_ok());
        }
    }

    #[test]
    fn joins_and_groups_are_written_in_order() {
        let query = Query::table("customers AS c")
            .select(&["c.region", "o.*"])
            .aggregate(Aggregate::count(), "orders")
            .left_join_with("orders AS o", |join| {
                join.on("o.customer_id", "=", "c.id").filter("o.status", "=", "open")
            })
            .filter("c.id", ">", 1)
            .group_by(&["c.region"])
            .having(Aggregate::sum("o.total"), ">", 10);

        let (sql, bindings) = query.compile(Dialect::Postgres).unwrap();

        assert_eq!(
            sql,
            "SELECT \"c\".\"region\", \"o\".*, COUNT(1) AS \"orders\" FROM \"customers\" AS \"c\" \
             LEFT JOIN \"orders\" AS \"o\" ON \"o\".\"customer_id\" = \"c\".\"id\" AND \"o\".\"status\" = ? \
             WHERE \"c\".\"id\" > ? GROUP BY \"c\".\"region\" HAVING SUM(\"o\".\"total\") > ?"
        );
        assert_eq!(bindings, ["open".into(), Value::Int(1), Value::Int(10)]);
    }

    #[test]
    fn raw_sql_or_and_right_joins_are_written_in_place() {
        let query = Query::table("customers AS c")
            .select(&["c.region"])
            .select_raw(Raw::new("COALESCE(c.nickname, ?) AS shown").bind("none"))
            .aggregate(Aggregate::count(), "orders")
            .right_join_with("orders AS o", |join| {
                join.on_any(|any| {
                    any.on("o.customer_id", "=", "c.id")
                        .on_all(|all| all.on("o.agent_id", "=", "c.id").filter("o.status", "=", "agent"))
                })
                .on_raw(Raw::new("o.total > ? OR o.total < ?").bind(10).bind(-10))
            })
            .filter_raw(Raw::new("LOWER(c.region) = ?").bind("north"))
            .group_by(&["c.region"])
            .having(Aggregate::count(), ">", 1)
            .having_any(|any| {
                any.having(Aggregate::sum("o.total"), ">", 100)
                    .filter("c.region", "=", "south")
                    .filter_raw(Raw::new("MAX(o.total) > ?").bind(50))
            })
            .having_raw(Raw::new("MIN(o.total) >= 0"));

        let (sql, bindings) = query.compile(Dialect::Sqlite).unwrap();

        assert_eq!(
            sql,
            "SELECT `c`.`region`, COALESCE(c.nickname, ?) AS shown, COUNT(1) AS `orders` FROM `customers` AS `c` \
             RIGHT JOIN `orders` AS `o` ON (`o`.`customer_id` = `c`.`id` OR (`o`.`agent_id` = `c`.`id` AND `o`.`status` = ?)) \
             AND (o.total > ? OR o.total < ?) WHERE (LOWER(c.region) = ?) GROUP BY `c`.`region` \
             HAVING COUNT(1) > ? AND (SUM(`o`.`total`) > ? OR `c`.`region` = ? OR (MAX(o.total) > ?)) AND (MIN(o.total) >= 0)"
        );
        // In the order of the statement; the last raw binds nothing.
        let expected: [Value; 9] = [
            "none".into(),
            "agent".into(),
            10.into(),
            (-10).into(),
            "north".into(),
            1.into(),
            100.into(),
            "south".into(),
            50.into(),
        ];
        assert_eq!(bindings, expected);

        // A raw condition narrows a write; a raw column does not belong in one.
        let raw = Query::table("t").filter_raw(Raw::new("a = 1"));
        assert!(raw.check_write().is_ok());
        assert!(raw.select_raw(Raw::new("1")).check_write().is_err());
    }

    #[test]
    fn a_column_is_set_by_hand_after_the_values() {
        let stamped = Query::table("t").set_raw("made", Raw::new("CURRENT_TIMESTAMP"));
        let counted = stamped.clone().set_raw("n", Raw::new("? + ?").bind(1).bind(2));
        let rows = vec![vec![("a", Value::Int(7))], vec![("a", Value::Int(8))]];

        let (sql, bindings) = counted.compile_insert(Dialect::Sqlite, rows).unwrap();
        assert_eq!(
            sql,
            "INSERT INTO `t` (`a`, `made`, `n`) VALUES (?, (CURRENT_TIMESTAMP), (? + ?)), (?, (CURRENT_TIMESTAMP), (? + ?))"
        );
        let expected = [7, 1, 2, 8, 1, 2].map(Value::Int);
        assert_eq!(bindings, expected);

        // Only what is set by hand is enough for an insert.
        let (sql, bindings) = stamped.compile_insert(Dialect::Postgres, vec![vec![]]).unwrap();
        assert_eq!(sql, r#"INSERT INTO "t" ("made") VALUES ((CURRENT_TIMESTAMP))"#);
        assert!(bindings.is_empty());

        // An upsert may update a column set by hand.
        let (sql, _) = stamped
            .compile_upsert(Dialect::Mysql, vec![("a", Value::Int(1))], &["a"], &["made"])
            .unwrap();
        assert!(
            sql.ends_with(r#"ON DUPLICATE KEY UPDATE "made" = VALUES("made")"#),
            "{sql}"
        );

        // A column set twice, a read and an empty insert are refused.
        let twice = stamped.compile_insert(Dialect::Sqlite, vec![vec![("made", Value::Null)]]);
        assert!(twice.unwrap_err().to_string().contains("set twice"));
        assert!(
            stamped
                .clone()
                .set_raw("made", Raw::new("1"))
                .compile_insert(Dialect::Sqlite, vec![vec![]])
                .is_err()
        );
        assert!(stamped.compile(Dialect::Sqlite).is_err());
        assert!(Query::table("t").compile_insert(Dialect::Sqlite, vec![vec![]]).is_err());
        assert!(
            stamped
                .clone()
                .set_raw("bad name", Raw::new("1"))
                .compile_insert(Dialect::Sqlite, vec![vec![]])
                .is_err()
        );
    }

    #[test]
    fn a_lock_can_fail_or_skip_instead_of_waiting() {
        let query = Query::table("jobs").filter("queue", "=", "mail").limit(1);
        for (dialect, update_fail, update_skip, shared_fail, shared_skip) in [
            (Dialect::Sqlite, "", "", "", ""),
            (
                Dialect::Postgres,
                " FOR UPDATE NOWAIT",
                " FOR UPDATE SKIP LOCKED",
                " FOR SHARE NOWAIT",
                " FOR SHARE SKIP LOCKED",
            ),
            (
                Dialect::Mysql,
                " FOR UPDATE NOWAIT",
                " FOR UPDATE SKIP LOCKED",
                " FOR SHARE NOWAIT",
                " FOR SHARE SKIP LOCKED",
            ),
        ] {
            let plain = query.compile(dialect).unwrap().0;
            let locked = |q: Query| q.compile(dialect).unwrap().0;
            assert_eq!(
                locked(query.clone().lock_for_update().no_wait()),
                format!("{plain}{update_fail}")
            );
            assert_eq!(
                locked(query.clone().skip_locked().lock_for_update()),
                format!("{plain}{update_skip}")
            );
            assert_eq!(
                locked(query.clone().lock_shared().no_wait()),
                format!("{plain}{shared_fail}")
            );
            assert_eq!(
                locked(query.clone().lock_shared().skip_locked()),
                format!("{plain}{shared_skip}")
            );
            // Without a lock there is nothing to wait for.
            assert!(query.clone().skip_locked().compile(dialect).is_err());
            assert!(query.clone().no_wait().compile(dialect).is_err());
        }
    }

    #[test]
    fn hostile_names_operators_and_null_comparisons_are_refused() {
        for query in [
            Query::table("notes; DROP TABLE x"),
            Query::table("notes").order_by("id desc--"),
            Query::table("notes").filter("id", "= 1 OR 1", 1),
            Query::table("notes").filter("id", "=", None::<i64>),
            Query::table("notes AS n; DROP TABLE x"),
            Query::table("notes").select(&["id AS a.b"]),
            Query::table("notes").select(&["count(1)"]),
            Query::table("notes").join("tags", "tags.id", "= 1 OR", "notes.id"),
            Query::table("notes").join_with("tags", |join| join),
            Query::table("notes").group_by(&["id; --"]),
            Query::table("notes").aggregate(Aggregate::sum("*"), "total"),
            Query::table("notes").aggregate(Aggregate::count(), "a b"),
            Query::table("notes").filter_column("id", "||", "title"),
            Query::table("notes").filter_between("id", None::<i64>, 2),
            Query::table("notes").filter_not_between("id", 1, None::<i64>),
            Query::table("notes; --").filter_between("id", 1, 2),
            Query::table("notes").filter_any(|any| any.filter("id) OR (1", "=", 1)),
            Query::table("notes").filter_any(|any| any.filter_all(|all| all.filter("id", "=", None::<i64>))),
            // An aggregate belongs in having, and a join's OR checks what it holds.
            Query::table("notes").filter_any(|any| any.having(Aggregate::count(), ">", 1)),
            Query::table("notes").having_any(|any| any.having(Aggregate::count(), ">", None::<i64>)),
            Query::table("notes").having_any(|any| any.having(Aggregate::count(), "; --", 1)),
            Query::table("notes").join_with("tags", |join| join.on_any(|any| any.on("a", "=", "b; --"))),
            Query::table("notes").right_join("tags", "tags.id", "=", "notes.id OR 1"),
        ] {
            assert!(query.compile(Dialect::Sqlite).is_err());
        }
    }
}
