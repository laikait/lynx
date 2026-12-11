use lynx_core::{Error, Result};

use crate::{Dialect, Executor, Value};

/// A column being described. Not null unless `nullable()`.
pub struct Column {
    name: String,
    kind: Kind,
    nullable: bool,
    default: Option<Value>,
    index: bool,
    unique: bool,
    // A column that is there, described as it is to become.
    change: bool,
}

#[derive(Clone, Copy)]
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

    /// Only when altering: the column is there, and becomes what is described,
    /// its type, whether it is nullable and its default all together. What is
    /// not said is not kept: `t.big_integer("score").change()` makes a
    /// nullable column with a default `NOT NULL` with none.
    ///
    /// The values there are converted by the database's own rules, and one
    /// that does not convert fails the migration. SQLite has no way to change
    /// a column, so there the table is rebuilt: see `docs/architecture.md`.
    pub fn change(&mut self) -> &mut Self {
        self.change = true;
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
            change: false,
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
                if column.change {
                    return refuse(format!("\"{name}\" is changed in a new table: use alter"));
                }
                continue;
            }
            if matches!(column.kind, Kind::Id) {
                return refuse("an id cannot be added to a table that exists, or made of a column".to_owned());
            }
            if column.change {
                if self.dropped_columns.contains(name) || self.renamed.iter().any(|(from, _)| from == name) {
                    return refuse(format!("\"{name}\" is changed but also dropped or renamed"));
                }
                continue;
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
    Rename(String, String),
    Drop(String),
}

/// One thing a migration does: a statement, or on SQLite the rebuild of a
/// table, whose statements depend on what the table holds when it runs.
pub enum Planned {
    Sql(String),
    Rebuild(Rebuild),
}

/// A SQLite table made again with columns changed or foreign keys added or
/// dropped: its rows kept aside, the table dropped and made again under its
/// own name, the rows put back, and its indexes and triggers made again. Put
/// back, the rows count again as what other tables point at, which a new
/// table renamed would not.
pub struct Rebuild {
    table: String,
    // Each changed column's name and its new definition.
    changed: Vec<(String, String)>,
    // The columns whose foreign key goes.
    dropped_foreign: Vec<String>,
    // Each column given a foreign key, and the constraint.
    added_foreign: Vec<(String, String)>,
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

    /// Gives a table another name. Its rows, indexes and foreign keys go with
    /// it, and foreign keys of other tables follow. Indexes and foreign keys
    /// keep the names made from the old name, so drop one a later change will
    /// drop before renaming. In a schema, the new name stays in it.
    pub fn rename(&mut self, from: &str, to: &str) {
        self.steps.push(Step::Rename(from.to_owned(), to.to_owned()));
    }

    /// Whether a column is renamed, which not every MySQL-like server can do.
    pub fn renames_columns(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step, Step::Alter(_, table) if !table.renamed.is_empty()))
    }

    /// The statements, a SQLite rebuild written as a comment that says what
    /// it does. For showing: [`Tables::plan`] is what is run.
    pub fn statements(&self, dialect: Dialect) -> Result<Vec<String>> {
        Ok(self
            .plan(dialect)?
            .into_iter()
            .map(|planned| match planned {
                Planned::Sql(sql) => sql,
                Planned::Rebuild(rebuild) => rebuild.describe(),
            })
            .collect())
    }

    /// All of it or an error, so that a change this database cannot make is
    /// refused before anything runs.
    pub fn plan(&self, dialect: Dialect) -> Result<Vec<Planned>> {
        let mut planned = Vec::new();
        for step in &self.steps {
            match step {
                Step::Drop(name) => planned.push(Planned::Sql(format!("DROP TABLE {}", dialect.name(name)?))),
                Step::Rename(from, to) => planned.push(Planned::Sql(rename(dialect, from, to)?)),
                Step::Create(name, table) => {
                    let mut statements = Vec::new();
                    create(dialect, name, table, &mut statements)?;
                    planned.extend(statements.into_iter().map(Planned::Sql));
                }
                Step::Alter(name, table) => alter(dialect, name, table, &mut planned)?,
            }
        }
        Ok(planned)
    }
}

