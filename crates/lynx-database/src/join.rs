//! The parts of a query that only a read has: joins and aggregates.

use lynx_core::Result;

use crate::conditions::Condition;
use crate::{Conditions, Dialect, Raw, Value};

/// What a join matches rows on, as given to [`Query::join_with`],
/// [`Query::left_join_with`] and [`Query::right_join_with`]. All of it has to
/// hold; [`JoinClause::on_any`] is how `OR` is written.
///
/// [`Query::join_with`]: crate::Query::join_with
/// [`Query::left_join_with`]: crate::Query::left_join_with
/// [`Query::right_join_with`]: crate::Query::right_join_with
#[derive(Clone, Default)]
#[must_use]
pub struct JoinClause {
    conditions: Conditions,
}

impl JoinClause {
    /// One column compared with another. Both are names, never values.
    pub fn on(mut self, first: &str, op: &str, second: &str) -> Self {
        self.conditions = self.conditions.filter_column(first, op, second);
        self
    }

    /// A column compared with a value. In a left join this narrows what is
    /// matched, where a `filter` on the query would drop the rows with no match.
    pub fn filter(mut self, column: &str, op: &str, value: impl Into<Value>) -> Self {
        self.conditions = self.conditions.filter(column, op, value);
        self
    }

    /// At least one of a group, in brackets:
    /// `on_any(|any| any.on("m.sender_id", "=", "u.id").on("m.receiver_id", "=", "u.id"))`.
    /// A group with nothing in it matches no row.
    pub fn on_any(self, group: impl FnOnce(JoinClause) -> JoinClause) -> Self {
        self.grouped(Condition::Any, group(JoinClause::default()))
    }

    /// Every one of a group, which inside [`JoinClause::on_any`] is how
    /// `a OR (b AND c)` is written.
    pub fn on_all(self, group: impl FnOnce(JoinClause) -> JoinClause) -> Self {
        self.grouped(Condition::All, group(JoinClause::default()))
    }

    fn grouped(mut self, kind: fn(Vec<Condition>) -> Condition, group: JoinClause) -> Self {
        self.conditions = self.conditions.grouped(kind, group.conditions);
        self
    }

    /// SQL written by hand, in brackets. See [`Raw`].
    pub fn on_raw(mut self, raw: Raw) -> Self {
        self.conditions = self.conditions.filter_raw(raw);
        self
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum JoinKind {
    Inner,
    Left,
    Right,
}

#[derive(Clone)]
pub(crate) struct Join {
    pub kind: JoinKind,
    pub table: String,
    pub clause: JoinClause,
}

impl Join {
    // A join with nothing to match on would pair every row with every other.
    pub fn problem(&self) -> Option<String> {
        match self.clause.conditions.list.is_empty() {
            true => Some(format!("the join of \"{}\" has no condition", self.table)),
            false => self.clause.conditions.invalid.clone(),
        }
    }

    pub fn write(&self, dialect: Dialect, sql: &mut String, bindings: &mut Vec<Value>) -> Result<()> {
        sql.push_str(match self.kind {
            JoinKind::Inner => " INNER JOIN ",
            JoinKind::Left => " LEFT JOIN ",
            JoinKind::Right => " RIGHT JOIN ",
        });
        sql.push_str(&dialect.table(&self.table)?);
        self.clause.conditions.write_clause(" ON ", dialect, sql, bindings)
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
