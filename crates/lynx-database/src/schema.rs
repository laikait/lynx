use lynx_core::{Error, Result};

use crate::{Dialect, Value};

/// A column being described. Not null unless `nullable()`.
pub struct Column {
    name: String,
    kind: Kind,
    nullable: bool,
    default: Option<Value>,
    index: bool,
    unique: bool,
}

enum Kind {
    Id,
    Text,
    String,
    Integer,
    Boolean,
}

impl Column {
    pub fn nullable(&mut self) -> &mut Self {
        self.nullable = true;
        self
    }

    pub fn default_value(&mut self, value: impl Into<Value>) -> &mut Self {
        self.default = Some(value.into());
        self
    }

    pub fn index(&mut self) -> &mut Self {
        self.index = true;
        self
    }

    pub fn unique(&mut self) -> &mut Self {
        self.unique = true;
        self
    }
}

/// What happens to a row when the row it points at is deleted, or changes its
/// key. Left unsaid, the database refuses while such a row is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignAction {
    Restrict,
    Cascade,
    SetNull,
}

impl ForeignAction {
    fn sql(self) -> &'static str {
        match self {
            ForeignAction::Restrict => "RESTRICT",
            ForeignAction::Cascade => "CASCADE",
            ForeignAction::SetNull => "SET NULL",
        }
    }
}

/// A column that must hold a key of another table. The column is a
/// `big_integer` where it points at an `id`.
pub struct ForeignKey {
    column: String,
    references: Option<(String, String)>,
    on_delete: Option<ForeignAction>,
    on_update: Option<ForeignAction>,
}

impl ForeignKey {
    /// The table pointed at, by its `id`.
    pub fn references(&mut self, table: &str) -> &mut Self {
        self.references_column(table, "id")
    }

    /// The table pointed at, and its primary or unique column.
    pub fn references_column(&mut self, table: &str, column: &str) -> &mut Self {
        self.references = Some((table.to_owned(), column.to_owned()));
        self
    }

    pub fn on_delete(&mut self, action: ForeignAction) -> &mut Self {
        self.on_delete = Some(action);
        self
    }

    pub fn on_update(&mut self, action: ForeignAction) -> &mut Self {
        self.on_update = Some(action);
        self
    }
}

struct Index {
    columns: Vec<String>,
    unique: bool,
}

impl Index {
    fn new(columns: &[&str], unique: bool) -> Self {
        Self {
            columns: columns.iter().map(|column| (*column).to_owned()).collect(),
            unique,
        }
    }

    fn kind(&self) -> &'static str {
        if self.unique { "unique" } else { "index" }
    }
}

/// A table being created, or the changes to one that exists.
#[derive(Default)]
pub struct Table {
    columns: Vec<Column>,
    indexes: Vec<Index>,
    foreign: Vec<ForeignKey>,
    dropped_columns: Vec<String>,
    renamed: Vec<(String, String)>,
    dropped_indexes: Vec<Index>,
    dropped_foreign: Vec<String>,
}

impl Table {
    pub fn id(&mut self) -> &mut Column {
        self.add("id", Kind::Id)
    }

    pub fn string(&mut self, name: &str) -> &mut Column {
        self.add(name, Kind::String)
    }

    pub fn text(&mut self, name: &str) -> &mut Column {
        self.add(name, Kind::Text)
    }

    pub fn big_integer(&mut self, name: &str) -> &mut Column {
        self.add(name, Kind::Integer)
    }

    pub fn boolean(&mut self, name: &str) -> &mut Column {
        self.add(name, Kind::Boolean)
    }

    /// An index over several columns, in this order.
    pub fn index(&mut self, columns: &[&str]) {
        self.indexes.push(Index::new(columns, false));
    }

    /// No two rows may hold the same values in these columns together.
    pub fn unique(&mut self, columns: &[&str]) {
        self.indexes.push(Index::new(columns, true));
    }

    pub fn foreign(&mut self, column: &str) -> &mut ForeignKey {
        self.foreign.push(ForeignKey {
            column: column.to_owned(),
            references: None,
            on_delete: None,
            on_update: None,
        });
        self.foreign.last_mut().expect("just pushed")
    }

    /// Only when altering, as are the other methods that drop or rename. Drop
    /// the column's indexes and foreign key in the same change.
    pub fn drop_column(&mut self, name: &str) {
        self.dropped_columns.push(name.to_owned());
    }

