//! Work put off until later. `queue.store` decides where it waits, not the code
//! that pushes it: `sync` (the default) runs a job there and then, `database`
//! keeps it in the `jobs` table until `queue:work` takes it, `file` in one file
//! on this machine, and `memory` in this process.

mod job;
mod local;
mod store;

use std::any::TypeId;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lynx_core::{Cipher, Config, CorrelationId, Error, HookKey, Hooks, RequestContext, Result, Services};
use lynx_database::{Connections, Database, Executor};
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

pub use job::{Handler, Job};
pub use store::{CORRELATION_MIGRATION, CORRELATION_MIGRATION_NAME, Count, Failed, MIGRATION, MIGRATION_NAME};

use job::Run;
use local::Local;
use store::Claimed;

/// After a job was pushed.
pub const JOB_QUEUED: HookKey<JobEvent> = HookKey::new("job.queued");
/// Before a job runs.
pub const JOB_STARTED: HookKey<JobEvent> = HookKey::new("job.started");
/// After a job ran without error.
pub const JOB_FINISHED: HookKey<JobEvent> = HookKey::new("job.finished");
/// After a job returned an error, panicked or ran out of time.
pub const JOB_FAILED: HookKey<JobEvent> = HookKey::new("job.failed");

// The longest wait before a job is tried again, and the first.
const LONGEST_BACKOFF: Duration = Duration::from_secs(600);
const FIRST_BACKOFF: u64 = 5;
// How much longer than `queue.timeout` a claim lasts, so that a job is stopped
// well before another worker may take it.
const GRACE: Duration = Duration::from_secs(30);

tokio::task_local! {
    // The correlation of the job running here, for the jobs it queues: a job's
    // handler is given its data and no context.
    static RUNNING: CorrelationId;
}

/// The correlation a job queued now carries: the context's (a request's), else
/// that of the job that is queuing it. `None` for work nothing traced, such as
/// a command.
fn correlation(ctx: &RequestContext) -> Option<CorrelationId> {
    ctx.get::<CorrelationId>()
        .map(|id| (*id).clone())
        .or_else(|| RUNNING.try_with(Clone::clone).ok())
}

// `work`, with `correlation` as the one jobs it queues carry.
async fn carrying<T>(correlation: Option<CorrelationId>, work: impl Future<Output = T>) -> T {
    match correlation {
        Some(correlation) => RUNNING.scope(correlation, work).await,
        None => work.await,
    }
}

/// What a hook is told. It does not carry the job's data.
#[derive(Debug, Clone)]
pub struct JobEvent {
    pub name: String,
    pub queue: String,
    /// The row in `jobs`, or the job's number in the file or memory. None under `sync`.
    pub id: Option<i64>,
    /// 0 when queued, then 1 for the first run.
    pub attempt: u32,
    /// For [`JOB_FAILED`].
    pub error: Option<String>,
    /// For [`JOB_FAILED`]: whether it will be tried again.
    pub retrying: bool,
}

/// What became of the job a worker took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Retrying,
    /// Out of attempts: in the failed list.
    GaveUp,
}

/// How long [`Queue::work`] goes on, besides until told to stop.
#[derive(Debug, Clone)]
pub struct WorkOptions {
    pub queue: String,
    /// 0 is no limit.
    pub max_jobs: u64,
    /// Checked between jobs. Zero is no limit.
    pub max_time: Duration,
    /// How long to wait before looking again at an empty queue.
    pub sleep: Duration,
    pub until_empty: bool,
    /// Resident memory, in bytes, past which the worker stops between jobs, for
    /// its supervisor to start it again. 0 is no limit.
    pub max_memory: u64,
    /// What reads the worker's resident memory. [`resident_memory`] unless a
    /// test says otherwise.
    pub memory: fn() -> Option<u64>,
}

