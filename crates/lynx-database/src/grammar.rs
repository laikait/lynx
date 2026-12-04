use lynx_core::{Error, Result};

/// SQL differences between databases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Sqlite,
    Postgres,
    /// MySQL and MariaDB.
    Mysql,
}

impl Dialect {
    /// Validates and quotes a name such as `column` or `table.column`.
    pub(crate) fn name(self, name: &str) -> Result<String> {
        // SQLite reads a name in double quotes that matches no column as a
        // string, so a mistake would select, or match, that text instead of
        // failing. In backticks it is only ever a name.
        let quote = match self {
            Dialect::Sqlite => '`',
            Dialect::Postgres | Dialect::Mysql => '"',
        };
        let mut quoted = Vec::new();
        for part in name.split('.') {
            let mut chars = part.chars();
            let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            // PostgreSQL would silently shorten a long one.
            let longest = match self {
                Dialect::Sqlite => usize::MAX,
                Dialect::Postgres => 63,
                Dialect::Mysql => 64,
            };
            if !valid || part.len() > longest {
                return Err(Error::internal(format!("\"{name}\" is not a valid SQL name")));
            }
            quoted.push(format!("{quote}{part}{quote}"));
        }
        Ok(quoted.join("."))
    }

    /// A selected column: a name, `*` or `table.*`, or a name `AS` another.
    pub(crate) fn column(self, expression: &str) -> Result<String> {
        if expression == "*" {
            return Ok("*".to_owned());
        }
        if let Some(table) = expression.strip_suffix(".*") {
            return Ok(format!("{}.*", self.name(table)?));
        }
        self.table(expression)
    }

    /// A name, or a name `AS` another.
    pub(crate) fn table(self, expression: &str) -> Result<String> {
        match *expression.split(' ').collect::<Vec<_>>() {
            [name, as_word, alias] if as_word.eq_ignore_ascii_case("as") => {
                Ok(format!("{} AS {}", self.name(name)?, self.alias(alias)?))
            }
            _ => self.name(expression),
        }
    }

    // A name for something selected or joined, which has no table of its own.
    pub(crate) fn alias(self, alias: &str) -> Result<String> {
        match alias.contains('.') {
            true => Err(Error::internal(format!("\"{alias}\" is not a valid alias"))),
            false => self.name(alias),
        }
    }

    // Everything after some rows, with no limit.
    pub(crate) fn offset_only(self, offset: u64) -> String {
        match self {
            Dialect::Sqlite => format!(" LIMIT -1 OFFSET {offset}"),
            Dialect::Postgres => format!(" OFFSET {offset}"),
            // It has no way to say so but a limit nothing reaches.
            Dialect::Mysql => format!(" LIMIT {} OFFSET {offset}", u64::MAX),
        }
    }

    /// A query that returns a row if the table named by its one binding exists.
    pub fn table_exists(self) -> &'static str {
        match self {
            Dialect::Sqlite => "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?",
            Dialect::Postgres => "SELECT 1 FROM pg_tables WHERE schemaname = current_schema() AND tablename = ?",
            Dialect::Mysql => {
                "SELECT 1 FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?"
            }
        }
    }

    /// Whether a failed transaction takes back the tables it made. MySQL and
    /// MariaDB commit each change of structure as it runs.
    pub fn transactional_ddl(self) -> bool {
        self != Dialect::Mysql
    }

    /// Whether a MySQL or MariaDB server of this `VERSION()` has
    /// `RENAME COLUMN`: MySQL from 8.0, MariaDB from 10.5.2.
    pub fn renames_columns(version: &str) -> bool {
        let mut numbers = version
            .split(|c: char| !c.is_ascii_digit())
            .map(|part| part.parse::<u32>().unwrap_or(0));
        let found = [(); 3].map(|()| numbers.next().unwrap_or(0));
        match version.contains("MariaDB") {
            true => found >= [10, 5, 2],
            false => found >= [8, 0, 0],
        }
    }

    /// The table that records which migrations have run, made if missing.
    pub fn migrations_table(self) -> &'static str {
        match self {
            Dialect::Sqlite | Dialect::Postgres => {
                "CREATE TABLE IF NOT EXISTS \"migrations\" (\"id\" TEXT NOT NULL PRIMARY KEY, \
                 \"batch\" BIGINT NOT NULL, \"position\" BIGINT NOT NULL)"
            }
            Dialect::Mysql => {
                "CREATE TABLE IF NOT EXISTS \"migrations\" (\"id\" VARCHAR(255) NOT NULL PRIMARY KEY, \
                 \"batch\" BIGINT NOT NULL, \"position\" BIGINT NOT NULL) \
                 ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin"
            }
        }
    }
}

pub(crate) fn operator(operator: &str) -> Result<&'static str> {
    ["=", "!=", "<>", "<", "<=", ">", ">=", "like", "not like"]
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(operator))
        .ok_or_else(|| Error::internal(format!("\"{operator}\" is not an allowed operator")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_servers_rename_columns() {
        for old in ["10.4.32-MariaDB", "10.5.1-MariaDB-log", "5.7.44"] {
            assert!(!Dialect::renames_columns(old), "{old}");
        }
        for new in ["10.5.2-MariaDB", "11.4.2-MariaDB-ubu2404", "8.0.36", "8.4.10"] {
            assert!(Dialect::renames_columns(new), "{new}");
        }
    }
}