    /// Indexes and foreign keys keep the names made from the old name.
    pub fn rename_column(&mut self, from: &str, to: &str) {
        self.renamed.push((from.to_owned(), to.to_owned()));
    }

    /// The index made by `.index()` on a column, or by `index` over several.
    pub fn drop_index(&mut self, columns: &[&str]) {
        self.dropped_indexes.push(Index::new(columns, false));
    }

    /// The index made by `.unique()` on a column, or by `unique` over several.
    pub fn drop_unique(&mut self, columns: &[&str]) {
        self.dropped_indexes.push(Index::new(columns, true));
    }

    /// The foreign key on a column. The column stays.
    pub fn drop_foreign(&mut self, column: &str) {
        self.dropped_foreign.push(column.to_owned());
    }

    fn add(&mut self, name: &str, kind: Kind) -> &mut Column {
        self.columns.push(Column {
            name: name.to_owned(),
            kind,
            nullable: false,
            default: None,
            index: false,
            unique: false,
        });
        self.columns.last_mut().expect("just pushed")
    }

    fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|column| column.name == name)
    }

    fn takes_away(&self) -> bool {
        !(self.dropped_columns.is_empty()
            && self.renamed.is_empty()
            && self.dropped_indexes.is_empty()
            && self.dropped_foreign.is_empty())
    }

    // Those asked for on a column, then the table's own.
    fn all_indexes(&self) -> Vec<Index> {
        let mut indexes = Vec::new();
        for column in &self.columns {
            if column.unique {
                indexes.push(Index::new(&[&column.name], true));
            }
            if column.index {
                indexes.push(Index::new(&[&column.name], false));
            }
        }
        for index in &self.indexes {
            indexes.push(Index {
                columns: index.columns.clone(),
                unique: index.unique,
            });
        }
        indexes
    }

    // What can only be refused once the whole description is there.
    fn check(&self, table: &str, altering: bool) -> Result<()> {
        let refuse = |why: String| Err(Error::internal(format!("the table \"{table}\": {why}")));
        for (position, column) in self.columns.iter().enumerate() {
            let name = &column.name;
            if self.columns[..position].iter().any(|other| other.name == *name) {
                return refuse(format!("the column \"{name}\" is there twice"));
            }
            if matches!(column.default, Some(Value::Null)) && !column.nullable {
                return refuse(format!("\"{name}\" defaults to NULL but is not nullable"));
            }
            if !altering {
                continue;
            }
            if matches!(column.kind, Kind::Id) {
                return refuse("an id cannot be added to a table that exists".to_owned());
            }
            // Databases differ over what the rows already there would get.
            if !column.nullable && column.default.is_none() {
                return refuse(format!(
                    "\"{name}\" has no value for the rows already there: make it nullable or give it a default"
                ));
            }
        }

        if !altering {
            if self.columns.is_empty() {
                return refuse("it has no columns".to_owned());
            }
            if self.takes_away() {
                return refuse("a new table has nothing to drop or rename: use alter".to_owned());
            }
        } else if self.columns.is_empty() && self.indexes.is_empty() && self.foreign.is_empty() && !self.takes_away() {
            return refuse("the change changes nothing".to_owned());
        }

        for (position, (from, _)) in self.renamed.iter().enumerate() {
            if self.renamed[..position].iter().any(|(other, _)| other == from) {
                return refuse(format!("the column \"{from}\" is renamed twice"));
            }
        }

        // A column an index or key names is new here, or already in the table.
        let present = |name: &String| {
            if self.column(name).is_some() {
                return Ok(());
            }
            if !altering {
                return refuse(format!("there is no column \"{name}\""));
            }
            let gone = self.dropped_columns.contains(name) || self.renamed.iter().any(|(from, _)| from == name);
            match gone {
                true => refuse(format!("\"{name}\" is being dropped or renamed")),
                false => Ok(()),
            }
        };
        for index in &self.indexes {
            if index.columns.is_empty() {
                return refuse("an index needs a column".to_owned());
            }
            index.columns.iter().try_for_each(present)?;
        }
        for key in &self.foreign {
            present(&key.column)?;
            if key.references.is_none() {
                return refuse(format!("the foreign key on \"{}\" references nothing", key.column));
            }
            let nulls = [key.on_delete, key.on_update].contains(&Some(ForeignAction::SetNull));
            if nulls && self.column(&key.column).is_some_and(|column| !column.nullable) {
                return refuse(format!("\"{}\" cannot be set to NULL: it is not nullable", key.column));
            }
        }
        Ok(())
    }
}

