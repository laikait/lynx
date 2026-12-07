//! A CSV file imported in the background, row by row.
//!
//! A module declares what it can import with `m.import(Import::new(..))`: a
//! name, a [`Schema`] for a row, and what to do with a row that passed. Then
//! `Imports::start` takes a file from a storage disk and queues the work, and
//! gives back an id to ask about.
//!
//! - A row is checked against the schema, and a row that fails (or that the
//!   handler refuses with an `Invalid` or a duplicate) is written to a list of
//!   rejections with its line and the reason. The import goes on without it.
//! - Each row is written in its own transaction, together with the progress
//!   record, so that a crash or a retry carries on after the last row that was
//!   committed and never imports a row twice.
//! - The file is fingerprinted when the import starts. A retry that finds a
//!   different file stops, because the rows already done could no longer be told.
//! - [`Imports::report`] is a CSV of the rejected rows, for the person who sent the file.
//!
//! The file is UTF-8 and comma separated, up to `imports.max_mb` (100), with a
//! header row of unique names. Columns the schema does not name are ignored; a
//! cell left blank counts as absent. Everything is written on
//! `imports.connection`, which is also the connection of the handler's transaction.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lynx_core::{BoxFuture, Config, Error, RequestContext, Result};
use lynx_database::{Connections, Database, Query, Transaction, Value as Sql};
use lynx_queue::{Job, Queue};
use lynx_schema::Schema;
use lynx_storage::Storage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::csv;

pub(crate) const TABLE: &str = "csv_imports";
const ROW: &str = "import_row";
pub(crate) const REJECTIONS: &str = "csv_import_rejections";

pub(crate) fn migrate(tables: &mut lynx_database::Tables) {
    tables.create(TABLE, |t| {
        t.id();
        t.string("kind");
        t.string("disk");
        t.string("file");
        t.string("fingerprint");
        t.text("headers");
        // queued, running, done or failed
        t.string("state");
        t.big_integer("total");
        t.big_integer("processed");
        t.big_integer("accepted");
        t.big_integer("rejected");
        t.text("error").nullable();
        t.big_integer("created_at");
        t.big_integer("finished_at").nullable();
    });
    tables.create(REJECTIONS, |t| {
        t.id();
        t.big_integer("import_id");
        t.big_integer("line");
        t.text("problem");
        t.text("cells");
        t.index(&["import_id", "line"]);
    });
}

pub(crate) fn unmigrate(tables: &mut lynx_database::Tables) {
    tables.drop(REJECTIONS);
    tables.drop(TABLE);
}

/// What whoever runs an import hands each row, such as who it is done for. See
/// [`Imports::run_with`]. `None` for an import run by its own job.
pub type Given = Option<Arc<dyn Any + Send + Sync>>;

/// What to do with a row that passed its schema, in the transaction that also
/// records it as done. An `Invalid` or `Duplicate` error rejects the row; any other
/// error stops the import to be tried again from this row.
pub type RowHandler = Arc<dyn for<'a> Fn(Value, Given, &'a mut Transaction) -> BoxFuture<'a, Result<()>> + Send + Sync>;

/// One kind of import a module offers.
pub struct Import {
    pub(crate) name: &'static str,
    schema: Schema,
    row: RowHandler,
}

impl Import {
    /// `handler` is written as `|row, tx| Box::pin(async move { .. })`.
    pub fn new<F>(name: &'static str, schema: Schema, handler: F) -> Self
    where
        F: for<'a> Fn(Value, &'a mut Transaction) -> BoxFuture<'a, Result<()>> + Send + Sync + 'static,
    {
        Self::given(name, schema, move |row, _, tx| handler(row, tx))
    }

    /// An import whose rows need what its runner hands over, as
    /// `|row, given, tx| Box::pin(async move { .. })`: the account and workspace a
    /// transfer runs for, say. Such an import is started with [`Imports::prepare`]
    /// and run with [`Imports::run_with`] by the code that knows them.
    pub fn given<F>(name: &'static str, schema: Schema, handler: F) -> Self
    where
        F: for<'a> Fn(Value, Given, &'a mut Transaction) -> BoxFuture<'a, Result<()>> + Send + Sync + 'static,
    {
        Self {
            name,
            schema,
            row: Arc::new(handler),
        }
    }
}

/// The queued work of one import.
#[derive(Serialize, Deserialize)]
pub struct RunImport {
    pub import: i64,
}

impl Job for RunImport {
    const NAME: &'static str = "workflow.import";
}

#[derive(Debug, Clone)]
pub struct ImportSettings {
    connection: Option<String>,
    largest: u64,
}

