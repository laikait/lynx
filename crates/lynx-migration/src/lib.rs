//! Module-owned migrations and seeders, run in module order and then name order.

use std::collections::HashMap;

use lynx_core::{BoxFuture, Error, Result};
use lynx_database::{
    Capability, Database, Dialect, Executor, Planned, Query, Sent, Tables, Transaction, Value, supports,
};

const TABLE: &str = "migrations";

#[derive(Clone, Copy)]
pub struct Migration {
    up: fn(&mut Tables),
    down: Option<fn(&mut Tables)>,
}

impl Migration {
    pub const fn new(up: fn(&mut Tables)) -> Self {
        Self { up, down: None }
    }

    pub const fn reversible(mut self, down: fn(&mut Tables)) -> Self {
        self.down = Some(down);
        self
    }
}

/// A seeder must be safe to run again: nothing records that it ran.
pub type Seeder = for<'a> fn(&'a mut Transaction) -> BoxFuture<'a, Result<()>>;

#[derive(Clone, Copy)]
pub struct Owned<T> {
    pub module: &'static str,
    pub name: &'static str,
    pub item: T,
}

impl<T> Owned<T> {
    pub fn id(&self) -> String {
        format!("{}:{}", self.module, self.name)
    }
}

pub struct Status {
    pub id: String,
    pub batch: Option<i64>,
}

struct Record {
    batch: i64,
    position: i64,
}

/// `migrations` must already be in the order they should run.
pub struct Migrator<'a> {
    database: Database,
    migrations: &'a [Owned<Migration>],
}

impl<'a> Migrator<'a> {
    pub fn new(database: Database, migrations: &'a [Owned<Migration>]) -> Self {
        Self { database, migrations }
    }

    pub async fn status(&self) -> Result<Vec<Status>> {
        let ran = self.ran().await?;
        Ok(self
            .migrations
            .iter()
            .map(|m| Status {
                id: m.id(),
                batch: ran.get(&m.id()).map(|r| r.batch),
            })
            .collect())
    }

    /// The statements each pending migration would send. Runs nothing.
    pub async fn pretend(&self) -> Result<Vec<(String, Vec<String>)>> {
        let ran = self.ran().await?;
        let dialect = self.database.dialect();
        self.migrations
            .iter()
            .filter(|m| !ran.contains_key(&m.id()))
            .map(|m| {
                let mut tables = Tables::default();
                (m.item.up)(&mut tables);
                Ok((m.id(), tables.statements(dialect)?))
            })
            .collect()
    }

    /// Runs every pending migration as one batch, each in its own transaction.
    pub async fn migrate(&self) -> Result<Vec<String>> {
        let _alone = self.database.migration_lock().await?;
        self.create_table().await?;
        let ran = self.ran().await?;
        let batch = ran.values().map(|r| r.batch).max().unwrap_or(0) + 1;
        let mut position = ran.values().map(|r| r.position).max().unwrap_or(0);
        let mut applied = Vec::new();
        for migration in self.migrations.iter().filter(|m| !ran.contains_key(&m.id())) {
            let mut tables = Tables::default();
            (migration.item.up)(&mut tables);
            let mut transaction = begin(&self.database, &tables).await?;
            apply(&mut transaction, &tables, &migration.id()).await?;
            position += 1;
            Query::table(TABLE)
                .insert(
                    &mut transaction,
                    vec![
                        ("id", migration.id().into()),
                        ("batch", batch.into()),
                        ("position", position.into()),
                    ],
                )
                .await?;
            transaction.commit().await?;
            applied.push(migration.id());
        }
        Ok(applied)
    }

    /// Undoes the newest `batches` batches. Refused before anything runs if any
    /// migration in range has gone or cannot be reversed.
    pub async fn rollback(&self, batches: usize) -> Result<Vec<String>> {
        let _alone = self.database.migration_lock().await?;
        let ran = self.ran().await?;
        let mut numbers: Vec<i64> = ran.values().map(|r| r.batch).collect();
        numbers.sort_unstable_by(|a, b| b.cmp(a));
        numbers.dedup();
        numbers.truncate(batches);

        let mut targets: Vec<(&String, &Record)> = ran.iter().filter(|(_, r)| numbers.contains(&r.batch)).collect();
        targets.sort_by_key(|(_, r)| std::cmp::Reverse(r.position));

        let mut plan = Vec::new();
        for (id, _) in targets {
            let migration = self
                .migrations
                .iter()
                .find(|m| &m.id() == id)
                .ok_or_else(|| Error::internal(format!("{id} ran but no longer exists")))?;
            let down = migration
                .item
                .down
                .ok_or_else(|| Error::internal(format!("{id} cannot be reversed")))?;
            plan.push((id.clone(), down));
        }

        let mut undone = Vec::new();
        for (id, down) in plan {
            let mut tables = Tables::default();
            down(&mut tables);
            let mut transaction = begin(&self.database, &tables).await?;
            apply(&mut transaction, &tables, &id).await?;
            Query::table(TABLE)
                .filter("id", "=", id.as_str())
                .delete(&mut transaction)
                .await?;
            transaction.commit().await?;
            undone.push(id);
        }
        Ok(undone)
    }