impl Default for WorkOptions {
    fn default() -> Self {
        Self {
            queue: "default".to_owned(),
            max_jobs: 0,
            max_time: Duration::ZERO,
            sleep: Duration::from_secs(1),
            until_empty: false,
            max_memory: 0,
            memory: resident_memory,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Worked {
    pub done: u64,
    pub retrying: u64,
    pub gave_up: u64,
    /// It stopped because it used more memory than `max_memory`.
    pub over_memory: bool,
}

/// This process's resident memory in bytes, where the system says: `VmRSS` in
/// `/proc/self/status` on Linux. `None` elsewhere.
pub fn resident_memory() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let kilobytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kilobytes.saturating_mul(1024))
}

/// What `config/queue.toml` says.
#[derive(Debug, Clone)]
pub struct QueueSettings {
    store: Where,
    connection: Option<String>,
    tries: u32,
    timeout: Duration,
}

/// Where jobs wait.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Where {
    Sync,
    Database,
    Memory,
    File(PathBuf),
}

// A relative path is below the storage folder, as the log's is.
fn file_in(path: &str, folder: Option<&Path>) -> Result<PathBuf> {
    let path = Path::new(path);
    if path.is_absolute() {
        return Ok(path.join("jobs.json"));
    }
    let folder =
        folder.ok_or_else(|| Error::boot("queue.file.path is relative, and this application has no storage folder"))?;
    if path.components().any(|part| !matches!(part, Component::Normal(_))) {
        return Err(Error::boot(
            "queue.file.path is relative, so it cannot hold . or ..: write a path from the storage folder, or an absolute one",
        ));
    }
    Ok(folder.join(path).join("jobs.json"))
}

impl QueueSettings {
    /// `folder` is what a relative `queue.file.path` is below (`storage/`).
    pub fn from_config(config: &Config, folder: Option<&Path>) -> Result<Self> {
        let store = match config.str("queue.store").unwrap_or("sync") {
            "sync" => Where::Sync,
            "database" => Where::Database,
            "memory" => Where::Memory,
            "file" => Where::File(file_in(config.str("queue.file.path").unwrap_or("queue"), folder)?),
            other => {
                return Err(Error::boot(format!(
                    "queue.store is \"{other}\": it can be sync, database, memory or file"
                )));
            }
        };
        Ok(Self {
            store,
            connection: config
                .str("queue.connection")
                .filter(|c| !c.is_empty())
                .map(str::to_owned),
            tries: u32::try_from(config.u64("queue.tries", 3).clamp(1, 1000)).unwrap_or(3),
            timeout: Duration::from_secs(config.u64("queue.timeout", 60).clamp(1, 86_400)),
        })
    }
}

struct Registered {
    kind: TypeId,
    tries: Option<u32>,
    module: &'static str,
    run: Run,
}

/// The queue an application is handed.
pub struct Queue {
    settings: QueueSettings,
    connections: Arc<Connections>,
    hooks: Arc<Hooks>,
    // Without an application key the data is stored as it is.
    cipher: Option<Arc<dyn Cipher>>,
    // Where `memory` and `file` keep their jobs.
    local: Option<Local>,
    handlers: OnceLock<HashMap<&'static str, Registered>>,
}

// Data sealed for one job opens as no other.
fn purpose(name: &str) -> String {
    format!("queue:{name}")
}

fn backoff(attempt: u32) -> Duration {
    let seconds = FIRST_BACKOFF.saturating_mul(1 << attempt.saturating_sub(1).min(20));
    Duration::from_secs(seconds).min(LONGEST_BACKOFF)
}

// Between half the backoff and all of it, so that jobs which failed together,
// when a service they call went down, do not all come back at the same moment.
fn jittered(attempt: u32, random: u64) -> Duration {
    let wait = backoff(attempt).as_millis() as u64;
    let half = wait / 2;
    Duration::from_millis(half + random % (wait - half + 1))
}

fn random() -> u64 {
    let mut bytes = [0; 8];
    // Without randomness the wait is the whole backoff, as before.
    match getrandom::fill(&mut bytes) {
        Ok(()) => u64::from_le_bytes(bytes),
        Err(_) => u64::MAX,
    }
}

