//! What the application says about itself, written down. Code uses the
//! `tracing` macros (`tracing::warn!(user = id, "refused")`); this crate is
//! where those events go: standard error, a file a day, a database table. Which
//! of them, how much, and what is hidden is `config/logging.toml`, not the code.
//!
//! An event's channel is its `target:`, when that is a plain name
//! (`tracing::info!(target: "audit", ...)`); every other event is on `app`.
//! Fields named like a secret (`password`, `token`, `authorization`, ...) are
//! never written, and nothing logged can start a line of its own.
//!
//! Logging does not fail the request. A writer that fails five times in a row
//! is stopped, and `log:status` says so.

mod database;
mod layer;
mod record;
mod writers;

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use lynx_core::{Config, Error, Result};
use lynx_database::Connections;
use tracing::Level;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

pub use database::{DatabaseWriter, MIGRATION, MIGRATION_NAME, TABLE, prune as prune_table};
pub use layer::LogLayer;
pub use record::{MAX_FIELDS, MAX_STRING, REDACTED, Record, made_safe, parse_level};
pub use writers::{FileWriter, Format, StderrWriter};

const GIVE_UP_AFTER: u32 = 5;
const KEPT_FAILURES: usize = 20;

/// Somewhere a record goes.
pub trait Writer: Send + Sync {
    /// Says where it is, for a person reading `log:status`.
    fn describe(&self) -> String;

    fn write(&self, record: &Record) -> std::result::Result<(), String>;

    /// `false` once the writer has given up by itself, as the database one does.
    fn working(&self) -> bool {
        true
    }
}

#[derive(Default)]
pub(crate) struct Counters {
    pub written: AtomicU64,
    pub dropped: AtomicU64,
    failures: Mutex<Vec<String>>,
}

impl Counters {
    pub fn failed(&self, message: String) {
        let mut failures = self.failures.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if failures.len() < KEPT_FAILURES && !failures.contains(&message) {
            failures.push(message);
        }
    }
}

struct Slot {
    writer: Box<dyn Writer>,
    max: Level,
    bad: AtomicU32,
    stopped: AtomicBool,
}

struct Pipeline {
    slots: Vec<Arc<Slot>>,
    redact: Vec<String>,
}

