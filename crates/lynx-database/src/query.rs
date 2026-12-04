use lynx_core::{Error, Result};
use serde::de::DeserializeOwned;

use crate::grammar::operator;
use crate::join::Join;
use crate::page::{self, CursorPage, Page};
use crate::{Aggregate, Dialect, Executor, JoinClause, Row, Value};

// The most values one statement of a bulk insert binds.
const PLACEHOLDERS: usize = 999;

#[derive(Clone)]
enum Condition {
    Compare(String, &'static str, Value),
    In(String, bool, Vec<Value>),
    Null(String, bool),
    // One column compared with another.
    Columns(String, &'static str, String),
    // The rows after a boundary in an order: (column, descending) and its value.
    After(Vec<(String, bool)>, Vec<Value>),
}

/// An immutable query builder: every method returns a new query. Values are
/// always bound; names and operators are checked.
#[derive(Clone)]
#[must_use]
pub struct Query {
    table: String,
    columns: Vec<String>,
    // Selected after the columns, each under its name.
    aggregates: Vec<(Aggregate, String)>,
    joins: Vec<Join>,
    conditions: Vec<Condition>,
    groups: Vec<String>,
    havings: Vec<(Aggregate, &'static str, Value)>,
    // The unique column that breaks ties when walking by cursor.
    key: String,
    order: Vec<(String, bool)>,
    limit: Option<u64>,
    offset: u64,
    // The first mistake made while building, reported when the query runs.
    invalid: Option<String>,
}

impl Query {
    pub fn table(table: &str) -> Self {
        Self {
            table: table.to_owned(),
            columns: Vec::new(),
            aggregates: Vec::new(),
            joins: Vec::new(),
            conditions: Vec::new(),
            groups: Vec::new(),
            havings: Vec::new(),
            key: "id".to_owned(),
            order: Vec::new(),
            limit: None,
            offset: 0,
            invalid: None,
        }
    }

    /// The columns to read: `name`, `orders.total`, `orders.*` or
    /// `total AS amount`. None means all of them.
    pub fn select(mut self, columns: &[&str]) -> Self {
        self.columns = columns.iter().map(|c| (*c).to_owned()).collect();
        self
    }

    pub fn filter(mut self, column: &str, op: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        match operator(op) {
            Ok(_) if value == Value::Null => self.invalid = Some(format!("{column} compared with NULL")),
            Ok(op) => self.conditions.push(Condition::Compare(column.to_owned(), op, value)),
            Err(error) => self.invalid = Some(error.to_string()),
        }
        self
    }

    /// Any of these. An empty list matches no row.
    pub fn filter_in<V: Into<Value>>(self, column: &str, values: impl IntoIterator<Item = V>) -> Self {
        self.filter_list(column, false, values.into_iter().map(Into::into).collect())
    }

    /// None of these. An empty list excludes no row.
    pub fn filter_not_in<V: Into<Value>>(self, column: &str, values: impl IntoIterator<Item = V>) -> Self {
        self.filter_list(column, true, values.into_iter().map(Into::into).collect())
    }

    fn filter_list(mut self, column: &str, negated: bool, values: Vec<Value>) -> Self {
        if values.contains(&Value::Null) {
            self.invalid = Some(format!("{column} compared with NULL"));
        }
        self.conditions.push(Condition::In(column.to_owned(), negated, values));
        self
    }

    pub fn filter_null(mut self, column: &str) -> Self {
        self.conditions.push(Condition::Null(column.to_owned(), false));
        self
    }

    pub fn filter_not_null(mut self, column: &str) -> Self {
        self.conditions.push(Condition::Null(column.to_owned(), true));
        self
    }

    /// One column compared with another: `filter_column("updated_at", ">",
    /// "created_at")`.
    pub fn filter_column(mut self, first: &str, op: &str, second: &str) -> Self {
        match operator(op) {
            Ok(op) => self
                .conditions
                .push(Condition::Columns(first.to_owned(), op, second.to_owned())),
            Err(error) => self.invalid = Some(error.to_string()),
        }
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
        self.joining(false, table, clause(JoinClause::default()))
    }

    /// Every row on the left, the other side's columns `NULL` where nothing
    /// matched.
    pub fn left_join(self, table: &str, first: &str, op: &str, second: &str) -> Self {
        self.left_join_with(table, |join| join.on(first, op, second))
    }

    /// [`Query::left_join`] on more than one thing.
    pub fn left_join_with(self, table: &str, clause: impl FnOnce(JoinClause) -> JoinClause) -> Self {
        self.joining(true, table, clause(JoinClause::default()))
    }

    fn joining(mut self, left: bool, table: &str, clause: JoinClause) -> Self {
        let join = Join {
            left,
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
    /// column is a `filter`.
    pub fn having(mut self, aggregate: Aggregate, op: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        match operator(op) {
            Ok(_) if value == Value::Null => self.invalid = Some("an aggregate compared with NULL".to_owned()),
            Ok(op) => self.havings.push((aggregate, op, value)),
            Err(error) => self.invalid = Some(error.to_string()),
        }
        self
    }

    // Whether a result row is something other than a row of the tables.
    fn is_grouped(&self) -> bool {
        !(self.aggregates.is_empty() && self.groups.is_empty() && self.havings.is_empty())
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

    pub fn compile(&self, dialect: Dialect) -> Result<(String, Vec<Value>)> {
        let mut columns = self
            .columns
            .iter()
            .map(|c| dialect.column(c))
            .collect::<Result<Vec<_>>>()?;
        for (aggregate, name) in &self.aggregates {
            columns.push(format!("{} AS {}", aggregate.write(dialect)?, dialect.alias(name)?));
        }
        if columns.is_empty() {
            columns.push("*".to_owned());
        }
        self.write_select(dialect, &columns.join(", "))
    }

    // Whether nothing has been said about which columns to read.
    pub(crate) fn selects_every_column(&self) -> bool {
        self.columns.is_empty() && self.aggregates.is_empty()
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
        sql.push_str(&format!(" FROM {}", dialect.table(&self.table)?));
        for join in &self.joins {
            join.write(dialect, sql, bindings)?;
        }
        self.write_conditions(dialect, sql, bindings)?;
        if !self.groups.is_empty() {
            let groups = self
                .groups
                .iter()
                .map(|c| dialect.name(c))
                .collect::<Result<Vec<_>>>()?;
            sql.push_str(&format!(" GROUP BY {}", groups.join(", ")));
        }
        for (index, (aggregate, op, value)) in self.havings.iter().enumerate() {
            sql.push_str(if index == 0 { " HAVING " } else { " AND " });
            sql.push_str(&format!("{} {op} ?", aggregate.write(dialect)?));
            bindings.push(value.clone());
        }
        Ok(())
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
                .push(Condition::After(walk.order.clone(), position.values));
        }
        if !walk.columns.is_empty() {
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
                walk.conditions.pop();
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
        let per_statement = (PLACEHOLDERS / width.max(1)).max(1);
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
        if reads || !self.conditions.is_empty() || !self.order.is_empty() || self.limit.is_some() || self.offset != 0 {
            return Err(Error::internal(
                "an insert takes no joins, groups, conditions, order or limit",
            ));
        }
        let Some(first) = rows.first().filter(|row| !row.is_empty()) else {
            return Err(Error::internal("an insert needs at least one column"));
        };
        let names = first.iter().map(|(c, _)| dialect.name(c)).collect::<Result<Vec<_>>>()?;
        let one = format!("({})", vec!["?"; first.len()].join(", "));
        let sql = format!(
            "INSERT INTO {} ({}) VALUES {}",
            dialect.name(&self.table)?,
            names.join(", "),
            vec![one; rows.len()].join(", ")
        );
        Ok((sql, rows.into_iter().flatten().map(|(_, v)| v).collect()))
    }

    /// Refuses to run without a condition.
    pub async fn update(&self, on: &mut dyn Executor, changes: Vec<(&str, Value)>) -> Result<u64> {
        self.check_write()?;
        let dialect = on.dialect();
        let sets = changes
            .iter()
            .map(|(c, _)| Ok(format!("{} = ?", dialect.name(c)?)))
            .collect::<Result<Vec<_>>>()?;
        let mut sql = format!("UPDATE {} SET {}", dialect.name(&self.table)?, sets.join(", "));
        let mut bindings: Vec<Value> = changes.into_iter().map(|(_, v)| v).collect();
        self.write_conditions(dialect, &mut sql, &mut bindings)?;
        on.execute(&sql, bindings).await
    }

    /// Refuses to run without a condition.
    pub async fn delete(&self, on: &mut dyn Executor) -> Result<u64> {
        self.check_write()?;
        let dialect = on.dialect();
        let mut sql = format!("DELETE FROM {}", dialect.name(&self.table)?);
        let mut bindings = Vec::new();
        self.write_conditions(dialect, &mut sql, &mut bindings)?;
        on.execute(&sql, bindings).await
    }

    fn check(&self) -> Result<()> {
        match &self.invalid {
            Some(problem) => Err(Error::internal(problem)),
            None => Ok(()),
        }
    }

    fn check_write(&self) -> Result<()> {
        self.check()?;
        // "Not in nothing" is every row, so it does not count as a condition.
        if self
            .conditions
            .iter()
            .all(|c| matches!(c, Condition::In(_, true, values) if values.is_empty()))
        {
            return Err(Error::internal("an update or delete needs a condition"));
        }
        if !self.order.is_empty() || self.limit.is_some() || self.offset != 0 || !self.columns.is_empty() {
            return Err(Error::internal("an update or delete takes no columns, order or limit"));
        }
        if !self.joins.is_empty() || self.is_grouped() {
            return Err(Error::internal("an update or delete takes no joins or groups"));
        }
        Ok(())
    }

    fn write_conditions(&self, dialect: Dialect, sql: &mut String, bindings: &mut Vec<Value>) -> Result<()> {
        for (index, condition) in self.conditions.iter().enumerate() {
            sql.push_str(if index == 0 { " WHERE " } else { " AND " });
            match condition {
                Condition::Compare(column, op, value) => {
                    sql.push_str(&format!("{} {op} ?", dialect.name(column)?));
                    bindings.push(value.clone());
                }
                Condition::In(column, negated, values) => {
                    let column = dialect.name(column)?;
                    if values.is_empty() {
                        sql.push_str(if *negated { "1 = 1" } else { "1 = 0" });
                    } else {
                        let not = if *negated { "NOT " } else { "" };
                        let marks = vec!["?"; values.len()].join(", ");
                        sql.push_str(&format!("{column} {not}IN ({marks})"));
                        bindings.extend(values.iter().cloned());
                    }
                }
                Condition::Null(column, negated) => {
                    let not = if *negated { "NOT " } else { "" };
                    sql.push_str(&format!("{} IS {not}NULL", dialect.name(column)?));
                }
                Condition::Columns(first, op, second) => {
                    sql.push_str(&format!("{} {op} {}", dialect.name(first)?, dialect.name(second)?));
                }
                Condition::After(order, values) => write_after(dialect, order, values, sql, bindings)?,
            }
        }
        Ok(())
    }
}

// (a > ?) OR (a = ? AND b > ?), each column in its own direction. A planner does
// not seek into an index through an OR, so, as LPHP does, the first column also
// gets a plain bound of its own.
fn write_after(
    dialect: Dialect,
    order: &[(String, bool)],
    values: &[Value],
    sql: &mut String,
    bindings: &mut Vec<Value>,
) -> Result<()> {
    let (first, descending) = &order[0];
    let bound = if *descending { "<=" } else { ">=" };
    sql.push_str(&format!("{} {bound} ? AND (", dialect.name(first)?));
    bindings.push(values[0].clone());
    for (index, (column, descending)) in order.iter().enumerate() {
        sql.push_str(if index == 0 { "(" } else { " OR (" });
        for (previous, (equal, _)) in order[..index].iter().enumerate() {
            sql.push_str(&format!("{} = ? AND ", dialect.name(equal)?));
            bindings.push(values[previous].clone());
        }
        let past = if *descending { "<" } else { ">" };
        sql.push_str(&format!("{} {past} ?)", dialect.name(column)?));
        bindings.push(values[index].clone());
    }
    sql.push(')');
    Ok(())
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
        query.conditions.push(Condition::After(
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
        ] {
            assert!(query.compile(Dialect::Sqlite).is_err());
        }
    }
}
