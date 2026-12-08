use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use lynx_core::Result;
use lynx_database::{Connections, Query, Value};
use lynx_migration::Migration;
use tokio::sync::{mpsc, oneshot};

use crate::record::{Record, name, rank};
use crate::{Counters, Writer};

pub const TABLE: &str = "logs";
pub const MIGRATION_NAME: &str = "2026_12_06_000001_create_logs";

pub const MIGRATION: Migration = Migration::new(|tables| {
    tables.create(TABLE, |t| {
        t.id();
        t.big_integer("logged_at").index();
        t.big_integer("level").index();
        t.string("level_name");
        t.string("channel").index();
        t.text("message");
        t.text("context").nullable();
    });
})
.reversible(|tables| tables.drop(TABLE));

const BATCH: usize = 100;
const GIVE_UP_AFTER: u32 = 5;
const PRUNE_EVERY: Duration = Duration::from_secs(3600);

pub(crate) enum Message {
    Record(Box<Record>),
    Flush(oneshot::Sender<()>),
}

/// Hands records to a task that inserts them in batches, so that no request
/// waits for the database to be logged. A full queue drops the record, and the
/// drop is counted.
pub struct DatabaseWriter {
    sender: mpsc::Sender<Message>,
    stopped: Arc<AtomicBool>,
    counters: Arc<Counters>,
    describe: String,
}

pub(crate) struct Started {
    pub writer: DatabaseWriter,
    pub sender: mpsc::Sender<Message>,
    pub task: tokio::task::JoinHandle<()>,
}

pub(crate) struct Target {
    pub connections: Arc<Connections>,
    pub connection: Option<String>,
    pub retention_days: u32,
    pub queue: usize,
}

/// Must be called inside a tokio runtime.
pub(crate) fn start(target: Target, counters: Arc<Counters>) -> Started {
    let (sender, receiver) = mpsc::channel(target.queue.max(1));
    let stopped = Arc::new(AtomicBool::new(false));
    let describe = format!(
        "database (table {TABLE} on {})",
        target
            .connection
            .as_deref()
            .unwrap_or_else(|| target.connections.default_name())
    );
    let task = tokio::spawn(run(receiver, target, counters.clone(), stopped.clone()));
    Started {
        writer: DatabaseWriter {
            sender: sender.clone(),
            stopped,
            counters,
            describe,
        },
        sender,
        task,
    }
}

impl Writer for DatabaseWriter {
    fn describe(&self) -> String {
        self.describe.clone()
    }

    fn working(&self) -> bool {
        !self.stopped.load(Ordering::Relaxed)
    }

    fn write(&self, record: &Record) -> Result<(), String> {
        if self.stopped.load(Ordering::Relaxed) {
            return Err("the database writer has stopped".to_owned());
        }
        match self.sender.try_send(Message::Record(Box::new(record.clone()))) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err("the database writer has stopped".to_owned()),
        }
    }
}

async fn run(mut receiver: mpsc::Receiver<Message>, target: Target, counters: Arc<Counters>, stopped: Arc<AtomicBool>) {
    let mut failing = 0;
    let mut last_prune: Option<Instant> = None;
    while let Some(first) = receiver.recv().await {
        let (mut batch, mut flushes) = (Vec::new(), Vec::new());
        let mut next = Some(first);
        while let Some(message) = next.take() {
            match message {
                Message::Record(record) => batch.push(*record),
                Message::Flush(done) => flushes.push(done),
            }
            if batch.len() < BATCH {
                next = receiver.try_recv().ok();
            }
        }
        if !batch.is_empty() {
            match insert(&target, &batch).await {
                Ok(()) => failing = 0,
                Err(error) => {
                    failing += 1;
                    counters.dropped.fetch_add(batch.len() as u64, Ordering::Relaxed);
                    if failing >= GIVE_UP_AFTER {
                        counters.failed(format!("the database log writer stopped: {error}"));
                        stopped.store(true, Ordering::Relaxed);
                        receiver.close();
                        break;
                    }
                    counters.failed(format!("the database log writer could not insert: {error}"));
                }
            }
        }
        if target.retention_days > 0 && last_prune.is_none_or(|at| at.elapsed() > PRUNE_EVERY) {
            last_prune = Some(Instant::now());
            if let Err(error) = prune(&target.connections, target.connection.as_deref(), target.retention_days).await {
                counters.failed(format!("the database log writer could not prune: {error}"));
            }
        }
        for done in flushes {
            let _ = done.send(());
        }
    }
}

async fn insert(target: &Target, batch: &[Record]) -> Result<()> {
    // Not timed: a slow database would otherwise fill the log about the log.
    let mut db = target.connections.get(target.connection.as_deref())?.unwatched();
    let rows = batch
        .iter()
        .map(|record| {
            vec![
                ("logged_at", Value::Int(record.unix)),
                ("level", Value::Int(i64::from(rank(record.level)))),
                ("level_name", name(record.level).into()),
                ("channel", record.channel.as_str().into()),
                ("message", record.message.as_str().into()),
                ("context", record.context().map_or(Value::Null, Value::from)),
            ]
        })
        .collect();
    Query::table(TABLE).insert_many(&mut db, rows).await?;
    Ok(())
}

/// Deletes the records older than `days`, and returns how many.
pub async fn prune(connections: &Connections, connection: Option<&str>, days: u32) -> Result<u64> {
    let mut db = connections.get(connection)?;
    let cutoff = jiff::Timestamp::now().as_second() - i64::from(days) * 86_400;
    Query::table(TABLE)
        .filter("logged_at", "<", cutoff)
        .delete(&mut db)
        .await
}