// ALTER TABLE .. RENAME TO, on all three. PostgreSQL names the new table
// without its schema; MySQL would move a table named so into the database in
// use, so it is given the old one's.
fn rename(dialect: Dialect, from: &str, to: &str) -> Result<String> {
    let schema = from.rsplit_once('.').map(|(schema, _)| schema);
    let bare = match to.rsplit_once('.') {
        None => to,
        Some((other, bare)) if Some(other) == schema => bare,
        Some(_) => {
            return Err(Error::internal(format!(
                "the table \"{from}\" cannot be renamed into another schema"
            )));
        }
    };
    if from == to || schema.map_or(from, |s| &from[s.len() + 1..]) == bare {
        return Err(Error::internal(format!(
            "the table \"{from}\" is renamed to its own name"
        )));
    }
    let new = match (dialect, schema) {
        (Dialect::Mysql, Some(schema)) => dialect.name(&format!("{schema}.{bare}"))?,
        _ => dialect.name(bare)?,
    };
    Ok(format!("ALTER TABLE {} RENAME TO {new}", dialect.name(from)?))
}

impl Rebuild {
    fn describe(&self) -> String {
        let list = |names: Vec<&str>| names.join(", ");
        let mut what = Vec::new();
        if !self.changed.is_empty() {
            what.push(format!(
                "change {}",
                list(self.changed.iter().map(|(c, _)| c.as_str()).collect())
            ));
        }
        if !self.dropped_foreign.is_empty() {
            what.push(format!(
                "drop the foreign key on {}",
                list(self.dropped_foreign.iter().map(String::as_str).collect())
            ));
        }
        if !self.added_foreign.is_empty() {
            what.push(format!(
                "add a foreign key on {}",
                list(self.added_foreign.iter().map(|(c, _)| c.as_str()).collect())
            ));
        }
        format!("-- the table \"{}\" is rebuilt to {}", self.table, what.join("; "))
    }

