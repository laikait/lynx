use lynx_core::{Error, Result};

use crate::Isolation;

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

    /// Whether every server of this dialect can do `capability`. Where a
    /// MySQL or MariaDB server needs a version for it, the answer is `false`:
    /// [`supports`](crate::supports) asks the server itself, and
    /// [`Dialect::supports_on`] answers for a known version.
    pub fn supports(self, capability: Capability) -> bool {
        self.supports_on(capability, "")
    }

    /// Whether a server of this dialect and `VERSION()` can do `capability`.
    /// The version matters only on MySQL and MariaDB.
    pub fn supports_on(self, capability: Capability, version: &str) -> bool {
        use Capability::*;
        match (self, capability) {
            (_, Savepoints | Upsert) => true,
            // The bundled SQLite is newer than 3.39, which has RIGHT JOIN,
            // and 3.35, which has RETURNING.
            (_, RightJoin) => true,
            (Dialect::Sqlite | Dialect::Postgres, Returning) => true,
            // MariaDB has RETURNING from 10.5, MySQL not at all; the id comes
            // from LAST_INSERT_ID() on both.
            (Dialect::Mysql, Returning) => false,
            (Dialect::Sqlite | Dialect::Postgres, TransactionalDdl) => true,
            (Dialect::Mysql, TransactionalDdl) => false,
            // One writer at a time: a lock is left out, and so is a way round one.
            (Dialect::Sqlite, RowLocks | NoWait | SkipLocked) => false,
            (Dialect::Sqlite, Isolation(level)) => level == crate::Isolation::Serializable,
            (Dialect::Postgres, _) => true,
            (Dialect::Mysql, RowLocks | Isolation(_)) => true,
            (Dialect::Sqlite, RenameColumn) => true,
            (Dialect::Mysql, NoWait) => at_least(version, [8, 0, 1], [10, 3, 0]),
            (Dialect::Mysql, SkipLocked) => at_least(version, [8, 0, 1], [10, 6, 0]),
            (Dialect::Mysql, RenameColumn) => at_least(version, [8, 0, 0], [10, 5, 2]),
        }
    }

    /// Whether a MySQL or MariaDB server of this `VERSION()` has
    /// `RENAME COLUMN`: MySQL from 8.0, MariaDB from 10.5.2.
    pub fn renames_columns(version: &str) -> bool {
        Dialect::Mysql.supports_on(Capability::RenameColumn, version)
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

/// Something a database may or may not be able to do. Asked of a
/// [`Dialect`], or of a server with [`supports`](crate::supports):
///
/// ```ignore
/// if lynx::supports(&mut db, Capability::SkipLocked).await? { .. }
/// ```
///
/// Each answer is what LYNX writes for that database, not what would be
/// convenient: a feature that is missing is refused, or left out where the
/// database already gives what it is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Capability {
    /// Transactions nest: [`Database::transaction`](crate::Database::transaction)
    /// inside another sets a savepoint.
    Savepoints,
    /// An insert hands back its id in the same statement. Without it, the
    /// connection's last insert id is asked, which is right per statement.
    Returning,
    /// [`Query::upsert`](crate::Query::upsert) and `insert_missing`.
    Upsert,
    /// [`Query::right_join`](crate::Query::right_join).
    RightJoin,
    /// A change of structure is taken back with the transaction it ran in.
    /// MySQL and MariaDB commit each one as it runs, so a migration that
    /// fails halfway keeps the half that ran.
    TransactionalDdl,
    /// `lock_for_update` and `lock_shared` lock rows. SQLite runs one writer
    /// at a time, so the lock is left out there.
    RowLocks,
    /// `no_wait` after `lock_for_update`: MySQL from 8.0.1, MariaDB from 10.3.
    /// After `lock_shared` it is `FOR SHARE NOWAIT`, which MariaDB may not take.
    NoWait,
    /// `skip_locked` after `lock_for_update`: MySQL from 8.0.1, MariaDB from
    /// 10.6. After `lock_shared`, as for [`Capability::NoWait`].
    SkipLocked,
    /// `rename_column` in a migration: MySQL from 8.0, MariaDB from 10.5.2.
    RenameColumn,
    /// A transaction at this level. SQLite has only `Serializable`; a weaker
    /// level is refused rather than quietly made stronger. PostgreSQL runs
    /// `ReadUncommitted` as `ReadCommitted`, which is stricter than asked.
    Isolation(Isolation),
}

impl Capability {
    /// Whether the answer on MySQL and MariaDB depends on the server's version.
    pub(crate) fn depends_on_version(self) -> bool {
        matches!(
            self,
            Capability::NoWait | Capability::SkipLocked | Capability::RenameColumn
        )
    }
}

// Whether a `VERSION()` is at least the given MySQL one, or the MariaDB one if
// it is MariaDB. Something that cannot be read is no version at all.
fn at_least(version: &str, mysql: [u32; 3], mariadb: [u32; 3]) -> bool {
    let mut numbers = version
        .split(|c: char| !c.is_ascii_digit())
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let found = [(); 3].map(|()| numbers.next().unwrap_or(0));
    match version.contains("MariaDB") {
        true => found >= mariadb,
        false => found >= mysql,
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

    #[test]
    fn each_dialect_says_what_it_can_do() {
        use Capability::*;
        let everywhere = [
            Savepoints,
            Upsert,
            RightJoin,
            Capability::Isolation(crate::Isolation::Serializable),
        ];
        for dialect in [Dialect::Sqlite, Dialect::Postgres, Dialect::Mysql] {
            for capability in everywhere {
                assert!(dialect.supports(capability), "{dialect:?} {capability:?}");
            }
        }
        for capability in [
            RowLocks,
            NoWait,
            SkipLocked,
            Capability::Isolation(crate::Isolation::ReadCommitted),
        ] {
            assert!(!Dialect::Sqlite.supports(capability), "{capability:?}");
            assert!(Dialect::Postgres.supports(capability), "{capability:?}");
        }
        assert!(!Dialect::Mysql.supports(Returning));
        assert!(!Dialect::Mysql.supports(TransactionalDdl));
        assert!(Dialect::Sqlite.supports(RenameColumn) && Dialect::Sqlite.supports(TransactionalDdl));

        // On MySQL and MariaDB some answers wait for the server's version.
        for capability in [NoWait, SkipLocked, RenameColumn] {
            assert!(capability.depends_on_version());
            assert!(!Dialect::Mysql.supports(capability), "{capability:?}");
            assert!(Dialect::Mysql.supports_on(capability, "8.4.10"), "{capability:?}");
            assert!(!Dialect::Mysql.supports_on(capability, "5.7.44"), "{capability:?}");
            assert!(
                Dialect::Mysql.supports_on(capability, "11.4.2-MariaDB-ubu2404"),
                "{capability:?}"
            );
        }
        assert!(!Dialect::Mysql.supports_on(SkipLocked, "8.0.0"));
        assert!(Dialect::Mysql.supports_on(NoWait, "10.4.32-MariaDB"));
        assert!(!Dialect::Mysql.supports_on(SkipLocked, "10.5.9-MariaDB"));
        assert!(!RowLocks.depends_on_version() && !Returning.depends_on_version());
        // Only a MySQL-like version is read.
        assert!(Dialect::Postgres.supports_on(SkipLocked, "nonsense"));
    }
}
