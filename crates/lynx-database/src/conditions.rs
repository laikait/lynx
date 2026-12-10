//! The conditions of a WHERE, HAVING or ON clause, the groups that put `OR`
//! between them, and SQL written by hand.

use lynx_core::Result;

use crate::grammar::operator;
use crate::{Aggregate, Dialect, Value};

/// SQL written by hand, for what the builder has no method for:
///
/// ```ignore
/// Query::table("users")
///     .select_raw(Raw::new("LOWER(email) AS address"))
///     .filter_raw(Raw::new("LOWER(email) = LOWER(?)").bind(&email))
/// ```
///
/// The one place a query writes a caller's text into the statement, so the
/// one place injection can come back in. The SQL has to be a literal in the
/// code, `&'static str`, so that nothing that arrived in a request can be
/// passed as SQL by mistake; values go in with [`Raw::bind`], one for each
/// `?` in order. Names in it are not quoted or checked. A condition is put in
/// brackets, so an `OR` inside it stays inside it.
#[derive(Clone, Debug)]
#[must_use]
pub struct Raw {
    pub(crate) sql: &'static str,
    pub(crate) bindings: Vec<Value>,
}

impl Raw {
    pub fn new(sql: &'static str) -> Self {
        Self {
            sql,
            bindings: Vec::new(),
        }
    }

    /// The value for the next `?`.
    pub fn bind(mut self, value: impl Into<Value>) -> Self {
        self.bindings.push(value.into());
        self
    }
}