    /// The statements of the rebuild, from the table as it is now. Run them
    /// in the same transaction, then [`Rebuild::check`] it; the migrator does
    /// both.
    ///
    /// Begun with [`Database::begin_without_foreign_keys`](crate::Database::begin_without_foreign_keys),
    /// as the migrator does, dropping the table sets off no `ON DELETE` of
    /// the tables that point at it. In a transaction that checks foreign keys,
    /// a table pointed at with one is refused. So is a table with a `CHECK`, a
    /// collation, a generated column or no rowid, which the catalog does not
    /// give back whole.
    pub async fn statements(&self, on: &mut dyn Executor) -> Result<Vec<String>> {
        let table = &self.table;
        let cannot = |why: &str| Error::internal(format!("SQLite cannot rebuild \"{table}\": {why}"));
        if table.contains('.') {
            return Err(cannot("it is in another schema"));
        }
        let quoted = Dialect::Sqlite.name(table)?;
        let found = on
            .fetch(
                "SELECT \"sql\" FROM sqlite_master WHERE \"type\" = 'table' AND \"name\" = ?",
                vec![table.as_str().into()],
            )
            .await?;
        let Some(created) = found.first() else {
            return Err(cannot("there is no such table"));
        };
        let created = created.text("sql")?.to_ascii_uppercase();
        for (word, why) in [
            ("CHECK", "it has a CHECK"),
            ("COLLATE", "a column has a collation"),
            ("GENERATED", "it has a generated column"),
            ("WITHOUT ROWID", "it has no rowid"),
        ] {
            if created.contains(word) {
                return Err(cannot(why));
            }
        }
        // Where foreign keys are checked, dropping the table deletes its rows
        // first, which sets off what is to happen to the rows that point at them.
        let checked = on.fetch("PRAGMA foreign_keys", Vec::new()).await?;
        let checked = checked.first().map(|row| row.int("foreign_keys")).transpose()? == Some(1);
        if checked {
            let acting = on
                .fetch(
                    "SELECT m.\"name\" AS \"name\" FROM sqlite_master AS m, pragma_foreign_key_list(m.\"name\") AS f \
                     WHERE m.\"type\" = 'table' AND m.\"name\" <> ? AND f.\"table\" = ? COLLATE NOCASE \
                     AND f.\"on_delete\" <> 'NO ACTION'",
                    vec![table.as_str().into(), table.as_str().into()],
                )
                .await?;
            if let Some(row) = acting.first() {
                let other = row.text("name")?;
                return Err(cannot(&format!(
                    "\"{other}\" points at it with an ON DELETE, which dropping the table would set off \
                     in a transaction that checks foreign keys: begin it with begin_without_foreign_keys"
                )));
            }
        }

        // The columns, in order, the changed ones as they are to be.
        let columns = on
            .fetch(
                "SELECT \"name\", \"type\", \"notnull\", \"dflt_value\", \"pk\" FROM pragma_table_info(?) ORDER BY \"cid\"",
                vec![table.as_str().into()],
            )
            .await?;
        let mut names = Vec::new();
        let mut parts = Vec::new();
        let mut keys: Vec<(i64, String)> = Vec::new();
        for column in &columns {
            let name = column.text("name")?;
            let quoted_name = Dialect::Sqlite.name(name)?;
            names.push(quoted_name.clone());
            let key = column.int("pk")?;
            if key > 0 {
                keys.push((key, quoted_name.clone()));
            }
            if let Some((_, definition)) = self.changed.iter().find(|(changed, _)| changed == name) {
                if key > 0 {
                    return Err(cannot(&format!("\"{name}\" is part of the primary key")));
                }
                parts.push(definition.clone());
                continue;
            }
            let kind = column.text("type")?;
            if !kind.chars().all(|c| c.is_ascii_alphanumeric() || " _(),".contains(c)) {
                return Err(cannot(&format!("the type of \"{name}\" is not one it can write again")));
            }
            let mut part = format!("{quoted_name} {kind}");
            if column.int("notnull")? == 1 {
                part.push_str(" NOT NULL");
            }
            if let Value::Text(default) = column.get("dflt_value")? {
                part.push_str(&format!(" DEFAULT {default}"));
            }
            parts.push(part);
        }
        let named = self.changed.iter().map(|(c, _)| c);
        let named = named
            .chain(&self.dropped_foreign)
            .chain(self.added_foreign.iter().map(|(c, _)| c));
        for wanted in named {
            if !columns
                .iter()
                .any(|column| column.text("name").is_ok_and(|name| name == wanted))
            {
                return Err(cannot(&format!("it has no column \"{wanted}\"")));
            }
        }
        keys.sort();
        let keys: Vec<String> = keys.into_iter().map(|(_, name)| name).collect();
        // An id as the builder makes it stays one, so that rows keep their ids.
        let autoincrement = created.contains("AUTOINCREMENT");
        match keys.as_slice() {
            [] => {}
            [key] if autoincrement => {
                let position = names.iter().position(|name| name == key).expect("a column");
                parts[position] = format!("{key} INTEGER PRIMARY KEY AUTOINCREMENT");
            }
            _ => parts.push(format!("PRIMARY KEY ({})", keys.join(", "))),
        }

        // UNIQUE written in the table, which the catalog lists as an index.
        let uniques = on
            .fetch(
                "SELECT \"name\" FROM pragma_index_list(?) WHERE \"origin\" = 'u'",
                vec![table.as_str().into()],
            )
            .await?;
        for unique in &uniques {
            let columns = on
                .fetch(
                    "SELECT \"name\" FROM pragma_index_info(?) ORDER BY \"seqno\"",
                    vec![unique.get("name")?.clone()],
                )
                .await?;
            let columns = columns
                .iter()
                .map(|column| Dialect::Sqlite.name(column.text("name")?))
                .collect::<Result<Vec<_>>>()?;
            parts.push(format!("UNIQUE ({})", columns.join(", ")));
        }

        // Its own foreign keys, under the names the builder gives them.
        let foreign = on
            .fetch(
                "SELECT \"id\", \"table\", \"from\", \"to\", \"on_update\", \"on_delete\" \
                 FROM pragma_foreign_key_list(?) ORDER BY \"id\", \"seq\"",
                vec![table.as_str().into()],
            )
            .await?;
        let mut position = 0;
        let mut dropped = Vec::new();
        while position < foreign.len() {
            let id = foreign[position].int("id")?;
            let group: Vec<_> = foreign[position..]
                .iter()
                .take_while(|row| row.int("id").is_ok_and(|other| other == id))
                .collect();
            position += group.len();
            let first = group[0];
            let from = group
                .iter()
                .map(|row| row.text("from").map(str::to_owned))
                .collect::<Result<Vec<_>>>()?;
            let from_refs: Vec<&str> = from.iter().map(String::as_str).collect();
            if let [column] = from_refs.as_slice() {
                if self.dropped_foreign.iter().any(|c| c == column) {
                    dropped.push(column.to_string());
                    continue;
                }
                if self.added_foreign.iter().any(|(c, _)| c == column) {
                    return Err(cannot(&format!("\"{column}\" has a foreign key already")));
                }
            }
            let constraint = Dialect::Sqlite.name(&made_name(table, &from_refs, "foreign"))?;
            let from = from_refs
                .iter()
                .map(|name| Dialect::Sqlite.name(name))
                .collect::<Result<Vec<_>>>()?;
            let mut part = format!(
                "CONSTRAINT {constraint} FOREIGN KEY ({}) REFERENCES {}",
                from.join(", "),
                Dialect::Sqlite.name(first.text("table")?)?
            );
            // No column is the other table's primary key.
            if let Value::Text(_) = first.get("to")? {
                let to = group
                    .iter()
                    .map(|row| Dialect::Sqlite.name(row.text("to")?))
                    .collect::<Result<Vec<_>>>()?;
                part.push_str(&format!(" ({})", to.join(", ")));
            }
            for (clause, field) in [("ON DELETE", "on_delete"), ("ON UPDATE", "on_update")] {
                let action = first.text(field)?;
                if !["NO ACTION", "RESTRICT", "CASCADE", "SET NULL", "SET DEFAULT"].contains(&action) {
                    return Err(cannot(&format!("its foreign key has the action {action}")));
                }
                if action != "NO ACTION" {
                    part.push_str(&format!(" {clause} {action}"));
                }
            }
            parts.push(part);
        }
        if let Some(missing) = self.dropped_foreign.iter().find(|c| !dropped.contains(c)) {
            return Err(cannot(&format!("\"{missing}\" has no foreign key of its own to drop")));
        }
        parts.extend(self.added_foreign.iter().map(|(_, constraint)| constraint.clone()));

        // Indexes and triggers go with the old table, and are made again.
        let after = on
            .fetch(
                "SELECT \"sql\" FROM sqlite_master WHERE \"type\" IN ('index', 'trigger') \
                 AND \"tbl_name\" = ? AND \"sql\" IS NOT NULL ORDER BY \"type\", \"name\"",
                vec![table.as_str().into()],
            )
            .await?;
        // Ids not to be given again, past the highest there is now.
        let mut sequence = None;
        if autoincrement {
            let rows = on
                .fetch(
                    "SELECT \"seq\" FROM sqlite_sequence WHERE \"name\" = ?",
                    vec![table.as_str().into()],
                )
                .await?;
            sequence = rows.first().map(|row| row.int("seq")).transpose()?;
        }

        let aside = Dialect::Sqlite.name(&format!("temp.lynx_rebuild_{table}"))?;
        let names = names.join(", ");
        // The rows that point at this table are checked at the commit, by when
        // the rows they point at are back.
        let mut statements = Vec::new();
        if checked {
            statements.push("PRAGMA defer_foreign_keys = ON".to_owned());
        }
        statements.extend([
            format!("CREATE TEMP TABLE {aside} AS SELECT * FROM {quoted}"),
            format!("DROP TABLE {quoted}"),
            format!("CREATE TABLE {quoted} ({})", parts.join(", ")),
            format!("INSERT INTO {quoted} ({names}) SELECT {names} FROM {aside}"),
            format!("DROP TABLE {aside}"),
        ]);
        for row in &after {
            statements.push(row.text("sql")?.to_owned());
        }
        if let Some(sequence) = sequence {
            statements.push(format!(
                "UPDATE sqlite_sequence SET \"seq\" = MAX(\"seq\", {sequence}) WHERE \"name\" = '{}'",
                table.replace('\'', "''")
            ));
        }
        Ok(statements)
    }