impl ImportSettings {
    pub fn from_config(config: &Config) -> Self {
        Self {
            connection: config
                .str("imports.connection")
                .filter(|c| !c.is_empty())
                .map(str::to_owned),
            largest: config.u64("imports.max_mb", 100).clamp(1, 1024) * 1024 * 1024,
        }
    }
}

/// How an import is getting on.
#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    pub id: i64,
    pub kind: String,
    /// `queued`, `running`, `done` or `failed`.
    pub state: String,
    /// Rows in the file, not counting the header.
    pub total: i64,
    /// Rows dealt with, accepted or rejected.
    pub processed: i64,
    pub accepted: i64,
    pub rejected: i64,
    /// Why it stopped, for a `failed` one.
    pub error: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Deserialize)]
struct Stored {
    kind: String,
    disk: String,
    file: String,
    fingerprint: String,
    headers: String,
    state: String,
    processed: i64,
    accepted: i64,
    rejected: i64,
}

#[derive(Deserialize)]
struct Rejected {
    line: i64,
    problem: String,
    cells: String,
}

pub struct Imports {
    kinds: HashMap<&'static str, Import>,
    settings: ImportSettings,
    connections: Arc<Connections>,
    storage: Arc<Storage>,
    queue: Arc<Queue>,
}

fn now() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    i64::try_from(secs).unwrap_or(i64::MAX)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn refused(message: impl Into<String>) -> Error {
    Error::http(422, message)
}

// Everything the file has to satisfy before any row is looked at.
fn read(bytes: &[u8], import: &Import) -> Result<(Vec<String>, Vec<csv::Record>)> {
    let text = std::str::from_utf8(bytes).map_err(|_| refused("The file is not UTF-8 text."))?;
    let mut records = csv::parse(text).map_err(|e| refused(format!("The file is not valid CSV: {e}.")))?;
    if records.is_empty() {
        return Err(refused("The file is empty."));
    }
    let headers: Vec<String> = records.remove(0).cells.iter().map(|h| h.trim().to_owned()).collect();
    if headers.iter().any(String::is_empty) {
        return Err(refused("A column of the header has no name."));
    }
    for (i, header) in headers.iter().enumerate() {
        if headers[..i].contains(header) {
            return Err(refused(format!("The column \"{header}\" is in the header twice.")));
        }
    }
    let missing: Vec<&str> = import
        .schema
        .required()
        .into_iter()
        .filter(|name| !headers.iter().any(|h| h == name))
        .collect();
    if !missing.is_empty() {
        return Err(refused(format!("The file has no column {}.", missing.join(", "))));
    }
    Ok((headers, records))
}

impl Imports {
    pub fn new(
        kinds: Vec<Import>,
        settings: ImportSettings,
        connections: Arc<Connections>,
        storage: Arc<Storage>,
        queue: Arc<Queue>,
    ) -> Result<Self> {
        let mut by_name = HashMap::new();
        for kind in kinds {
            let name = kind.name;
            if name.is_empty() || by_name.insert(name, kind).is_some() {
                return Err(Error::boot(format!(
                    "the import \"{name}\" is declared twice or has no name"
                )));
            }
        }
        Ok(Self {
            kinds: by_name,
            settings,
            connections,
            storage,
            queue,
        })
    }

    fn database(&self) -> Result<Database> {
        self.connections.get(self.settings.connection.as_deref())
    }

    fn kind(&self, name: &str) -> Result<&Import> {
        self.kinds
            .get(name)
            .ok_or_else(|| Error::internal(format!("no import is declared as \"{name}\"")))
    }

    /// Checks the file on `disk`, and queues its import. The file has to stay where
    /// it is until the import is done. A file that cannot be imported at all (not
    /// UTF-8, bad quoting, a missing column, too big) is refused here with a 422,
    /// which is safe to show to whoever sent it.
    pub async fn start(&self, ctx: &RequestContext, kind: &str, disk: &str, file: &str) -> Result<i64> {
        let id = self.prepare(kind, disk, file).await?;
        self.queue.push(ctx, &RunImport { import: id }).await?;
        Ok(id)
    }

    /// Whether a module declared an import of this name.
    pub fn declares(&self, kind: &str) -> bool {
        self.kinds.contains_key(kind)
    }