enum Step {
    Create(String, Table),
    Alter(String, Table),
    Drop(String),
}

/// Records schema changes; `statements` writes them for one dialect.
#[derive(Default)]
pub struct Tables {
    steps: Vec<Step>,
}

impl Tables {
    pub fn create(&mut self, name: &str, describe: impl FnOnce(&mut Table)) {
        let mut table = Table::default();
        describe(&mut table);
        self.steps.push(Step::Create(name.to_owned(), table));
    }

    /// Changes a table that exists. What is described is dropped first (foreign
    /// keys, indexes, columns), then columns are renamed, then what is new is
    /// added.
    pub fn alter(&mut self, name: &str, describe: impl FnOnce(&mut Table)) {
        let mut table = Table::default();
        describe(&mut table);
        self.steps.push(Step::Alter(name.to_owned(), table));
    }

    pub fn drop(&mut self, name: &str) {
        self.steps.push(Step::Drop(name.to_owned()));
    }

    /// Whether a column is renamed, which not every MySQL-like server can do.
    pub fn renames_columns(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step, Step::Alter(_, table) if !table.renamed.is_empty()))
    }

    /// All of them or an error, so that a change this database cannot make is
    /// refused before anything runs.
    pub fn statements(&self, dialect: Dialect) -> Result<Vec<String>> {
        let mut statements = Vec::new();
        for step in &self.steps {
            match step {
                Step::Drop(name) => statements.push(format!("DROP TABLE {}", dialect.name(name)?)),
                Step::Create(name, table) => create(dialect, name, table, &mut statements)?,
                Step::Alter(name, table) => alter(dialect, name, table, &mut statements)?,
            }
        }
        Ok(statements)
    }
}

fn create(dialect: Dialect, name: &str, table: &Table, statements: &mut Vec<String>) -> Result<()> {
    table.check(name, false)?;
    let mut parts = Vec::new();
    for column in &table.columns {
        parts.push(definition(dialect, column)?);
    }
    for key in &table.foreign {
        let constraint = dialect.name(&made_name(name, &[&key.column], "foreign"))?;
        let column = dialect.name(&key.column)?;
        let reference = reference(dialect, key)?;
        parts.push(format!("CONSTRAINT {constraint} FOREIGN KEY ({column}) {reference}"));
    }
    // Binary, so that text is equal and ordered as on the other databases,
    // whatever the server's own collation.
    let options = match dialect {
        Dialect::Mysql => " ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
        Dialect::Sqlite | Dialect::Postgres => "",
    };
    statements.push(format!(
        "CREATE TABLE {} ({}){options}",
        dialect.name(name)?,
        parts.join(", ")
    ));
    for index in table.all_indexes() {
        statements.push(create_index(dialect, name, table, &index)?);
    }
    Ok(())
}

