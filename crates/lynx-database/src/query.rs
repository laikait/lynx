use lynx_core::{Error, Result};
use serde::de::DeserializeOwned;

use crate::grammar::operator;
use crate::page::{self, CursorPage, Page};
use crate::{Dialect, Executor, Row, Value};

// The most values one statement of a bulk insert binds.
const PLACEHOLDERS: usize = 999;

#[derive(Clone)]
enum Condition {
    Compare(String, &'static str, Value),
    In(String, bool, Vec<Value>),
    Null(String, bool),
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
    conditions: Vec<Condition>,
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
            conditions: Vec::new(),
            key: "id".to_owned(),
            order: Vec::new(),
            limit: None,
            offset: 0,
            invalid: None,
        }
    }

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
        let columns = if self.columns.is_empty() {
            "*".to_owned()
        } else {
            self.columns
                .iter()
                .map(|c| dialect.name(c))
                .collect::<Result<Vec<_>>>()?
                .join(", ")
        };
        self.write_select(dialect, &columns)
    }

    // Whether nothing has been said about which columns to read.
    pub(crate) fn selects_every_column(&self) -> bool {
        self.columns.is_empty()
    }

    // The whole SELECT, of what is given in place of a list of columns.
    fn write_select(&self, dialect: Dialect, columns: &str) -> Result<(String, Vec<Value>)> {
        self.check()?;
        let mut sql = format!("SELECT {columns} FROM {}", dialect.name(&self.table)?);
        let mut bindings = Vec::new();
        self.write_conditions(dialect, &mut sql, &mut bindings)?;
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

    /// How many rows match, whatever the order, limit or offset.
    pub async fn count(&self, on: &mut dyn Executor) -> Result<u64> {
        self.check()?;
        let dialect = on.dialect();
        let mut sql = format!("SELECT COUNT(1) AS \"total\" FROM {}", dialect.name(&self.table)?);
        let mut bindings = Vec::new();
        self.write_conditions(dialect, &mut sql, &mut bindings)?;
        let rows = on.fetch(&sql, bindings).await?;
        let row = rows.first().ok_or_else(|| Error::internal("a count returned no row"))?;
        u64::try_from(row.int("total")?).map_err(Error::internal)
    }

    /// Whether [`Query::first`] would find a row, reading none of its columns.
    pub async fn exists(&self, on: &mut dyn Executor) -> Result<bool> {
        let (sql, bindings) = self.clone().limit(1).write_select(on.dialect(), "1 AS \"found\"")?;
        Ok(!on.fetch(&sql, bindings).await?.is_empty())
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
    pub async fn cursor(&self, on: &mut dyn Executor, per_page: u64, cursor: Option<&str>) -> Result<CursorPage<Row>> {
        if per_page == 0 {
            return Err(Error::internal("a page needs room for at least one row"));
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
        if !self.conditions.is_empty() || !self.order.is_empty() || self.limit.is_some() || self.offset != 0 {
            return Err(Error::internal("an insert takes no conditions, order or limit"));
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
    fn hostile_names_operators_and_null_comparisons_are_refused() {
        for query in [
            Query::table("notes; DROP TABLE x"),
            Query::table("notes").order_by("id desc--"),
            Query::table("notes").filter("id", "= 1 OR 1", 1),
            Query::table("notes").filter("id", "=", None::<i64>),
        ] {
            assert!(query.compile(Dialect::Sqlite).is_err());
        }
    }
}