    /// [`Imports::start`] without the job: the caller queues work of its own that
    /// calls [`Imports::run_with`].
    pub async fn prepare(&self, kind: &str, disk: &str, file: &str) -> Result<i64> {
        let import = self.kind(kind)?;
        let disk_handle = self.storage.disk(disk)?;
        match disk_handle.size(file).await? {
            None => return Err(Error::internal("the file to import is not there")),
            Some(size) if size > self.settings.largest => {
                return Err(refused(format!(
                    "The file is larger than {} MB.",
                    self.settings.largest / 1024 / 1024
                )));
            }
            Some(_) => {}
        }
        let bytes = disk_handle
            .get(file)
            .await?
            .ok_or_else(|| Error::internal("the file to import is not there"))?;
        let (headers, records) = read(&bytes, import)?;
        let id = Query::table(TABLE)
            .insert_id(
                &mut self.database()?,
                vec![
                    ("kind", kind.into()),
                    ("disk", disk.into()),
                    ("file", file.into()),
                    ("fingerprint", hex(&Sha256::digest(&bytes)).into()),
                    (
                        "headers",
                        serde_json::to_string(&headers).map_err(Error::internal)?.into(),
                    ),
                    ("state", "queued".into()),
                    ("total", Sql::Int(i64::try_from(records.len()).unwrap_or(i64::MAX))),
                    ("processed", Sql::Int(0)),
                    ("accepted", Sql::Int(0)),
                    ("rejected", Sql::Int(0)),
                    ("created_at", Sql::Int(now())),
                ],
            )
            .await?;
        Ok(id)
    }

    pub async fn status(&self, id: i64) -> Result<Option<Status>> {
        Query::table(TABLE)
            .filter("id", "=", id)
            .first_as(&mut self.database()?)
            .await
    }

    /// The rejected rows as a CSV: the line of the file, the reason, then the cells
    /// as they were sent under the file's own header. A cell that starts like a
    /// formula is made text, since a spreadsheet would run it. `None` if there is
    /// no such import.
    pub async fn report(&self, id: i64) -> Result<Option<String>> {
        let mut db = self.database()?;
        let Some(stored) = Query::table(TABLE)
            .filter("id", "=", id)
            .first_as::<Stored>(&mut db)
            .await?
        else {
            return Ok(None);
        };
        let headers: Vec<String> = serde_json::from_str(&stored.headers).map_err(Error::internal)?;
        let rows: Vec<Rejected> = Query::table(REJECTIONS)
            .filter("import_id", "=", id)
            .order_by("line")
            .get_as(&mut db)
            .await?;
        let mut out = String::new();
        csv::write_record(
            &mut out,
            ["line", "problem"]
                .into_iter()
                .chain(headers.iter().map(String::as_str)),
        );
        for row in rows {
            let cells: Vec<String> = serde_json::from_str(&row.cells).unwrap_or_default();
            let line = row.line.to_string();
            csv::write_record(
                &mut out,
                [line.as_str(), row.problem.as_str()]
                    .into_iter()
                    .chain(cells.iter().map(String::as_str)),
            );
        }
        Ok(Some(out))
    }

    /// Deletes the imports that finished (or failed) more than `days` ago, with their
    /// rejections. The files stay on their disks.
    pub async fn prune(&self, days: u64) -> Result<u64> {
        let mut db = self.database()?;
        let old: Vec<i64> = Query::table(TABLE)
            .filter_in("state", ["done", "failed"])
            .filter("finished_at", "<", crate::audit::cutoff(days))
            .column(&mut db, "id")
            .await?
            .iter()
            .filter_map(|v| if let Sql::Int(id) = v { Some(*id) } else { None })
            .collect();
        for chunk in old.chunks(500) {
            let mut tx = db.begin().await?;
            Query::table(REJECTIONS)
                .filter_in("import_id", chunk.iter().copied())
                .delete(&mut tx)
                .await?;
            Query::table(TABLE)
                .filter_in("id", chunk.iter().copied())
                .delete(&mut tx)
                .await?;
            tx.commit().await?;
        }
        Ok(old.len() as u64)
    }

    /// Deletes one import and its rejections, whatever its state. The file stays
    /// on its disk. Whether there was one.
    pub async fn forget(&self, id: i64) -> Result<bool> {
        let mut tx = self.database()?.begin().await?;
        Query::table(REJECTIONS)
            .filter("import_id", "=", id)
            .delete(&mut tx)
            .await?;
        let gone = Query::table(TABLE).filter("id", "=", id).delete(&mut tx).await?;
        tx.commit().await?;
        Ok(gone > 0)
    }

    async fn stop(&self, id: i64, state: &str, error: Option<&str>) {
        let changes = vec![
            ("state", state.into()),
            ("error", error.map_or(Sql::Null, Into::into)),
            ("finished_at", Sql::Int(now())),
        ];
        let result = async {
            Query::table(TABLE)
                .filter("id", "=", id)
                .update(&mut self.database()?, changes)
                .await
        };
        if let Err(error) = result.await {
            tracing::error!(%error, import = id, "an import could not be marked as stopped");
        }
    }