    /// An error if a row of the table points at nothing, or a row of another
    /// table points at nothing in it: what the rebuild lost or let in while
    /// foreign keys were off. Run before the commit.
    pub async fn check(&self, on: &mut dyn Executor) -> Result<()> {
        let table = self.table.as_str();
        let pointing = on
            .fetch(
                "SELECT DISTINCT m.\"name\" AS \"name\" FROM sqlite_master AS m, pragma_foreign_key_list(m.\"name\") AS f \
                 WHERE m.\"type\" = 'table' AND f.\"table\" = ? COLLATE NOCASE",
                vec![table.into()],
            )
            .await?;
        let mut tables = vec![table.to_owned()];
        for row in &pointing {
            tables.push(row.text("name")?.to_owned());
        }
        for name in tables {
            let broken = on
                .fetch(
                    "SELECT \"parent\" FROM pragma_foreign_key_check(?) LIMIT 1",
                    vec![name.as_str().into()],
                )
                .await?;
            if let Some(row) = broken.first() {
                let parent = row.text("parent")?;
                return Err(Error::internal(format!(
                    "after the table \"{table}\" was rebuilt, a row of \"{name}\" points at nothing in \"{parent}\""
                )));
            }
        }
        Ok(())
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

fn alter(dialect: Dialect, name: &str, table: &Table, planned: &mut Vec<Planned>) -> Result<()> {
    let mut statements = Vec::new();
    table.check(name, true)?;
    let quoted = dialect.name(name)?;
    let change = |what: String| format!("ALTER TABLE {quoted} {what}");
    let sqlite = dialect == Dialect::Sqlite;

    // SQLite changes a column or a foreign key by rebuilding the table, first,
    // while every column has the name it has now.
    if sqlite {
        let cannot = |why: String| Err(Error::internal(format!("SQLite cannot change \"{name}\": {why}")));
        let mut changed = Vec::new();
        for column in table.columns.iter().filter(|column| column.change) {
            if table.renamed.iter().any(|(_, to)| *to == column.name) {
                return cannot(format!(
                    "the column \"{}\" is renamed and changed at once: rename it in an earlier change",
                    column.name
                ));
            }
            changed.push((column.name.clone(), definition(dialect, column)?));
        }
        let mut added_foreign = Vec::new();
        // A key on a new column is written with the column, further on.
        for key in table
            .foreign
            .iter()
            .filter(|key| !table.column(&key.column).is_some_and(|c| !c.change))
        {
            if table
                .renamed
                .iter()
                .any(|(from, to)| *to == key.column || *from == key.column)
            {
                return cannot(format!(
                    "the column \"{}\" is renamed and given a foreign key at once: rename it in an earlier change",
                    key.column
                ));
            }
            let constraint = dialect.name(&made_name(name, &[&key.column], "foreign"))?;
            let column = dialect.name(&key.column)?;
            added_foreign.push((
                key.column.clone(),
                format!(
                    "CONSTRAINT {constraint} FOREIGN KEY ({column}) {}",
                    reference(dialect, key)?
                ),
            ));
        }
        for column in &table.dropped_foreign {
            if table.renamed.iter().any(|(from, to)| to == column || from == column) {
                return cannot(format!(
                    "the column \"{column}\" is renamed and loses its foreign key at once: do one in an earlier change"
                ));
            }
        }
        if !changed.is_empty() || !table.dropped_foreign.is_empty() || !added_foreign.is_empty() {
            planned.push(Planned::Rebuild(Rebuild {
                table: name.to_owned(),
                changed,
                dropped_foreign: table.dropped_foreign.clone(),
                added_foreign,
            }));
        }
    }

    for column in table.dropped_foreign.iter().filter(|_| !sqlite) {
        let constraint = dialect.name(&made_name(name, &[column], "foreign"))?;
        statements.push(change(match dialect {
            Dialect::Postgres => format!("DROP CONSTRAINT {constraint}"),
            _ => format!("DROP FOREIGN KEY {constraint}"),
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
    for column in table.columns.iter().filter(|column| column.change) {
        let column_name = dialect.name(&column.name)?;
        let alter_column = |what: String| change(format!("ALTER COLUMN {column_name} {what}"));
        match dialect {
            // In the rebuild.
            Dialect::Sqlite => {}
            Dialect::Mysql => statements.push(change(format!("MODIFY COLUMN {}", definition(dialect, column)?))),
            // The old default may not convert, so it goes first.
            Dialect::Postgres => {
                let kind = type_name(dialect, column.kind).trim_start();
                // No cast from a whole number to a boolean but through text.
                let through = if matches!(column.kind, Kind::Boolean) {
                    "::TEXT"
                } else {
                    ""
                };
                statements.push(alter_column("DROP DEFAULT".to_owned()));
                statements.push(alter_column(format!(
                    "TYPE {kind} USING {column_name}{through}::{kind}"
                )));
                statements.push(alter_column(
                    if column.nullable {
                        "DROP NOT NULL"
                    } else {
                        "SET NOT NULL"
                    }
                    .to_owned(),
                ));
                if let Some(default) = &column.default {
                    statements.push(alter_column(format!("SET DEFAULT {}", literal(dialect, default)?)));
                }
            }
        }
    }
    for column in table.columns.iter().filter(|column| !column.change) {
        let mut added = format!("ADD COLUMN {}", definition(dialect, column)?);
        if dialect == Dialect::Sqlite {
            for key in table.foreign.iter().filter(|key| key.column == column.name) {
                // The rows already there get the default, unchecked.
                if !column.nullable || !matches!(column.default, None | Some(Value::Null)) {
                    return Err(Error::internal(format!(
                        "SQLite cannot add \"{}\" to \"{name}\" with a foreign key unless it is nullable \
                         with no default: add the column, then the key in a later change",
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
    // On SQLite, written with the new column above, or in the rebuild.
    for key in table.foreign.iter().filter(|_| !sqlite) {
        let constraint = dialect.name(&made_name(name, &[&key.column], "foreign"))?;
        let column = dialect.name(&key.column)?;
        let reference = reference(dialect, key)?;
        statements.push(change(format!(
            "ADD CONSTRAINT {constraint} FOREIGN KEY ({column}) {reference}"
        )));
    }
    planned.extend(statements.into_iter().map(Planned::Sql));
    Ok(())
}

fn type_name(dialect: Dialect, kind: Kind) -> &'static str {
    match (dialect, kind) {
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
    }
}

fn definition(dialect: Dialect, column: &Column) -> Result<String> {
    let mut sql = dialect.name(&column.name)?;
    sql.push_str(type_name(dialect, column.kind));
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

        // SQLite adds or takes away a key on a column that is there by
        // rebuilding the table, first.
        let added: Describe = |t| {
            t.foreign("account_id").references("accounts");
            t.drop_index(&["title"]);
        };
        assert_eq!(
            written(Dialect::Sqlite, added).unwrap(),
            [
                r#"-- the table "notes" is rebuilt to add a foreign key on account_id"#,
                "DROP INDEX `notes_title_index`",
            ]
        );
        assert_eq!(
            written(Dialect::Sqlite, |t| {
                t.drop_foreign("account_id");
                t.drop_column("account_id");
            })
            .unwrap(),
            [
                r#"-- the table "notes" is rebuilt to drop the foreign key on account_id"#,
                "ALTER TABLE `notes` DROP COLUMN `account_id`",
            ]
        );
        // Not to a new column with a value for the rows there, nor to one renamed at once.
        let sqlite: [Describe; 3] = [
            |t| {
                t.big_integer("account_id").default_value(1);
                t.foreign("account_id").references("accounts");
            },
            |t| {
                t.rename_column("owner_id", "account_id");
                t.foreign("account_id").references("accounts");
            },
            |t| {
                t.rename_column("account_id", "owner_id");
                t.drop_foreign("account_id");
            },
        ];
        for describe in sqlite {
            assert!(written(Dialect::Sqlite, describe).is_err());
            assert!(written(Dialect::Postgres, describe).is_ok());
        }
    }

    #[test]
    fn a_column_is_changed_and_a_table_renamed_as_each_server_says() {
        let changed = |t: &mut Table| {
            t.big_integer("score").nullable().change();
            t.boolean("done").default_value(true).change();
            t.string("extra").nullable();
        };
        assert_eq!(
            written(Dialect::Postgres, changed).unwrap(),
            [
                r#"ALTER TABLE "notes" ALTER COLUMN "score" DROP DEFAULT"#,
                r#"ALTER TABLE "notes" ALTER COLUMN "score" TYPE BIGINT USING "score"::BIGINT"#,
                r#"ALTER TABLE "notes" ALTER COLUMN "score" DROP NOT NULL"#,
                r#"ALTER TABLE "notes" ALTER COLUMN "done" DROP DEFAULT"#,
                r#"ALTER TABLE "notes" ALTER COLUMN "done" TYPE BOOLEAN USING "done"::TEXT::BOOLEAN"#,
                r#"ALTER TABLE "notes" ALTER COLUMN "done" SET NOT NULL"#,
                r#"ALTER TABLE "notes" ALTER COLUMN "done" SET DEFAULT TRUE"#,
                r#"ALTER TABLE "notes" ADD COLUMN "extra" TEXT"#,
            ]
        );
        assert_eq!(
            written(Dialect::Mysql, changed).unwrap(),
            [
                r#"ALTER TABLE "notes" MODIFY COLUMN "score" BIGINT"#,
                r#"ALTER TABLE "notes" MODIFY COLUMN "done" TINYINT(1) NOT NULL DEFAULT 1"#,
                r#"ALTER TABLE "notes" ADD COLUMN "extra" VARCHAR(255)"#,
            ]
        );
        // SQLite's rebuild is written once the table can be read.
        let mut tables = Tables::default();
        tables.alter("notes", changed);
        let planned = tables.plan(Dialect::Sqlite).unwrap();
        assert!(matches!(&planned[0], Planned::Rebuild(r) if r.changed.len() == 2));
        assert!(matches!(&planned[1], Planned::Sql(sql) if sql == "ALTER TABLE `notes` ADD COLUMN `extra` TEXT"));
        assert_eq!(
            tables.statements(Dialect::Sqlite).unwrap()[0],
            "-- the table \"notes\" is rebuilt to change score, done"
        );

        let renamed = |dialect, from: &str, to: &str| {
            let mut tables = Tables::default();
            tables.rename(from, to);
            tables.statements(dialect)
        };
        assert_eq!(
            renamed(Dialect::Sqlite, "notes", "memos").unwrap(),
            ["ALTER TABLE `notes` RENAME TO `memos`"]
        );
        assert_eq!(
            renamed(Dialect::Postgres, "app.notes", "app.memos").unwrap(),
            [r#"ALTER TABLE "app"."notes" RENAME TO "memos""#]
        );
        assert_eq!(
            renamed(Dialect::Mysql, "app.notes", "memos").unwrap(),
            [r#"ALTER TABLE "app"."notes" RENAME TO "app"."memos""#]
        );
        for (from, to) in [
            ("notes", "notes"),
            ("app.notes", "other.memos"),
            ("notes", "memos; --"),
            ("app.notes", "notes"),
        ] {
            assert!(renamed(Dialect::Postgres, from, to).is_err(), "{from} to {to}");
        }

        // A change is of a column that is there, and stays there.
        type Describe = fn(&mut Table);
        let refused: [Describe; 3] = [
            |t| {
                t.id().change();
            },
            |t| {
                t.drop_column("score");
                t.string("score").change();
            },
            |t| {
                t.rename_column("score", "points");
                t.string("score").change();
            },
        ];
        for describe in refused {
            assert!(written(Dialect::Postgres, describe).is_err());
        }
        let mut tables = Tables::default();
        tables.create("notes", |t| {
            t.id();
            t.string("title").change();
        });
        assert!(tables.statements(Dialect::Postgres).is_err());
        // SQLite changes a column and gives it a key in one rebuild, but does
        // not change one renamed at once.
        let keyed: Describe = |t| {
            t.big_integer("account_id").change();
            t.foreign("account_id").references("accounts");
        };
        assert_eq!(
            written(Dialect::Sqlite, keyed).unwrap(),
            [r#"-- the table "notes" is rebuilt to change account_id; add a foreign key on account_id"#]
        );
        assert!(written(Dialect::Postgres, keyed).is_ok());
        let renamed: Describe = |t| {
            t.rename_column("score", "points");
            t.string("points").change();
        };
        assert!(written(Dialect::Sqlite, renamed).is_err());
        assert!(written(Dialect::Postgres, renamed).is_ok());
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