fn alter(dialect: Dialect, name: &str, table: &Table, statements: &mut Vec<String>) -> Result<()> {
    table.check(name, true)?;
    let quoted = dialect.name(name)?;
    let change = |what: String| format!("ALTER TABLE {quoted} {what}");
    let cannot = |what: String| {
        Error::internal(format!(
            "SQLite cannot {what} on the table \"{name}\": it takes a foreign key only as part of a new column"
        ))
    };

    for column in &table.dropped_foreign {
        let constraint = dialect.name(&made_name(name, &[column], "foreign"))?;
        statements.push(change(match dialect {
            Dialect::Sqlite => return Err(cannot(format!("drop the foreign key on \"{column}\""))),
            Dialect::Postgres => format!("DROP CONSTRAINT {constraint}"),
            Dialect::Mysql => format!("DROP FOREIGN KEY {constraint}"),
        }));
    }
    for index in &table.dropped_indexes {
        let columns: Vec<&str> = index.columns.iter().map(String::as_str).collect();
        let made = made_name(name, &columns, index.kind());
        statements.push(match (dialect, name.rsplit_once('.')) {
            (Dialect::Mysql, _) => format!("DROP INDEX {} ON {quoted}", dialect.name(&made)?),
            // An index is in its table's schema.
            (_, Some((schema, _))) => format!("DROP INDEX {}", dialect.name(&format!("{schema}.{made}"))?),
            (_, None) => format!("DROP INDEX {}", dialect.name(&made)?),
        });
    }
    for column in &table.dropped_columns {
        statements.push(change(format!("DROP COLUMN {}", dialect.name(column)?)));
    }
    for (from, to) in &table.renamed {
        let (from, to) = (dialect.name(from)?, dialect.name(to)?);
        statements.push(change(format!("RENAME COLUMN {from} TO {to}")));
    }
    for column in &table.columns {
        let mut added = format!("ADD COLUMN {}", definition(dialect, column)?);
        if dialect == Dialect::Sqlite {
            for key in table.foreign.iter().filter(|key| key.column == column.name) {
                // The rows already there get the default, unchecked.
                if !column.nullable || !matches!(column.default, None | Some(Value::Null)) {
                    return Err(cannot(format!(
                        "add \"{}\" with a foreign key unless it is nullable with no default",
                        column.name
                    )));
                }
                let constraint = dialect.name(&made_name(name, &[&key.column], "foreign"))?;
                added.push_str(&format!(" CONSTRAINT {constraint} {}", reference(dialect, key)?));
            }
        }
        statements.push(change(added));
    }
    for index in table.all_indexes() {
        statements.push(create_index(dialect, name, table, &index)?);
    }
    for key in &table.foreign {
        if dialect == Dialect::Sqlite {
            match table.column(&key.column) {
                // Written with the column above.
                Some(_) => continue,
                None => return Err(cannot(format!("add a foreign key to \"{}\"", key.column))),
            }
        }
        let constraint = dialect.name(&made_name(name, &[&key.column], "foreign"))?;
        let column = dialect.name(&key.column)?;
        let reference = reference(dialect, key)?;
        statements.push(change(format!(
            "ADD CONSTRAINT {constraint} FOREIGN KEY ({column}) {reference}"
        )));
    }
    Ok(())
}

fn definition(dialect: Dialect, column: &Column) -> Result<String> {
    let mut sql = dialect.name(&column.name)?;
    sql.push_str(match (dialect, &column.kind) {
        (Dialect::Sqlite, Kind::Id) => " INTEGER PRIMARY KEY AUTOINCREMENT",
        (Dialect::Postgres, Kind::Id) => " BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY",
        (Dialect::Mysql, Kind::Id) => " BIGINT PRIMARY KEY AUTO_INCREMENT",
        // MySQL can only index text of a known length.
        (Dialect::Mysql, Kind::String) => " VARCHAR(255)",
        (Dialect::Mysql, Kind::Text) => " LONGTEXT",
        (_, Kind::Text | Kind::String) => " TEXT",
        (_, Kind::Integer) => " BIGINT",
        (Dialect::Sqlite, Kind::Boolean) => " INTEGER",
        (Dialect::Postgres, Kind::Boolean) => " BOOLEAN",
        (Dialect::Mysql, Kind::Boolean) => " TINYINT(1)",
    });
    if !column.nullable && !matches!(column.kind, Kind::Id) {
        sql.push_str(" NOT NULL");
    }
    if let Some(default) = &column.default {
        let default = literal(dialect, default)?;
        // MySQL takes a default for long text only as an expression.
        match (dialect, &column.kind) {
            (Dialect::Mysql, Kind::Text) => {
                let default = expression(column.default.as_ref(), default);
                sql.push_str(&format!(" DEFAULT ({default})"));
            }
            _ => sql.push_str(&format!(" DEFAULT {default}")),
        }
    }
    Ok(sql)
}

fn create_index(dialect: Dialect, table: &str, described: &Table, index: &Index) -> Result<String> {
    let mut columns = Vec::new();
    for column in &index.columns {
        let quoted = dialect.name(column)?;
        let text = matches!(described.column(column), Some(c) if matches!(c.kind, Kind::Text));
        if dialect == Dialect::Mysql && text {
            return Err(Error::internal(format!(
                "MySQL cannot index the text column {quoted}: make it a string"
            )));
        }
        columns.push(quoted);
    }
    let names: Vec<&str> = index.columns.iter().map(String::as_str).collect();
    let made = dialect.name(&made_name(table, &names, index.kind()))?;
    let unique = if index.unique { "UNIQUE " } else { "" };
    Ok(format!(
        "CREATE {unique}INDEX {made} ON {} ({})",
        dialect.name(table)?,
        columns.join(", ")
    ))
}