// How a worker ends a job it took.
enum End<'a> {
    Done,
    Again(Duration, &'a str),
    GiveUp(&'a str),
}

fn event(name: &str, queue: &str, id: Option<i64>, attempt: u32) -> JobEvent {
    JobEvent {
        name: name.to_owned(),
        queue: queue.to_owned(),
        id,
        attempt,
        error: None,
        retrying: false,
    }
}

impl Queue {
    pub fn new(
        settings: QueueSettings,
        connections: Arc<Connections>,
        hooks: Arc<Hooks>,
        cipher: Option<Arc<dyn Cipher>>,
    ) -> Self {
        let local = match &settings.store {
            Where::Memory => Some(Local::memory()),
            Where::File(path) => Some(Local::file(path.clone())),
            Where::Sync | Where::Database => None,
        };
        Self {
            settings,
            connections,
            hooks,
            cipher,
            local,
            handlers: OnceLock::new(),
        }
    }

    /// For the engine, once: handlers may use the queue, so it exists first.
    pub fn register(&self, handlers: Vec<Handler>, services: &Services) -> Result<()> {
        let mut registered: HashMap<&'static str, Registered> = HashMap::new();
        for handler in handlers {
            let (name, module) = (handler.name, handler.module);
            if name.is_empty() || handler.queue.is_empty() {
                return Err(Error::boot(format!("module {module} has a job with an empty name")));
            }
            if let Some(other) = registered.get(name) {
                return Err(Error::boot(format!(
                    "both {} and {module} declare the job \"{name}\"",
                    other.module
                )));
            }
            let run =
                (handler.bind)(services).map_err(|e| Error::boot(format!("job {name} (module {module}): {e}")))?;
            let (kind, tries) = (handler.kind, handler.tries);
            registered.insert(
                name,
                Registered {
                    kind,
                    tries,
                    module,
                    run,
                },
            );
        }
        self.handlers
            .set(registered)
            .map_err(|_| Error::boot("jobs were registered twice"))
    }

    /// Whether a pushed job waits for a worker. False under `sync`.
    pub fn deferred(&self) -> bool {
        self.settings.store != Where::Sync
    }

    /// Whether [`Queue::push_in`] works: only the `database` store has a
    /// transaction for a job to be a part of.
    pub fn transactional(&self) -> bool {
        self.settings.store == Where::Database
    }

    /// Whether the jobs are in this process alone, so that no other process,
    /// `queue:work` included, could ever see one.
    pub fn in_this_process(&self) -> bool {
        self.settings.store == Where::Memory
    }

    pub fn describe(&self) -> String {
        match &self.settings.store {
            Where::Sync => "sync (jobs run immediately, where they are pushed)".to_owned(),
            Where::Database => "database (jobs wait for queue:work)".to_owned(),
            Where::Memory => "memory (jobs wait in this process, and no other can work them)".to_owned(),
            Where::File(path) => format!("file {} (jobs wait for queue:work, on this machine)", path.display()),
        }
    }

    /// Whether [`Queue::push`] would take this job.
    pub fn accepts<J: Job>(&self, job: &J) -> Result<()> {
        self.accepted(job).map(drop)
    }

    fn accepted<J: Job>(&self, job: &J) -> Result<&Registered> {
        let registered = self.handlers.get().and_then(|handlers| handlers.get(J::NAME));
        let Some(registered) = registered.filter(|r| r.kind == TypeId::of::<J>()) else {
            return Err(Error::internal(format!(
                "no module declares the job \"{}\" with this type",
                J::NAME
            )));
        };
        job.check()?;
        Ok(registered)
    }

    /// The connection the jobs table is on.
    pub fn database(&self) -> Result<Database> {
        self.connections.get(self.settings.connection.as_deref())
    }

    /// Queues a job to run as soon as it can. Under `sync` it runs now, and its
    /// error is the caller's.
    pub async fn push<J: Job>(&self, ctx: &RequestContext, job: &J) -> Result<()> {
        self.later(ctx, Duration::ZERO, job).await
    }

    /// [`Queue::push`], not before `delay` has passed. `sync` cannot wait, and
    /// runs it now.
    pub async fn later<J: Job>(&self, ctx: &RequestContext, delay: Duration, job: &J) -> Result<()> {
        // Refused here, where the mistake is, and not by a worker later on.
        let registered = self.accepted(job)?;
        let data = serde_json::to_string(job)
            .map_err(|_| Error::internal(format!("the job \"{}\" cannot be written", J::NAME)))?;
        if !self.deferred() {
            return self.run_here(ctx, J::NAME, J::QUEUE, registered, data).await;
        }
        let data = match &self.cipher {
            Some(cipher) => cipher.seal(&data, &purpose(J::NAME))?,
            None => data,
        };
        let correlation = correlation(ctx);
        let correlation = correlation.as_ref().map(CorrelationId::as_str);
        let id = match &self.local {
            None => store::insert(&mut self.database()?, J::QUEUE, J::NAME, data, delay, correlation).await?,
            Some(local) => {
                let correlation = correlation.map(str::to_owned);
                local
                    .change(move |jobs| jobs.insert(J::QUEUE.to_owned(), J::NAME.to_owned(), data, delay, correlation))
                    .await?
            }
        };
        self.announce(JOB_QUEUED, ctx, &event(J::NAME, J::QUEUE, Some(id), 0))
            .await;
        Ok(())
    }

    /// [`Queue::push`] inside a transaction of the caller's: the job is a row of
    /// that transaction, so it is queued if the transaction commits and never
    /// existed if it rolls back. No job leaves for a mail that was not sent
    /// because the order was not saved, and no order is saved without its mail.
    ///
    /// The transaction must be on the queue's connection (`queue.connection`, else
    /// the default one). Nothing can wait for a commit under `sync`, so this
    /// refuses there. `job.queued` is not announced: the job is not queued yet.
    pub async fn push_in<J: Job>(&self, ctx: &RequestContext, on: &mut dyn Executor, job: &J) -> Result<()> {
        self.later_in(ctx, on, Duration::ZERO, job).await
    }

    /// [`Queue::push_in`], not before `delay` has passed after it commits.
    pub async fn later_in<J: Job>(
        &self,
        ctx: &RequestContext,
        on: &mut dyn Executor,
        delay: Duration,
        job: &J,
    ) -> Result<()> {
        self.accepted(job)?;
        if !self.transactional() {
            return Err(Error::internal(
                "a job pushed inside a transaction needs queue.store = \"database\": the other stores have no transaction for it to be a part of",
            ));
        }
        let data = serde_json::to_string(job)
            .map_err(|_| Error::internal(format!("the job \"{}\" cannot be written", J::NAME)))?;
        let data = match &self.cipher {
            Some(cipher) => cipher.seal(&data, &purpose(J::NAME))?,
            None => data,
        };
        let correlation = correlation(ctx);
        let correlation = correlation.as_ref().map(CorrelationId::as_str);
        store::insert(on, J::QUEUE, J::NAME, data, delay, correlation)
            .await
            .map(drop)
    }

    // What is read back is what a worker would be given.
    async fn run_here(
        &self,
        ctx: &RequestContext,
        name: &str,
        queue: &str,
        registered: &Registered,
        data: String,
    ) -> Result<()> {
        let mut told = event(name, queue, None, 0);
        self.announce(JOB_QUEUED, ctx, &told).await;
        told.attempt = 1;
        self.announce(JOB_STARTED, ctx, &told).await;
        let outcome = carrying(correlation(ctx), (registered.run)(data)).await;
        match &outcome {
            Ok(()) => self.announce(JOB_FINISHED, ctx, &told).await,
            Err(error) => {
                told.error = Some(error.to_string());
                self.announce(JOB_FAILED, ctx, &told).await;
            }
        }
        outcome
    }

    // A listener that fails changes nothing about what became of the job.
    async fn announce(&self, key: HookKey<JobEvent>, ctx: &RequestContext, told: &JobEvent) {
        if let Err(error) = self.hooks.fire(key, ctx, told).await {
            tracing::error!(%error, hook = key.name(), job = %told.name, "a job listener failed");
        }
    }

    /// Takes the next due job of a queue and runs it. `None` if there is none.
    pub async fn run_next(&self, queue: &str) -> Result<Option<Outcome>> {
        let hold = self.settings.timeout + GRACE;
        let claimed = match &self.local {
            None => store::claim(&mut self.database()?, queue, hold).await?,
            Some(local) => {
                let (queue, token) = (queue.to_owned(), store::reservation()?);
                local.change(move |jobs| jobs.claim(&queue, hold, token)).await?
            }
        };
        let Some(job) = claimed else {
            return Ok(None);
        };
        // A job queued by nothing traced starts a chain of its own.
        let correlation = job
            .correlation_id
            .as_deref()
            .and_then(CorrelationId::parse)
            .unwrap_or_default();
        let span = tracing::info_span!("job", job = %job.name, job_id = job.id, correlation_id = %correlation);
        self.run_claimed(queue, job, correlation)
            .instrument(span)
            .await
            .map(Some)
    }

    // The job's own number of tries, else the queue's.
    fn tries_of(&self, name: &str) -> u32 {
        self.handlers
            .get()
            .and_then(|handlers| handlers.get(name))
            .and_then(|registered| registered.tries)
            .unwrap_or(self.settings.tries)
    }

    async fn run_claimed(&self, queue: &str, job: Claimed, correlation: CorrelationId) -> Result<Outcome> {
        let ctx = RequestContext::new();
        ctx.insert(correlation.clone());
        let started = u32::try_from(job.attempts).unwrap_or(u32::MAX);
        let tries = self.tries_of(&job.name);
        let mut told = event(&job.name, queue, Some(job.id), started.saturating_add(1));

        // Every attempt was started and none ended: running it again could take
        // down this worker too.
        let result = if started >= tries {
            Err(format!("it was started {started} times and never finished"))
        } else {
            self.announce(JOB_STARTED, &ctx, &told).await;
            self.run_stored(&job, correlation).await
        };

        let outcome = match result {
            Ok(()) => {
                self.end(&job, End::Done).await?;
                self.announce(JOB_FINISHED, &ctx, &told).await;
                tracing::info!("job done");
                Outcome::Done
            }
            Err(error) => {
                told.retrying = told.attempt < tries;
                let outcome = if told.retrying {
                    self.end(&job, End::Again(jittered(told.attempt, random()), &error))
                        .await?;
                    tracing::warn!(%error, "job failed, will be tried again");
                    Outcome::Retrying
                } else {
                    self.end(&job, End::GiveUp(&error)).await?;
                    tracing::error!(%error, "job given up on");
                    Outcome::GaveUp
                };
                told.error = Some(error);
                self.announce(JOB_FAILED, &ctx, &told).await;
                outcome
            }
        };
        Ok(outcome)
    }

    // What a worker does with a job it took, wherever the jobs are.
    async fn end(&self, job: &Claimed, end: End<'_>) -> Result<()> {
        let Some(local) = &self.local else {
            let mut database = self.database()?;
            return match end {
                End::Done => store::delete(&mut database, job).await,
                End::Again(delay, error) => store::release(&mut database, job, delay, error).await,
                End::GiveUp(error) => store::fail(&mut database, job, error).await,
            };
        };
        let held = Claimed {
            id: job.id,
            name: String::new(),
            payload: String::new(),
            attempts: job.attempts,
            correlation_id: None,
            reservation: job.reservation.clone(),
        };
        match end {
            End::Done => local.change(move |jobs| jobs.delete(&held)).await,
            End::Again(delay, error) => {
                let error = error.to_owned();
                local.change(move |jobs| jobs.release(&held, delay, &error)).await
            }
            End::GiveUp(error) => {
                let error = error.to_owned();
                local.change(move |jobs| jobs.fail(&held, &error)).await
            }
        }
    }

    // As a task of its own, so that a panic ends the job and not the worker, and
    // so that it can be stopped when its time is up.
    async fn run_stored(&self, job: &Claimed, correlation: CorrelationId) -> Result<(), String> {
        let handlers = self.handlers.get();
        let Some(registered) = handlers.and_then(|handlers| handlers.get(job.name.as_str())) else {
            return Err("no module declares this job".to_owned());
        };
        let data = match &self.cipher {
            Some(cipher) => cipher
                .open(&job.payload, &purpose(&job.name))
                .ok_or("its data was not written with this application's key")?,
            None => job.payload.clone(),
        };
        let run = registered.run.clone();
        // The task logs where the worker does, in the job's span, and the jobs it
        // queues carry its correlation.
        let work = RUNNING.scope(correlation, async move { run(data).await });
        let mut task = tokio::spawn(work.in_current_span().with_current_subscriber());
        match tokio::time::timeout(self.settings.timeout, &mut task).await {
            Ok(Ok(outcome)) => outcome.map_err(|e| e.to_string()),
            Ok(Err(_)) => Err("it panicked".to_owned()),
            Err(_) => {
                task.abort();
                let _ = task.await;
                Err(format!("it took longer than {}s", self.settings.timeout.as_secs()))
            }
        }
    }

    /// Runs jobs one at a time until `stop` resolves, or `options` say enough.
    /// A job that is running when `stop` resolves is finished first.
    pub async fn work(&self, options: &WorkOptions, stop: impl Future<Output = ()>) -> Result<Worked> {
        if !self.deferred() {
            return Err(Error::internal(
                "queue.store is sync: jobs run where they are pushed, and none wait for a worker",
            ));
        }
        if options.max_memory > 0 && (options.memory)().is_none() {
            return Err(Error::internal(
                "a memory limit needs the process's memory, which only Linux reports here",
            ));
        }
        let mut stop = std::pin::pin!(stop);
        let began = tokio::time::Instant::now();
        let mut worked = Worked::default();
        loop {
            let ran = worked.done + worked.retrying + worked.gave_up;
            let enough = (options.max_jobs > 0 && ran >= options.max_jobs)
                || (!options.max_time.is_zero() && began.elapsed() >= options.max_time);
            if enough {
                break;
            }
            if options.max_memory > 0 && (options.memory)().is_some_and(|used| used >= options.max_memory) {
                worked.over_memory = true;
                break;
            }
            tokio::select! {
                biased;
                () = &mut stop => break,
                () = std::future::ready(()) => {}
            }
            match self.run_next(&options.queue).await? {
                Some(Outcome::Done) => worked.done += 1,
                Some(Outcome::Retrying) => worked.retrying += 1,
                Some(Outcome::GaveUp) => worked.gave_up += 1,
                None if options.until_empty => break,
                None => tokio::select! {
                    () = &mut stop => break,
                    () = tokio::time::sleep(options.sleep) => {}
                },
            }
        }
        Ok(worked)
    }

    /// How many jobs each queue holds. A queue with none is not listed.
    pub async fn counts(&self) -> Result<Vec<Count>> {
        match &self.local {
            None => store::counts(&mut self.database()?).await,
            Some(local) => local.look(|jobs| jobs.counts()).await,
        }
    }

    /// The latest jobs given up on, newest first.
    pub async fn failed(&self, limit: u64) -> Result<Vec<Failed>> {
        match &self.local {
            None => store::failed(&mut self.database()?, limit).await,
            Some(local) => local.look(move |jobs| jobs.failed(limit)).await,
        }
    }

    /// Queues a failed job again with its attempts reset, or with `None` every
    /// one. Returns how many.
    pub async fn retry(&self, id: Option<i64>) -> Result<u64> {
        match &self.local {
            None => store::retry(&mut self.database()?, id).await,
            Some(local) => local.change(move |jobs| jobs.retry(id)).await,
        }
    }

    /// Deletes a failed job.
    pub async fn forget(&self, id: i64) -> Result<bool> {
        match &self.local {
            None => store::forget(&mut self.database()?, id).await,
            Some(local) => local.change(move |jobs| jobs.forget(id)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_doubles_up_to_ten_minutes() {
        let seconds: Vec<u64> = [1, 2, 3, 8, 9, u32::MAX]
            .map(|attempt| backoff(attempt).as_secs())
            .into();

        assert_eq!(seconds, [5, 10, 20, 600, 600, 600]);
    }

    #[test]
    fn the_wait_is_between_half_the_backoff_and_all_of_it() {
        assert_eq!(jittered(1, 0), Duration::from_millis(2500));
        assert_eq!(jittered(1, 2500), Duration::from_secs(5));
        assert_eq!(jittered(1, 2501), Duration::from_millis(2500));
        for _ in 0..200 {
            let wait = jittered(3, random());
            assert!(
                wait >= Duration::from_secs(10) && wait <= Duration::from_secs(20),
                "{wait:?}"
            );
        }
    }

    #[test]
    fn resident_memory_is_read_where_the_system_says() {
        let read = resident_memory();
        if cfg!(target_os = "linux") {
            assert!(read.is_some_and(|bytes| bytes > 0));
        } else {
            assert!(read.is_none());
        }
    }
}
