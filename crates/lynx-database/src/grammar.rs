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
            quoted.push(format!("\"{part}\""));
        }
        Ok(quoted.join("."))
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