fn slot(writer: impl Writer + 'static, max: Level) -> Arc<Slot> {
    Arc::new(Slot {
        writer: Box::new(writer),
        max,
        bad: AtomicU32::new(0),
        stopped: AtomicBool::new(false),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Stderr,
    File,
    Database,
}

#[derive(Debug, Clone)]
struct FileSettings {
    directory: PathBuf,
    prefix: String,
    retention_days: u32,
    level: Option<Level>,
}

#[derive(Debug, Clone)]
struct DatabaseSettings {
    connection: Option<String>,
    retention_days: u32,
    level: Option<Level>,
    queue: usize,
}

/// What `config/logging.toml` says.
#[derive(Debug, Clone)]
pub struct LogSettings {
    level: Level,
    writers: Vec<Kind>,
    format: Format,
    redact: Vec<String>,
    stderr_level: Option<Level>,
    file: FileSettings,
    database: DatabaseSettings,
}

fn level_setting(config: &Config, key: &str) -> Result<Option<Level>> {
    match config.str(key).filter(|text| !text.is_empty()) {
        None => Ok(None),
        Some(text) => parse_level(text).map(Some).ok_or_else(|| {
            Error::boot(format!(
                "{key} is \"{text}\": it can be error, warn, info, debug or trace"
            ))
        }),
    }
}

impl LogSettings {
    /// `folder` is what a relative `logging.file.path` is below, and the
    /// default, `<folder>/logs`.
    pub fn from_config(config: &Config, folder: Option<&Path>) -> Result<Self> {
        let development = config.str("app.env").is_some_and(|env| env != "production");
        let level =
            level_setting(config, "logging.level")?.unwrap_or(if development { Level::DEBUG } else { Level::INFO });
        let names = match config.get("logging.writers") {
            None => vec!["stderr".to_owned()],
            Some(_) => config.strings("logging.writers"),
        };
        let mut writers = Vec::new();
        for name in &names {
            let kind = match name.as_str() {
                "stderr" => Kind::Stderr,
                "file" => Kind::File,
                "database" => Kind::Database,
                "syslog" => {
                    return Err(Error::boot(
                        "logging.writers: \"syslog\" is not built; use stderr, and let the service manager collect it",
                    ));
                }
                other => {
                    return Err(Error::boot(format!(
                        "logging.writers has \"{other}\": it can be stderr, file or database"
                    )));
                }
            };
            if !writers.contains(&kind) {
                writers.push(kind);
            }
        }
        let format = match config.str("logging.format").unwrap_or("text") {
            "text" => Format::Text,
            "json" => Format::Json,
            other => {
                return Err(Error::boot(format!(
                    "logging.format is \"{other}\": it can be text or json"
                )));
            }
        };
        let redact = config
            .strings("logging.redact")
            .into_iter()
            .map(|word| word.to_ascii_lowercase())
            .filter(|word| !word.is_empty())
            .collect();

        let directory = match config.str("logging.file.path").filter(|path| !path.is_empty()) {
            Some(path) => resolve("logging.file.path", path, folder)?,
            None => match folder {
                Some(folder) => folder.join("logs"),
                None if writers.contains(&Kind::File) => {
                    return Err(Error::boot("logging.file.path: say where the files go"));
                }
                None => PathBuf::new(),
            },
        };
        let prefix = config.str("logging.file.prefix").unwrap_or("app");
        let valid = !prefix.is_empty()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
        if !valid {
            return Err(Error::boot("logging.file.prefix is lowercase letters, digits, - and _"));
        }
        let days = |key: &str| u32::try_from(config.u64(key, 0).min(36_500)).unwrap_or(0);
        Ok(Self {
            level,
            writers,
            format,
            redact,
            stderr_level: level_setting(config, "logging.stderr.level")?,
            file: FileSettings {
                directory,
                prefix: prefix.to_owned(),
                retention_days: days("logging.file.retention_days"),
                level: level_setting(config, "logging.file.level")?,
            },
            database: DatabaseSettings {
                connection: config
                    .str("logging.database.connection")
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
                retention_days: days("logging.database.retention_days"),
                level: level_setting(config, "logging.database.level")?,
                queue: usize::try_from(config.u64("logging.database.queue", 10_000).clamp(1, 1_000_000))
                    .unwrap_or(10_000),
            },
        })
    }

    pub fn level(&self) -> Level {
        self.level
    }

    pub fn uses_database(&self) -> bool {
        self.writers.contains(&Kind::Database)
    }
}

fn resolve(key: &str, path: &str, folder: Option<&Path>) -> Result<PathBuf> {
    let path = Path::new(path);
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    let folder =
        folder.ok_or_else(|| Error::boot(format!("{key} is relative, and this application has no storage folder")))?;
    if path.components().any(|part| !matches!(part, Component::Normal(_))) {
        return Err(Error::boot(format!(
            "{key} is relative, so it cannot hold . or ..: write a path from the storage folder, or an absolute one"
        )));
    }
    Ok(folder.join(path))
}

// More verbose means a greater rank, so a writer may only ask for less than the whole.
fn stricter(a: Level, b: Option<Level>) -> Level {
    match b {
        Some(b) if record::rank(b) < record::rank(a) => b,
        _ => a,
    }
}

struct Attached {
    sender: tokio::sync::mpsc::Sender<database::Message>,
    task: tokio::task::JoinHandle<()>,
    connections: Arc<Connections>,
}

struct Inner {
    pipeline: RwLock<Arc<Pipeline>>,
    rank: AtomicU8,
    counters: Arc<Counters>,
    settings: Mutex<Option<LogSettings>>,
    database: Mutex<Option<Attached>>,
}

/// The handle on logging. Cheap to clone.
#[derive(Clone)]
pub struct Logs {
    inner: Arc<Inner>,
}

thread_local! {
    static WRITING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What `log:status` shows.
#[derive(Debug, Clone)]
pub struct Status {
    pub level: Level,
    /// Each writer, as it describes itself, and whether it still works.
    pub writers: Vec<(String, bool)>,
    pub failures: Vec<String>,
    pub written: u64,
    pub dropped: u64,
}

impl Default for Logs {
    fn default() -> Self {
        Self::new()
    }
}

impl Logs {
    /// Writes to standard error, as text, from `info` up, until [`Logs::configure`].
    pub fn new() -> Self {
        let first = Pipeline {
            slots: vec![slot(StderrWriter::new(Format::Text), Level::INFO)],
            redact: Vec::new(),
        };
        Self {
            inner: Arc::new(Inner {
                pipeline: RwLock::new(Arc::new(first)),
                rank: AtomicU8::new(record::rank(Level::INFO)),
                counters: Arc::default(),
                settings: Mutex::new(None),
                database: Mutex::new(None),
            }),
        }
    }

    /// Makes this the place every `tracing` event of the process goes to. Where
    /// something else already is, this stays unused.
    pub fn install() -> Self {
        let logs = Self::new();
        let _ = tracing_subscriber::registry().with(logs.layer()).try_init();
        logs
    }

    pub fn layer(&self) -> LogLayer {
        LogLayer(self.clone())
    }

    /// Whether an event of this level is wanted by any writer.
    pub fn wants(&self, level: Level) -> bool {
        record::rank(level) <= self.inner.rank.load(Ordering::Relaxed)
    }

    /// Sets the writers other than the database. Returns what to say about them.
    pub fn configure(&self, settings: &LogSettings) {
        let mut slots: Vec<Arc<Slot>> = Vec::new();
        for kind in &settings.writers {
            match kind {
                Kind::Stderr => slots.push(slot(
                    StderrWriter::new(settings.format),
                    stricter(settings.level, settings.stderr_level),
                )),
                Kind::File => slots.push(slot(
                    FileWriter::new(
                        &settings.file.directory,
                        &settings.file.prefix,
                        settings.file.retention_days,
                        settings.format,
                    ),
                    stricter(settings.level, settings.file.level),
                )),
                // Needs connections: see `attach_database`.
                Kind::Database => {}
            }
        }
        let pipeline = Pipeline {
            slots,
            redact: settings.redact.clone(),
        };
        *self
            .inner
            .pipeline
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(pipeline);
        self.inner.rank.store(record::rank(settings.level), Ordering::Relaxed);
        *self
            .inner
            .settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(settings.clone());
    }

    /// Adds the database writer, if `logging.writers` has it. Needs a tokio
    /// runtime, and a `logs` table (`migrate`). Until the table is there, the
    /// writer fails, and stops after five tries.
    pub fn attach_database(&self, connections: Arc<Connections>) -> Result<()> {
        let Some(settings) = self
            .inner
            .settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return Ok(());
        };
        if !settings.uses_database() {
            return Ok(());
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(Error::internal("the database log writer needs a tokio runtime"));
        }
        let started = database::start(
            database::Target {
                connections: connections.clone(),
                connection: settings.database.connection.clone(),
                retention_days: settings.database.retention_days,
                queue: settings.database.queue,
            },
            self.inner.counters.clone(),
        );
        let added = slot(started.writer, stricter(settings.level, settings.database.level));
        let mut pipeline = self
            .inner
            .pipeline
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut slots = pipeline.slots.clone();
        slots.push(added);
        *pipeline = Arc::new(Pipeline {
            slots,
            redact: pipeline.redact.clone(),
        });
        *self
            .inner
            .database
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Attached {
            sender: started.sender,
            task: started.task,
            connections,
        });
        Ok(())
    }

    /// Writes one record to every writer that wants it.
    pub fn record(&self, record: Record) {
        // A writer that logs in its turn is dropped: nothing else ends that.
        if WRITING.with(|writing| writing.replace(true)) {
            self.inner.counters.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let pipeline = self
            .inner
            .pipeline
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let record = record.made_safe(&pipeline.redact);
        let mut delivered = false;
        for slot in &pipeline.slots {
            if slot.stopped.load(Ordering::Relaxed) || record::rank(record.level) > record::rank(slot.max) {
                continue;
            }
            match slot.writer.write(&record) {
                Ok(()) => {
                    slot.bad.store(0, Ordering::Relaxed);
                    delivered = true;
                }
                Err(error) => {
                    let message = format!("{}: {error}", slot.writer.describe());
                    if slot.bad.fetch_add(1, Ordering::Relaxed) + 1 >= GIVE_UP_AFTER {
                        slot.stopped.store(true, Ordering::Relaxed);
                        self.inner
                            .counters
                            .failed(format!("stopped after {GIVE_UP_AFTER} failures in a row, {message}"));
                    } else {
                        self.inner.counters.failed(message);
                    }
                }
            }
        }
        let counter = if delivered {
            &self.inner.counters.written
        } else {
            &self.inner.counters.dropped
        };
        counter.fetch_add(1, Ordering::Relaxed);
        WRITING.with(|writing| writing.set(false));
    }

    pub fn status(&self) -> Status {
        let pipeline = self
            .inner
            .pipeline
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let level = [Level::ERROR, Level::WARN, Level::INFO, Level::DEBUG, Level::TRACE]
            .into_iter()
            .find(|level| record::rank(*level) == self.inner.rank.load(Ordering::Relaxed))
            .unwrap_or(Level::INFO);
        Status {
            level,
            writers: pipeline
                .slots
                .iter()
                .map(|slot| {
                    let at = format!("{} (from {})", slot.writer.describe(), record::name(slot.max));
                    (at, slot.writer.working() && !slot.stopped.load(Ordering::Relaxed))
                })
                .collect(),
            failures: self
                .inner
                .counters
                .failures
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            written: self.inner.counters.written.load(Ordering::Relaxed),
            dropped: self.inner.counters.dropped.load(Ordering::Relaxed),
        }
    }

    /// Waits until what the database writer holds has been inserted (at most five
    /// seconds). Without one, there is nothing to wait for.
    pub async fn flush(&self) {
        let sender = self
            .inner
            .database
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|attached| attached.sender.clone());
        if let Some(sender) = sender {
            let (done, wait) = tokio::sync::oneshot::channel();
            if sender.send(database::Message::Flush(done)).await.is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(5), wait).await;
            }
        }
    }

    /// Flushes, and stops the database writer. For the end of the process.
    pub async fn shutdown(&self) {
        self.flush().await;
        let attached = self
            .inner
            .database
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(attached) = attached {
            drop(attached.sender);
            let _ = tokio::time::timeout(Duration::from_secs(2), attached.task).await;
        }
    }

    /// Deletes the log files and rows older than the days kept: what
    /// `retention_days` does by itself as records arrive, for when none do.
    /// Returns the files and the rows deleted.
    pub async fn prune(&self) -> Result<(usize, u64)> {
        let settings = self
            .inner
            .settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(settings) = settings else {
            return Ok((0, 0));
        };
        let mut files = 0;
        if settings.writers.contains(&Kind::File) {
            let writer = FileWriter::new(
                &settings.file.directory,
                &settings.file.prefix,
                settings.file.retention_days,
                settings.format,
            );
            files = writer.prune(jiff::Timestamp::now().as_second());
        }
        let connections = self
            .inner
            .database
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|attached| attached.connections.clone());
        let mut rows = 0;
        if let Some(connections) = connections
            && settings.database.retention_days > 0
        {
            rows = database::prune(
                &connections,
                settings.database.connection.as_deref(),
                settings.database.retention_days,
            )
            .await?;
        }
        Ok((files, rows))
    }
}

#[cfg(test)]
mod tests;