fn reference(dialect: Dialect, key: &ForeignKey) -> Result<String> {
    let (table, column) = key.references.as_ref().expect("checked");
    let mut sql = format!("REFERENCES {} ({})", dialect.name(table)?, dialect.name(column)?);
    if let Some(action) = key.on_delete {
        sql.push_str(&format!(" ON DELETE {}", action.sql()));
    }
    if let Some(action) = key.on_update {
        sql.push_str(&format!(" ON UPDATE {}", action.sql()));
    }
    Ok(sql)
}

// The name of an index or constraint, as in notes_account_id_foreign. One too
// long for a server is cut, with a hash of the whole so that two still differ.
fn made_name(table: &str, columns: &[&str], kind: &str) -> String {
    let name = format!("{}_{}_{kind}", table.replace('.', "_"), columns.join("_"));
    // Anything but ASCII is refused when the name is quoted.
    if name.len() <= 63 || !name.is_ascii() {
        return name;
    }
    // FNV-1a: the same in every build, as a name kept in a database must be.
    let hash = name.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    format!("{}_{hash:08x}", &name[..54])
}

// MySQL 8 keeps an expression as SQL it writes itself, with backslash escapes,
// and reads that back under `NO_BACKSLASH_ESCAPES`: a quoted string with a
// quote, backslash or line break in it breaks or changes. Bytes written in hex
// have nothing to escape.
fn expression(value: Option<&Value>, literal: String) -> String {
    match value {
        Some(Value::Text(text)) if !text.is_empty() => {
            let hex: String = text.bytes().map(|byte| format!("{byte:02X}")).collect();
            format!("CONVERT(X'{hex}' USING utf8mb4)")
        }
        _ => literal,
    }
}

// A DEFAULT cannot be bound, so it is the one value written into a statement.
fn literal(dialect: Dialect, value: &Value) -> Result<String> {
    Ok(match value {
        Value::Null => "NULL".to_owned(),
        Value::Bool(v) => match dialect {
            Dialect::Sqlite | Dialect::Mysql => i64::from(*v).to_string(),
            Dialect::Postgres => v.to_string().to_uppercase(),
        },
        Value::Int(v) => v.to_string(),
        Value::Text(v) if !v.contains('\0') => format!("'{}'", v.replace('\'', "''")),
        _ => return Err(Error::internal("that default value is not supported")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(dialect: Dialect, describe: impl FnOnce(&mut Table)) -> Result<Vec<String>> {
        let mut tables = Tables::default();
        tables.alter("notes", describe);
        tables.statements(dialect)
    }

    #[test]
    fn what_cannot_be_done_is_refused_before_anything_runs() {
        type Describe = fn(&mut Table);
        let everywhere: [Describe; 7] = [
            |_| {},
            |t| {
                t.id();
            },
            |t| {
                t.string("title");
            },
            |t| {
                t.foreign("account_id");
            },
            |t| {
                t.big_integer("account_id").default_value(1);
                t.foreign("account_id")
                    .references("accounts")
                    .on_delete(ForeignAction::SetNull);
            },
            |t| {
                t.drop_column("title");
                t.index(&["title"]);
            },
            |t| {
                t.rename_column("a", "b");
                t.rename_column("a", "c");
            },
        ];
        for dialect in [Dialect::Sqlite, Dialect::Postgres, Dialect::Mysql] {
            for (number, describe) in everywhere.iter().enumerate() {
                assert!(written(dialect, describe).is_err(), "case {number} on {dialect:?}");
            }
            let mut tables = Tables::default();
            tables.create("notes", |t| {
                t.id();
                t.drop_column("title");
            });
            assert!(tables.statements(dialect).is_err());
        }

        // Foreign keys SQLite cannot add or take away.
        let sqlite: [Describe; 3] = [
            |t| {
                t.foreign("account_id").references("accounts");
            },
            |t| t.drop_foreign("account_id"),
            |t| {
                t.big_integer("account_id").default_value(1);
                t.foreign("account_id").references("accounts");
            },
        ];
        for describe in sqlite {
            assert!(written(Dialect::Sqlite, describe).is_err());
            assert!(written(Dialect::Postgres, describe).is_ok());
        }
    }

    #[test]
    fn a_long_made_name_is_cut_and_stays_distinct() {
        let long = "a".repeat(60);
        let first = made_name("notes", &[&long, "x"], "index");
        let second = made_name("notes", &[&long, "y"], "index");
        assert!(first.len() == 63 && second.len() == 63 && first != second);
        assert_eq!(
            made_name("app.notes", &["account_id"], "foreign"),
            "app_notes_account_id_foreign"
        );
    }
}