#[derive(Clone)]
pub(crate) enum Condition {
    Compare(String, &'static str, Value),
    In(String, bool, Vec<Value>),
    Null(String, bool),
    Between(String, bool, Value, Value),
    // One column compared with another.
    Columns(String, &'static str, String),
    // All of a group, or any of it.
    All(Vec<Condition>),
    Any(Vec<Condition>),
    // The rows after a boundary in an order: (column, descending) and its value.
    After(Vec<(String, bool)>, Vec<Value>),
    // An aggregate compared with a value, which only HAVING can say.
    Aggregate(Aggregate, &'static str, Value),
    Raw(Raw),
}

impl Condition {
    // Whether it holds for every row whatever the row says, so that an update or
    // delete cannot count it as narrowing anything.
    pub fn matches_every_row(&self) -> bool {
        match self {
            // Not in nothing.
            Condition::In(_, true, values) => values.is_empty(),
            Condition::All(group) => group.iter().all(Condition::matches_every_row),
            Condition::Any(group) => group.iter().any(Condition::matches_every_row),
            _ => false,
        }
    }

    // Whether it compares an aggregate anywhere, which a WHERE cannot.
    pub fn has_aggregate(&self) -> bool {
        match self {
            Condition::Aggregate(..) => true,
            Condition::All(group) | Condition::Any(group) => group.iter().any(Condition::has_aggregate),
            _ => false,
        }
    }

    fn write(&self, dialect: Dialect, sql: &mut String, bindings: &mut Vec<Value>) -> Result<()> {
        match self {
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
            Condition::Between(column, negated, low, high) => {
                let not = if *negated { "NOT " } else { "" };
                sql.push_str(&format!("{} {not}BETWEEN ? AND ?", dialect.name(column)?));
                bindings.extend([low.clone(), high.clone()]);
            }
            Condition::Columns(first, op, second) => {
                sql.push_str(&format!("{} {op} {}", dialect.name(first)?, dialect.name(second)?));
            }
            Condition::All(group) => write_group(dialect, group, " AND ", "1 = 1", sql, bindings)?,
            Condition::Any(group) => write_group(dialect, group, " OR ", "1 = 0", sql, bindings)?,
            Condition::After(order, values) => write_after(dialect, order, values, sql, bindings)?,
            Condition::Aggregate(aggregate, op, value) => {
                sql.push_str(&format!("{} {op} ?", aggregate.write(dialect)?));
                bindings.push(value.clone());
            }
            Condition::Raw(raw) => {
                sql.push_str(&format!("({})", raw.sql));
                bindings.extend(raw.bindings.iter().cloned());
            }
        }
        Ok(())
    }
}

/// Conditions to be grouped, as given to [`Query::filter_any`] and
/// [`Query::filter_all`]. Each method is the one of the same name on the query.
///
/// [`Query::filter_any`]: crate::Query::filter_any
/// [`Query::filter_all`]: crate::Query::filter_all
#[derive(Clone, Default)]
#[must_use]
pub struct Conditions {
    pub(crate) list: Vec<Condition>,
    // The first mistake made while building.
    pub(crate) invalid: Option<String>,
}

impl Conditions {
    pub fn filter(mut self, column: &str, op: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        match operator(op) {
            Ok(_) if value == Value::Null => self.refuse(format!("{column} compared with NULL")),
            Ok(op) => self.list.push(Condition::Compare(column.to_owned(), op, value)),
            Err(error) => self.refuse(error.to_string()),
        }
        self
    }

    pub fn filter_in<V: Into<Value>>(self, column: &str, values: impl IntoIterator<Item = V>) -> Self {
        self.list_of(column, false, values.into_iter().map(Into::into).collect())
    }

    pub fn filter_not_in<V: Into<Value>>(self, column: &str, values: impl IntoIterator<Item = V>) -> Self {
        self.list_of(column, true, values.into_iter().map(Into::into).collect())
    }

    fn list_of(mut self, column: &str, negated: bool, values: Vec<Value>) -> Self {
        if values.contains(&Value::Null) {
            self.refuse(format!("{column} compared with NULL"));
        }
        self.list.push(Condition::In(column.to_owned(), negated, values));
        self
    }

    pub fn filter_null(mut self, column: &str) -> Self {
        self.list.push(Condition::Null(column.to_owned(), false));
        self
    }

    pub fn filter_not_null(mut self, column: &str) -> Self {
        self.list.push(Condition::Null(column.to_owned(), true));
        self
    }

    pub fn filter_between(self, column: &str, low: impl Into<Value>, high: impl Into<Value>) -> Self {
        self.range(column, false, low.into(), high.into())
    }

    pub fn filter_not_between(self, column: &str, low: impl Into<Value>, high: impl Into<Value>) -> Self {
        self.range(column, true, low.into(), high.into())
    }

    fn range(mut self, column: &str, negated: bool, low: Value, high: Value) -> Self {
        if low == Value::Null || high == Value::Null {
            self.refuse(format!("{column} compared with NULL"));
        }
        self.list
            .push(Condition::Between(column.to_owned(), negated, low, high));
        self
    }

    pub fn filter_column(mut self, first: &str, op: &str, second: &str) -> Self {
        match operator(op) {
            Ok(op) => self
                .list
                .push(Condition::Columns(first.to_owned(), op, second.to_owned())),
            Err(error) => self.refuse(error.to_string()),
        }
        self
    }

    pub fn filter_any(self, group: impl FnOnce(Conditions) -> Conditions) -> Self {
        self.grouped(Condition::Any, group(Conditions::default()))
    }

    pub fn filter_all(self, group: impl FnOnce(Conditions) -> Conditions) -> Self {
        self.grouped(Condition::All, group(Conditions::default()))
    }

    /// SQL written by hand, in brackets. See [`Raw`].
    pub fn filter_raw(mut self, raw: Raw) -> Self {
        self.list.push(Condition::Raw(raw));
        self
    }

    /// An aggregate compared with a value: only in a group given to
    /// [`Query::having_any`].
    ///
    /// [`Query::having_any`]: crate::Query::having_any
    pub fn having(mut self, aggregate: Aggregate, op: &str, value: impl Into<Value>) -> Self {
        let value = value.into();
        match operator(op) {
            Ok(_) if value == Value::Null => self.refuse("an aggregate compared with NULL".to_owned()),
            Ok(op) => self.list.push(Condition::Aggregate(aggregate, op, value)),
            Err(error) => self.refuse(error.to_string()),
        }
        self
    }

    pub(crate) fn grouped(mut self, kind: fn(Vec<Condition>) -> Condition, group: Conditions) -> Self {
        if let Some(problem) = group.invalid {
            self.refuse(problem);
        }
        self.list.push(kind(group.list));
        self
    }

    pub(crate) fn refuse(&mut self, problem: String) {
        self.invalid.get_or_insert(problem);
    }

    pub(crate) fn has_aggregate(&self) -> bool {
        self.list.iter().any(Condition::has_aggregate)
    }

    // The WHERE clause, if there is anything to say.
    pub(crate) fn write_where(&self, dialect: Dialect, sql: &mut String, bindings: &mut Vec<Value>) -> Result<()> {
        self.write_clause(" WHERE ", dialect, sql, bindings)
    }

    // The conditions after a keyword, " WHERE ", " HAVING " or " ON ", joined
    // with AND; nothing at all if there are none.
    pub(crate) fn write_clause(
        &self,
        keyword: &str,
        dialect: Dialect,
        sql: &mut String,
        bindings: &mut Vec<Value>,
    ) -> Result<()> {
        for (index, condition) in self.list.iter().enumerate() {
            sql.push_str(if index == 0 { keyword } else { " AND " });
            condition.write(dialect, sql, bindings)?;
        }
        Ok(())
    }
}

// In parentheses, so that what is inside never mixes with what is around it. A
// group of none says what it means: all of nothing holds, any of nothing does not.
fn write_group(
    dialect: Dialect,
    group: &[Condition],
    between: &str,
    empty: &str,
    sql: &mut String,
    bindings: &mut Vec<Value>,
) -> Result<()> {
    if group.is_empty() {
        sql.push_str(empty);
        return Ok(());
    }
    sql.push('(');
    for (index, condition) in group.iter().enumerate() {
        if index > 0 {
            sql.push_str(between);
        }
        condition.write(dialect, sql, bindings)?;
    }
    sql.push(')');
    Ok(())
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
