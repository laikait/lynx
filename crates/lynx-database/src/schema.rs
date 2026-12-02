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

#[derive(Default)]
pub struct Table {
    columns: Vec<Column>,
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
}

enum Step {
    Create(String, Table),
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

    pub fn drop(&mut self, name: &str) {
        self.steps.push(Step::Drop(name.to_owned()));
    }

    pub fn statements(&self, dialect: Dialect) -> Result<Vec<String>> {
        let Dialect::Sqlite = dialect;
        let mut statements = Vec::new();
        for step in &self.steps {
            match step {
                Step::Drop(name) => statements.push(format!("DROP TABLE {}", dialect.name(name)?)),
                Step::Create(name, table) => {
                    let mut columns = Vec::new();
                    let mut indexes = Vec::new();
                    for column in &table.columns {
                        let quoted = dialect.name(&column.name)?;
                        let mut sql = quoted.clone();
                        sql.push_str(match column.kind {
                            Kind::Id => " INTEGER PRIMARY KEY AUTOINCREMENT",
                            Kind::Text | Kind::String => " TEXT",
                            Kind::Integer => " BIGINT",
                            Kind::Boolean => " INTEGER",
                        });
                        if !column.nullable && !matches!(column.kind, Kind::Id) {
                            sql.push_str(" NOT NULL");
                        }
                        if let Some(default) = &column.default {
                            sql.push_str(&format!(" DEFAULT {}", literal(default)?));
                        }
                        columns.push(sql);
                        if column.index || column.unique {
                            let kind = if column.unique { "unique" } else { "index" };
                            let index = dialect.name(&format!("{}_{}_{kind}", name.replace('.', "_"), column.name))?;
                            let unique = if column.unique { "UNIQUE " } else { "" };
                            indexes.push(format!(
                                "CREATE {unique}INDEX {index} ON {} ({quoted})",
                                dialect.name(name)?
                            ));
                        }
                    }
                    statements.push(format!("CREATE TABLE {} ({})", dialect.name(name)?, columns.join(", ")));
                    statements.extend(indexes);
                }
            }
        }
        Ok(statements)
    }
}

// A DEFAULT cannot be bound, so it is the one value written into a statement.
fn literal(value: &Value) -> Result<String> {
    Ok(match value {
        Value::Null => "NULL".to_owned(),
        Value::Bool(v) => i64::from(*v).to_string(),
        Value::Int(v) => v.to_string(),
        Value::Text(v) if !v.contains('\0') => format!("'{}'", v.replace('\'', "''")),
        _ => return Err(Error::internal("that default value is not supported")),
    })
}