    async fn create_table(&self) -> Result<()> {
        let mut database = self.database.clone();
        let statement = database.dialect().migrations_table();
        database.execute(statement, Vec::new()).await.map(drop)
    }

    async fn ran(&self) -> Result<HashMap<String, Record>> {
        let mut database = self.database.clone();
        let query = database.dialect().table_exists();
        let exists = database.fetch(query, vec![Value::from(TABLE)]).await?;
        if exists.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = Query::table(TABLE).get(&mut database).await?;
        rows.iter()
            .map(|row| {
                let record = Record {
                    batch: row.int("batch")?,
                    position: row.int("position")?,
                };
                Ok((row.text("id")?.to_owned(), record))
            })
            .collect()
    }
}

// A SQLite migration that rebuilds a table runs with foreign keys off, so that
// dropping the table sets off no ON DELETE of the tables pointing at it. Each
// rebuild is checked before the commit instead.
async fn begin(database: &Database, tables: &Tables) -> Result<Transaction> {
    let dialect = database.dialect();
    let rebuilds = dialect == Dialect::Sqlite
        && tables
            .plan(dialect)?
            .iter()
            .any(|step| matches!(step, Planned::Rebuild(_)));
    match rebuilds {
        true => database.begin_without_foreign_keys().await,
        false => database.begin().await,
    }
}

async fn apply(transaction: &mut Transaction, tables: &Tables, id: &str) -> Result<()> {
    let kept = match transaction.dialect().supports(Capability::TransactionalDdl) {
        true => "and was rolled back",
        false => "and is not recorded, but the changes of structure made before it failed are kept",
    };
    let planned = tables.plan(transaction.dialect())?;
    // Asked first: on these servers what ran before a refusal would stay.
    if tables.renames_columns() && !supports(transaction, Capability::RenameColumn).await? {
        return Err(Error::internal(format!(
            "migration {id} renames a column, which needs MySQL 8.0 or MariaDB 10.5.2"
        )));
    }
    let failed = |e: Error| Error::internal(format!("migration {id} failed {kept}: {e}"));
    for step in planned {
        match step {
            Planned::Sql(statement) => {
                transaction.execute(&statement, Vec::new()).await.map_err(failed)?;
            }
            // Written from the table as it is by now, and checked once done.
            Planned::Rebuild(rebuild) => {
                for statement in rebuild.statements(transaction).await.map_err(failed)? {
                    transaction.execute(&statement, Vec::new()).await.map_err(failed)?;
                }
                rebuild.check(transaction).await.map_err(failed)?;
            }
        }
    }
    Ok(())
}

/// Runs seeders in order, each in its own transaction.
pub async fn seed(database: &Database, seeders: &[Owned<Seeder>], module: Option<&str>) -> Result<Vec<String>> {
    let mut ran = Vec::new();
    for seeder in seeders.iter().filter(|s| module.is_none_or(|m| s.module == m)) {
        let mut transaction = database.begin().await?;
        (seeder.item)(&mut transaction)
            .await
            .map_err(|e| Error::internal(format!("seeder {} failed: {e}", seeder.id())))?;
        transaction.commit().await?;
        ran.push(seeder.id());
    }
    Ok(ran)
}

