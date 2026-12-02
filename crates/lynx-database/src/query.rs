use lynx_core::{Error, Result};

use crate::grammar::operator;
use crate::{Dialect, Executor, Row, Value};

/// An immutable query builder: every method returns a new query. Values are
/// always bound; names and operators are checked.
#[derive(Clone)]
#[must_use]
pub struct Query {
    table: String,
    columns: Vec<String>,
    conditions: Vec<(String, &'static str, Value)>,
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
            Ok(op) => self.conditions.push((column.to_owned(), op, value)),
            Err(error) => self.invalid = Some(error.to_string()),
        }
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
        self.check()?;
        let columns = if self.columns.is_empty() {
            "*".to_owned()
        } else {
            self.columns
                .iter()
                .map(|c| dialect.name(c))
                .collect::<Result<Vec<_>>>()?
                .join(", ")
        };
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
            (None, offset) => sql.push_str(&format!(" LIMIT -1 OFFSET {offset}")),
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

    pub async fn insert(&self, on: &mut dyn Executor, row: Vec<(&str, Value)>) -> Result<u64> {
        self.check()?;
        if !self.conditions.is_empty() || !self.order.is_empty() || self.limit.is_some() || self.offset != 0 {
            return Err(Error::internal("an insert takes no conditions, order or limit"));
        }
        if row.is_empty() {
            return Err(Error::internal("an insert needs at least one column"));
        }
        let dialect = on.dialect();
        let names = row.iter().map(|(c, _)| dialect.name(c)).collect::<Result<Vec<_>>>()?;
        let sql = format!(
            "INSERT INTO {} ({}) VALUES ({})",
            dialect.name(&self.table)?,
            names.join(", "),
            vec!["?"; row.len()].join(", ")
        );
        on.execute(&sql, row.into_iter().map(|(_, v)| v).collect()).await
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
        if self.conditions.is_empty() {
            return Err(Error::internal("an update or delete needs a condition"));
        }
        if !self.order.is_empty() || self.limit.is_some() || self.offset != 0 || !self.columns.is_empty() {
            return Err(Error::internal("an update or delete takes no columns, order or limit"));
        }
        Ok(())
    }

    fn write_conditions(&self, dialect: Dialect, sql: &mut String, bindings: &mut Vec<Value>) -> Result<()> {
        for (index, (column, op, value)) in self.conditions.iter().enumerate() {
            sql.push_str(if index == 0 { " WHERE " } else { " AND " });
            sql.push_str(&format!("{} {op} ?", dialect.name(column)?));
            bindings.push(value.clone());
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
            r#"SELECT "id", "title" FROM "notes" WHERE "id" > ? ORDER BY "id" DESC LIMIT 5"#
        );
        assert_eq!(bindings, [Value::Int(3)]);
        assert_eq!(
            base.compile(Dialect::Sqlite).unwrap().0,
            r#"SELECT "id", "title" FROM "notes""#
        );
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