    /// Does the import's work, from the first row not yet committed. For the job.
    pub async fn run(&self, id: i64) -> Result<()> {
        self.run_with(id, None).await
    }

    /// [`Imports::run`], handing `given` to every row.
    pub async fn run_with(&self, id: i64, given: Given) -> Result<()> {
        let mut db = self.database()?;
        let Some(stored) = Query::table(TABLE)
            .filter("id", "=", id)
            .first_as::<Stored>(&mut db)
            .await?
        else {
            return Ok(());
        };
        if stored.state == "done" {
            return Ok(());
        }
        let import = self.kind(&stored.kind)?;
        Query::table(TABLE)
            .filter("id", "=", id)
            .update(&mut db, vec![("state", "running".into()), ("error", Sql::Null)])
            .await?;
        match self.work(id, import, &stored, &given).await {
            Ok(None) => {
                self.stop(id, "done", None).await;
                Ok(())
            }
            // Nothing a retry could change.
            Ok(Some(why)) => {
                self.stop(id, "failed", Some(&why)).await;
                Ok(())
            }
            Err(error) => {
                tracing::error!(%error, import = id, "an import stopped on an error");
                self.stop(id, "failed", Some("It stopped on an error. See the log."))
                    .await;
                Err(error)
            }
        }
    }

    // `Some(reason)` for an import that can never be finished.
    async fn work(&self, id: i64, import: &Import, stored: &Stored, given: &Given) -> Result<Option<String>> {
        let disk = self.storage.disk(&stored.disk)?;
        let Some(bytes) = disk.get(&stored.file).await? else {
            return Ok(Some("The file is gone.".to_owned()));
        };
        if hex(&Sha256::digest(&bytes)) != stored.fingerprint {
            return Ok(Some("The file changed after the import started.".to_owned()));
        }
        let (headers, records) = read(&bytes, import)?;
        let db = self.database()?;
        let (mut accepted, mut rejected) = (stored.accepted, stored.rejected);
        let done = usize::try_from(stored.processed).unwrap_or(0);
        for (index, record) in records.into_iter().enumerate().skip(done) {
            let mut tx = db.begin().await?;
            let problem = self.row(import, &headers, &record, given.clone(), &mut tx).await?;
            match problem {
                None => accepted += 1,
                Some(problem) => {
                    rejected += 1;
                    Query::table(REJECTIONS)
                        .insert(
                            &mut tx,
                            vec![
                                ("import_id", id.into()),
                                ("line", Sql::Int(i64::try_from(record.line).unwrap_or(i64::MAX))),
                                ("problem", problem.into()),
                                (
                                    "cells",
                                    serde_json::to_string(&record.cells).map_err(Error::internal)?.into(),
                                ),
                            ],
                        )
                        .await?;
                }
            }
            Query::table(TABLE)
                .filter("id", "=", id)
                .update(
                    &mut tx,
                    vec![
                        ("processed", Sql::Int(i64::try_from(index + 1).unwrap_or(i64::MAX))),
                        ("accepted", accepted.into()),
                        ("rejected", rejected.into()),
                    ],
                )
                .await?;
            tx.commit().await?;
        }
        Ok(None)
    }

    // `Some(reason)` when the row is rejected. Any other failure is an error, which
    // leaves the transaction to roll back.
    async fn row(
        &self,
        import: &Import,
        headers: &[String],
        record: &csv::Record,
        given: Given,
        tx: &mut Transaction,
    ) -> Result<Option<String>> {
        if record.cells.len() != headers.len() {
            return Ok(Some(format!(
                "The row has {} cells and the header has {}.",
                record.cells.len(),
                headers.len()
            )));
        }
        let pairs: Vec<(String, String)> = headers.iter().cloned().zip(record.cells.iter().cloned()).collect();
        let data = import.schema.form(&pairs);
        let row = match import.schema.validate(&data) {
            Ok(row) => row,
            Err(problems) => return Ok(Some(problems.to_string())),
        };
        // What the handler wrote before it refused the row is undone; the rest stands.
        tx.savepoint(ROW).await?;
        let problem = match (import.row)(row, given, tx).await {
            Ok(()) => None,
            Err(Error::Invalid(problems)) => Some(problems.to_string()),
            Err(Error::Duplicate(_)) => Some("It exists already.".to_owned()),
            Err(Error::Http { status, message }) if status < 500 => Some(message),
            Err(error) => return Err(error),
        };
        if problem.is_some() {
            tx.rollback_to(ROW).await?;
        }
        tx.release(ROW).await?;
        Ok(problem)
    }
}
