//! The parts of a query that only a read has: joins and aggregates.

use lynx_core::Result;

use crate::grammar::operator;
use crate::{Dialect, Value};

/// What a join matches rows on, as given to [`Query::join_with`] and
/// [`Query::left_join_with`]. All of it has to hold.
///
/// [`Query::join_with`]: crate::Query::join_with
/// [`Query::left_join_with`]: crate::Query::left_join_with
#[derive(Clone, Default)]
#[must_use]
pub struct JoinClause {
    conditions: Vec<On>,
    invalid: Option<String>,
}

#[derive(Clone)]
enum On {
    Columns(String, &'static str, String),
    Value(String, &'static str, Value),
}

impl JoinClause {
    /// One column compared with another. Both are names, never values.
    pub fn on(mut self, first: &str, op: &str, second: &str) -> Self {
        match operator(op) {
            Ok(op) => self
                .conditions
                .push(On::Columns(first.to_owned(), op, second.to_owned())),
            Err(error) => self.invalid = Some(error.to_string()),
        }
        self
    }

    /// A column compared with a value. In a left join this narrows what is
    /// matched, where a `filter` on the query would drop the rows with no match.
    pub fn filter(mut self, column: &str, op: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        match operator(op) {
            Ok(_) if value == Value::Null => self.invalid = Some(format!("{column} compared with NULL")),
            Ok(op) => self.conditions.push(On::Value(column.to_owned(), op, value)),
            Err(error) => self.invalid = Some(error.to_string()),
        }
        self
    }
}

#[derive(Clone)]
pub(crate) struct Join {
    pub left: bool,
    pub table: String,
    pub clause: JoinClause,
}

impl Join {
    // A join with nothing to match on would pair every row with every other.
    pub fn problem(&self) -> Option<String> {
        match self.clause.conditions.is_empty() {
            true => Some(format!("the join of \"{}\" has no condition", self.table)),
            false => self.clause.invalid.clone(),
        }
    }

    pub fn write(&self, dialect: Dialect, sql: &mut String, bindings: &mut Vec<Value>) -> Result<()> {
        sql.push_str(if self.left { " LEFT JOIN " } else { " INNER JOIN " });
        sql.push_str(&dialect.table(&self.table)?);
        for (index, on) in self.clause.conditions.iter().enumerate() {
            sql.push_str(if index == 0 { " ON " } else { " AND " });
            match on {
                On::Columns(first, op, second) => {
                    sql.push_str(&format!("{} {op} {}", dialect.name(first)?, dialect.name(second)?));
                }
                On::Value(column, op, value) => {
                    sql.push_str(&format!("{} {op} ?", dialect.name(column)?));
                    bindings.push(value.clone());
                }
            }
        }
        Ok(())
    }
}

/// `COUNT`, `SUM`, `AVG`, `MIN` or `MAX`, to select with [`Query::aggregate`]
/// or compare with [`Query::having`].
///
/// [`Query::aggregate`]: crate::Query::aggregate
/// [`Query::having`]: crate::Query::having
#[derive(Clone)]
#[must_use]
pub struct Aggregate {
    function: &'static str,
    // None counts rows.
    column: Option<String>,
}

impl Aggregate {
    fn of(function: &'static str, column: &str) -> Self {
        Self {
            function,
            column: Some(column.to_owned()),
        }
    }

    /// How many rows.
    pub fn count() -> Self {
        Self {
            function: "COUNT",
            column: None,
        }
    }

    /// How many rows have a value in the column.
    pub fn count_of(column: &str) -> Self {
        Self::of("COUNT", column)
    }

    pub fn sum(column: &str) -> Self {
        Self::of("SUM", column)
    }

    pub fn avg(column: &str) -> Self {
        Self::of("AVG", column)
    }

    pub fn min(column: &str) -> Self {
        Self::of("MIN", column)
    }

    pub fn max(column: &str) -> Self {
        Self::of("MAX", column)
    }

    pub(crate) fn write(&self, dialect: Dialect) -> Result<String> {
        let of = match &self.column {
            Some(column) => dialect.name(column)?,
            // Not `*`, which marks a statement whose columns may change.
            None => "1".to_owned(),
        };
        Ok(format!("{}({of})", self.function))
    }
}