/// What each seeder would send, by running them all in one transaction that is
/// then rolled back, so that a later seeder sees what an earlier one wrote. The
/// statements really run: a sequence or auto-increment still moves on, and a
/// statement that commits by itself (DDL on MySQL) is not undone.
pub async fn seed_pretend(
    database: &Database,
    seeders: &[Owned<Seeder>],
    module: Option<&str>,
) -> Result<Vec<(String, Vec<Sent>)>> {
    let mut sent = Vec::new();
    let mut transaction = database.begin().await?;
    transaction.record();
    for seeder in seeders.iter().filter(|s| module.is_none_or(|m| s.module == m)) {
        let outcome = (seeder.item)(&mut transaction).await;
        let statements = transaction.take_log();
        if let Err(e) = outcome {
            transaction.rollback().await?;
            return Err(Error::internal(format!("seeder {} failed: {e}", seeder.id())));
        }
        sent.push((seeder.id(), statements));
    }
    transaction.rollback().await?;
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notes() -> Owned<Migration> {
        fn up(tables: &mut Tables) {
            tables.create("notes", |t| {
                t.id();
                t.string("title").unique();
            });
        }
        fn down(tables: &mut Tables) {
            tables.drop("notes");
        }
        Owned {
            module: "Notes",
            name: "2026_12_02_000000_create_notes",
            item: Migration::new(up).reversible(down),
        }
    }

    fn broken() -> Owned<Migration> {
        // The second statement fails: the table already exists.
        fn up(tables: &mut Tables) {
            tables.create("half", |t| {
                t.id();
            });
            tables.create("half", |t| {
                t.id();
            });
        }
        Owned {
            module: "Notes",
            name: "2026_12_02_000001_broken",
            item: Migration::new(up),
        }
    }

    #[tokio::test]
    async fn migrate_once_then_roll_back() {
        let database = Database::open("sqlite::memory:", 1).unwrap();
        let migrations = [notes()];
        let migrator = Migrator::new(database, &migrations);

        assert_eq!(migrator.migrate().await.unwrap().len(), 1);
        assert!(migrator.migrate().await.unwrap().is_empty());
        assert_eq!(migrator.rollback(1).await.unwrap().len(), 1);
        assert_eq!(migrator.status().await.unwrap()[0].batch, None);
    }

    #[tokio::test]
    async fn a_failed_migration_leaves_nothing_behind() {
        let database = Database::open("sqlite::memory:", 1).unwrap();
        let migrations = [broken()];

        assert!(Migrator::new(database.clone(), &migrations).migrate().await.is_err());

        let mut database = database;
        let tables = database
            .fetch("SELECT name FROM sqlite_master WHERE name = 'half'", Vec::new())
            .await
            .unwrap();
        assert!(tables.is_empty());
    }

    fn first(t: &mut Transaction) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            Query::table("notes").insert(t, vec![("title", "first".into())]).await?;
            Ok(())
        })
    }

    // Sees what `first` wrote, as it would in a real run.
    fn second(t: &mut Transaction) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let rows = t.fetch("SELECT COUNT(*) AS n FROM notes", Vec::new()).await?;
            let title = format!("after {}", rows[0].int("n")?);
            Query::table("notes").insert(t, vec![("title", title.into())]).await?;
            Ok(())
        })
    }

    fn failing(t: &mut Transaction) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            t.execute("INSERT INTO nowhere (x) VALUES (1)", Vec::new()).await?;
            Ok(())
        })
    }

    fn seeder(name: &'static str, item: Seeder) -> Owned<Seeder> {
        Owned {
            module: "Notes",
            name,
            item,
        }
    }

    async fn count(database: &Database) -> i64 {
        let mut database = database.clone();
        let rows = database
            .fetch("SELECT COUNT(*) AS n FROM notes", Vec::new())
            .await
            .unwrap();
        rows[0].int("n").unwrap()
    }

    #[tokio::test]
    async fn pretending_to_seed_shows_each_seeders_statements_and_keeps_nothing() {
        let database = Database::open("sqlite::memory:", 1).unwrap();
        Migrator::new(database.clone(), &[notes()]).migrate().await.unwrap();
        let seeders = [seeder("first", first), seeder("second", second)];

        let sent = seed_pretend(&database, &seeders, None).await.unwrap();

        assert_eq!(count(&database).await, 0);
        let ids: Vec<&str> = sent.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["Notes:first", "Notes:second"]);
        assert_eq!(sent[0].1.len(), 1);
        assert!(sent[0].1[0].sql.starts_with("INSERT INTO"), "{:?}", sent[0].1);
        assert_eq!(sent[0].1[0].bindings, [Value::from("first")]);
        assert_eq!(sent[1].1[1].bindings, [Value::from("after 1")]);

        let only = seed_pretend(&database, &seeders, Some("Other")).await.unwrap();
        assert!(only.is_empty());
    }

    #[tokio::test]
    async fn a_failing_seeder_stops_the_pretence_and_keeps_nothing() {
        let database = Database::open("sqlite::memory:", 1).unwrap();
        Migrator::new(database.clone(), &[notes()]).migrate().await.unwrap();
        let seeders = [seeder("first", first), seeder("failing", failing)];

        let error = seed_pretend(&database, &seeders, None).await.unwrap_err().to_string();

        assert!(error.contains("seeder Notes:failing failed"), "{error}");
        assert_eq!(count(&database).await, 0);
    }
}
