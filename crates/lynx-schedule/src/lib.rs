//! Work that runs at set times. Modules declare it, and one cron line (or timer)
//! calls `schedule:run` every minute, which runs what is due and exits.
//!
//! Nothing remembers when a task last should have run: a minute during which
//! nothing called is simply missed.

mod cron;
mod file;
mod store;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use lynx_core::{
    Binder, Bound, BoxFuture, Config, Error, HookKey, Hooks, Inject, RequestContext, Result, Services, SharedFile,
    binder,
};
use lynx_database::{Connections, Database};
use lynx_queue::{Job, Queue};

pub use store::{MIGRATION, MIGRATION_NAME};

use cron::Cron;
use store::{Claim, Want};

/// Whether `expression` is a cron expression the scheduler reads, with the
/// reason when it is not. For anything else that is written in the same
/// grammar, such as a crontab line, so that it means the same thing there.
pub fn check_cron(expression: &str) -> std::result::Result<(), String> {
    Cron::parse(expression).map(drop)
}

/// Before a task runs.
pub const SCHEDULE_STARTED: HookKey<ScheduleRun> = HookKey::new("schedule.started");
/// After each task that was due, whatever became of it.
pub const SCHEDULE_FINISHED: HookKey<ScheduleRun> = HookKey::new("schedule.finished");
/// After a task failed, before [`SCHEDULE_FINISHED`].
pub const SCHEDULE_FAILED: HookKey<ScheduleRun> = HookKey::new("schedule.failed");

// How long a lock is believed if the schedule does not say.
const LOCK: Duration = Duration::from_secs(3600);
const DAILY: &str = "0 0 * * *";
// What would run the scheduler inside itself, or never return.
const NEVER_SCHEDULED: [&str; 2] = ["schedule:run", "serve"];

// What is kept of a task's output: its end, where a failure is explained.
const KEPT_OUTPUT: usize = 64 * 1024;

/// What a scheduled command did: its exit code and what it printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandRan {
    pub code: i32,
    pub output: String,
}

impl CommandRan {
    pub fn code(code: i32) -> Self {
        Self {
            code,
            output: String::new(),
        }
    }
}

/// Runs a console command. `lynx::run` gives one that runs it as a process of
/// its own, so that what it prints is the task's and not the runner's.
pub type CommandRunner = Arc<dyn Fn(Vec<String>) -> BoxFuture<'static, CommandRan> + Send + Sync>;

// The last `KEPT_OUTPUT` bytes, cut where a character begins.
fn tail(text: String) -> String {
    if text.len() <= KEPT_OUTPUT {
        return text;
    }
    let mut from = text.len() - KEPT_OUTPUT;
    while !text.is_char_boundary(from) {
        from += 1;
    }
    format!("[...]{}", &text[from..])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleOutcome {
    Ran,
    /// A job that now waits for a worker.
    Queued,
    /// Still running from before, or taken by another runner.
    Skipped,
    Failed,
}

impl ScheduleOutcome {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ran => "ran",
            Self::Queued => "queued",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

/// What a hook is told, and what running a task returns.
#[derive(Debug, Clone)]
pub struct ScheduleRun {
    pub id: String,
    pub module: &'static str,
    /// None for [`SCHEDULE_STARTED`].
    pub outcome: Option<ScheduleOutcome>,
    /// Why it failed or was skipped.
    pub message: String,
    /// What a command task printed, its end if it was long. Empty for other tasks.
    pub output: String,
    pub took: Duration,
}

/// A declared task, for listing.
#[derive(Debug, Clone)]
pub struct Task {
    pub id: String,
    pub module: &'static str,
    pub description: String,
    pub expression: String,
    pub timezone: String,
    /// What it runs, in words.
    pub runs: String,
    /// For a command task: the command and its arguments.
    pub command: Option<Vec<String>>,
    pub overlaps: bool,
    /// It runs only when a condition says so.
    pub conditional: bool,
}

enum Target {
    Command(Vec<String>),
    Job(&'static str, Binder<RequestContext, Result<()>>),
    Call(Binder<RequestContext, Result<()>>),
}

/// One task as a module declares it. Without a time it runs daily at midnight.
pub struct Schedule {
    module: &'static str,
    id: String,
    description: String,
    expression: String,
    // Said at boot: a method of this builder has nowhere to return it.
    mistake: Option<String>,
    timezone: Option<String>,
    lock: Option<Duration>,
    target: Target,
    condition: Option<Binder<RequestContext, Result<bool>>>,
}

impl Schedule {
    /// Runs the task only when this returns `Ok(true)`; `Ok(false)` skips it,
    /// and an error is a failure. It takes the context, then any services as
    /// `Arc<Service>`, and is asked each time the task is due, before its lock.
    /// For conditions that belong to the application, such as "only on the
    /// primary machine".
    pub fn when<Args>(&mut self, condition: impl Inject<RequestContext, Result<bool>, Args>) -> &mut Self {
        self.condition = Some(binder(condition));
        self
    }

    /// Names the task. Needed when one command or job is scheduled twice.
    pub fn id(&mut self, id: &str) -> &mut Self {
        self.id = id.to_owned();
        self
    }

    pub fn describe(&mut self, text: &str) -> &mut Self {
        self.description = text.to_owned();
        self
    }

    /// `minute hour day-of-month month day-of-week`, or `@hourly` and such.
    pub fn cron(&mut self, expression: &str) -> &mut Self {
        self.expression = expression.to_owned();
        self
    }

    pub fn every_minute(&mut self) -> &mut Self {
        self.cron("* * * * *")
    }

    /// `minutes` must divide the hour: 2, 3, 4, 5, 6, 10, 12, 15, 20 or 30.
    pub fn every_minutes(&mut self, minutes: u32) -> &mut Self {
        if minutes == 0 || minutes >= 60 || 60 % minutes != 0 {
            self.mistake = Some(format!("every {minutes} minutes does not fit an hour evenly"));
        }
        self.cron(&format!("*/{minutes} * * * *"))
    }

    pub fn hourly(&mut self) -> &mut Self {
        self.hourly_at(0)
    }

    pub fn hourly_at(&mut self, minute: u32) -> &mut Self {
        self.cron(&format!("{minute} * * * *"))
    }

    pub fn daily(&mut self) -> &mut Self {
        self.cron(DAILY)
    }

    /// `time` is `HH:MM`.
    pub fn daily_at(&mut self, time: &str) -> &mut Self {
        self.at(time, "* * *")
    }

    /// `day` is 0 for Sunday, as in cron.
    pub fn weekly_on(&mut self, day: u32, time: &str) -> &mut Self {
        self.at(time, &format!("* * {day}"))
    }

    pub fn monthly_on(&mut self, day: u32, time: &str) -> &mut Self {
        self.at(time, &format!("{day} * *"))
    }

    fn at(&mut self, time: &str, date: &str) -> &mut Self {
        let parsed = time
            .split_once(':')
            .and_then(|(h, m)| Some((h.parse::<u8>().ok()?, m.parse::<u8>().ok()?)));
        match parsed {
            Some((hour, minute)) => self.cron(&format!("{minute} {hour} {date}")),
            None => {
                self.mistake = Some(format!("\"{time}\" is not a time such as 02:30"));
                self
            }
        }
    }

    /// Reads the clock of this zone, such as `Asia/Dhaka`, instead of
    /// `scheduler.timezone`.
    pub fn timezone(&mut self, name: &str) -> &mut Self {
        self.timezone = Some(name.to_owned());
        self
    }

    /// How long the task stays locked if whoever runs it dies. An hour unless
    /// said; make it more than the longest run.
    pub fn lock_for(&mut self, longest: Duration) -> &mut Self {
        self.lock = Some(longest.max(Duration::from_secs(1)));
        self
    }

    /// Lets a run start while an earlier one is still going.
    pub fn allow_overlapping(&mut self) -> &mut Self {
        self.lock = None;
        self
    }
}

/// What a module's `schedules` declaration receives.
pub struct ScheduleCollector<'a> {
    module: &'static str,
    schedules: &'a mut Vec<Schedule>,
}

impl<'a> ScheduleCollector<'a> {
    pub fn new(module: &'static str, schedules: &'a mut Vec<Schedule>) -> Self {
        Self { module, schedules }
    }

    fn add(&mut self, id: &str, target: Target) -> &mut Schedule {
        self.schedules.push(Schedule {
            module: self.module,
            id: id.to_owned(),
            description: String::new(),
            expression: DAILY.to_owned(),
            mistake: None,
            timezone: None,
            lock: Some(LOCK),
            target,
            condition: None,
        });
        self.schedules.last_mut().expect("just pushed")
    }

    /// A console command, run in the scheduler's own process.
    pub fn command(&mut self, name: &str, arguments: &[&str]) -> &mut Schedule {
        let line = std::iter::once(&name).chain(arguments);
        let line = line.map(|word| (*word).to_owned()).collect();
        self.add(name, Target::Command(line))
    }

    /// Pushes this job onto its queue each time.
    pub fn job<J: Job + Sync>(&mut self, job: J) -> &mut Schedule {
        let job = Arc::new(job);
        let bind: Binder<RequestContext, Result<()>> = Box::new(move |services| {
            let queue = services.get::<Queue>()?;
            queue.accepts(&*job)?;
            let job = job.clone();
            let push: Bound<RequestContext, Result<()>> = Arc::new(move |ctx: RequestContext| {
                let (queue, job) = (queue.clone(), job.clone());
                Box::pin(async move { queue.push(&ctx, &*job).await })
            });
            Ok(push)
        });
        self.add(J::NAME, Target::Job(J::NAME, bind))
    }

    /// A function that takes the context, then any services as `Arc<Service>`.
    pub fn call<Args>(&mut self, id: &str, run: impl Inject<RequestContext, Result<()>, Args>) -> &mut Schedule {
        self.add(id, Target::Call(binder(run)))
    }
}

/// What `config/scheduler.toml` says.
pub struct ScheduleSettings {
    timezone: String,
    connection: Option<String>,
    // Where the locks are kept, if in a file and not in the database.
    file: Option<PathBuf>,
}

impl ScheduleSettings {
    /// `folder` is what a relative `scheduler.file.path` is below (`storage/`).
    pub fn from_config(config: &Config, folder: Option<&Path>) -> Result<Self> {
        let text = |key: &str| config.str(key).filter(|v| !v.is_empty());
        let timezone = text("scheduler.timezone")
            .or_else(|| text("app.timezone"))
            .unwrap_or("UTC");
        zone(timezone).map_err(|e| Error::boot(format!("scheduler.timezone: {e}")))?;
        let file = match text("scheduler.store").unwrap_or("database") {
            "database" => None,
            "file" => Some(lock_file(text("scheduler.file.path").unwrap_or("scheduler"), folder)?),
            other => {
                return Err(Error::boot(format!(
                    "scheduler.store is \"{other}\": it can be database or file"
                )));
            }
        };
        Ok(Self {
            timezone: timezone.to_owned(),
            connection: text("scheduler.connection").map(str::to_owned),
            file,
        })
    }
}

// A relative path is below the storage folder, as the log's is.
fn lock_file(path: &str, folder: Option<&Path>) -> Result<PathBuf> {
    let path = Path::new(path);
    if path.is_absolute() {
        return Ok(path.join("locks.json"));
    }
    let folder = folder
        .ok_or_else(|| Error::boot("scheduler.file.path is relative, and this application has no storage folder"))?;
    if path.components().any(|part| !matches!(part, Component::Normal(_))) {
        return Err(Error::boot(
            "scheduler.file.path is relative, so it cannot hold . or ..: write a path from the storage folder, or an absolute one",
        ));
    }
    Ok(folder.join(path).join("locks.json"))
}

fn zone(name: &str) -> Result<TimeZone, String> {
    TimeZone::get(name).map_err(|_| format!("\"{name}\" is not a time zone"))
}

enum Action {
    Command(Vec<String>),
    Run(Bound<RequestContext, Result<()>>),
}

struct Entry {
    task: Task,
    cron: Cron,
    zone: TimeZone,
    lock: Option<Duration>,
    job: bool,
    action: Action,
    condition: Option<Bound<RequestContext, Result<bool>>>,
}

fn valid_id(id: &str) -> bool {
    id.len() <= 190
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || ":._-".contains(c))
}

fn entry(schedule: Schedule, settings: &ScheduleSettings, services: &Services) -> Result<Entry, String> {
    if !valid_id(&schedule.id) {
        return Err("its id may hold lower-case letters, digits and : . _ -".to_owned());
    }
    if let Some(mistake) = schedule.mistake {
        return Err(mistake);
    }
    let condition = match schedule.condition {
        Some(bind) => Some(bind(services).map_err(|e| format!("its condition: {e}"))?),
        None => None,
    };
    let cron = Cron::parse(&schedule.expression).map_err(|e| format!("\"{}\": {e}", schedule.expression))?;
    let timezone = schedule.timezone.unwrap_or_else(|| settings.timezone.clone());
    let zone = zone(&timezone)?;
    let mut command = None;
    let mut job = false;
    let (runs, action) = match schedule.target {
        Target::Command(line) => {
            if NEVER_SCHEDULED.contains(&line[0].as_str()) {
                return Err(format!("{} cannot be scheduled", line[0]));
            }
            command = Some(line.clone());
            (line.join(" "), Action::Command(line))
        }
        Target::Job(name, bind) => {
            job = true;
            let run = bind(services).map_err(|e| e.to_string())?;
            (format!("job {name}"), Action::Run(run))
        }
        Target::Call(bind) => {
            let run = bind(services).map_err(|e| e.to_string())?;
            ("a function".to_owned(), Action::Run(run))
        }
    };
    Ok(Entry {
        task: Task {
            id: schedule.id,
            module: schedule.module,
            description: schedule.description,
            expression: schedule.expression,
            timezone,
            runs,
            command,
            overlaps: schedule.lock.is_none(),
            conditional: condition.is_some(),
        },
        cron,
        zone,
        lock: schedule.lock,
        job,
        action,
        condition,
    })
}

fn timestamp(at: SystemTime) -> Result<Timestamp> {
    Timestamp::try_from(at).map_err(Error::internal)
}

/// Every module's tasks, and what runs them.
pub struct Scheduler {
    settings: ScheduleSettings,
    connections: Arc<Connections>,
    queue: Arc<Queue>,
    hooks: Arc<Hooks>,
    // Where the locks are, if in a file and not in the database.
    locks: Option<SharedFile>,
    entries: OnceLock<Vec<Entry>>,
}

impl Scheduler {
    pub fn new(
        settings: ScheduleSettings,
        connections: Arc<Connections>,
        queue: Arc<Queue>,
        hooks: Arc<Hooks>,
    ) -> Self {
        Self {
            locks: settings.file.clone().map(SharedFile::new),
            settings,
            connections,
            queue,
            hooks,
            entries: OnceLock::new(),
        }
    }

    /// For the engine, once, after the queue has its jobs. A mistake in any
    /// declaration stops the boot: a task runs when nobody is looking.
    pub fn register(&self, schedules: Vec<Schedule>, services: &Services) -> Result<()> {
        let mut entries = Vec::new();
        let mut declared: HashMap<String, &'static str> = HashMap::new();
        for schedule in schedules {
            let (id, module) = (schedule.id.clone(), schedule.module);
            let entry = entry(schedule, &self.settings, services)
                .map_err(|e| Error::boot(format!("schedule \"{id}\" (module {module}): {e}")))?;
            if let Some(other) = declared.insert(id.clone(), module) {
                return Err(Error::boot(format!(
                    "both {other} and {module} schedule \"{id}\": give one another id"
                )));
            }
            entries.push(entry);
        }
        self.entries
            .set(entries)
            .map_err(|_| Error::boot("schedules were registered twice"))
    }

    fn entries(&self) -> &[Entry] {
        self.entries.get().map_or(&[], Vec::as_slice)
    }

    fn find(&self, id: &str) -> Result<&Entry> {
        let found = self.entries().iter().find(|entry| entry.task.id == id);
        found.ok_or_else(|| Error::internal(format!("no schedule is called \"{id}\"")))
    }

    /// In the order the modules declared them.
    pub fn tasks(&self) -> Vec<Task> {
        self.entries().iter().map(|entry| entry.task.clone()).collect()
    }

    pub fn timezone(&self) -> &str {
        &self.settings.timezone
    }

    /// The ids of the tasks whose time `at` is.
    pub fn due(&self, at: SystemTime) -> Result<Vec<String>> {
        let at = timestamp(at)?;
        let due = self.entries().iter().filter(|entry| entry.due(at));
        Ok(due.map(|entry| entry.task.id.clone()).collect())
    }

    /// When a task is next due after `at`, on its own clock. `None` if never.
    pub fn next_run(&self, id: &str, at: SystemTime) -> Result<Option<String>> {
        let entry = self.find(id)?;
        let local = entry.zone.to_datetime(timestamp(at)?);
        let next = entry.cron.next_after(local);
        Ok(next.map(|at| at.strftime("%Y-%m-%d %H:%M").to_string()))
    }

    fn database(&self) -> Result<Database> {
        self.connections.get(self.settings.connection.as_deref())
    }

    /// Runs every task due at `at`, one after another. One that fails does not
    /// stop the rest.
    pub async fn run(&self, at: SystemTime, commands: &CommandRunner) -> Result<Vec<ScheduleRun>> {
        let at = timestamp(at)?;
        // The minute is that of `at`, however long the tasks before one take.
        let minute = at.as_second().div_euclid(60);
        let mut done = Vec::new();
        for entry in self.entries().iter().filter(|entry| entry.due(at)) {
            done.push(self.run_entry(entry, Some(minute), commands).await);
        }
        Ok(done)
    }

    /// Runs one task if it is due at `at`, or whatever the time with `force`.
    /// It is still not run beside itself. `None` if it was not due.
    pub async fn run_one(
        &self,
        id: &str,
        at: SystemTime,
        force: bool,
        commands: &CommandRunner,
    ) -> Result<Option<ScheduleRun>> {
        let entry = self.find(id)?;
        let at = timestamp(at)?;
        if !force && !entry.due(at) {
            return Ok(None);
        }
        let minute = (!force).then(|| at.as_second().div_euclid(60));
        Ok(Some(self.run_entry(entry, minute, commands).await))
    }

    async fn run_entry(&self, entry: &Entry, minute: Option<i64>, commands: &CommandRunner) -> ScheduleRun {
        let ctx = RequestContext::new();
        let began = Instant::now();
        let mut run = ScheduleRun {
            id: entry.task.id.clone(),
            module: entry.task.module,
            outcome: None,
            message: String::new(),
            output: String::new(),
            took: Duration::ZERO,
        };
        let ended = match self.allowed(entry, &ctx).await {
            Ok(true) => self.locked(entry, minute, commands, &ctx, &run).await,
            Ok(false) => Ok(Ended::skipped("a condition on this schedule did not return true")),
            Err(error) => Err(error),
        };
        let ended = ended.unwrap_or_else(|error| Ended::failed(error.to_string()));
        let outcome = ended.outcome;
        run.outcome = Some(outcome);
        run.message = ended.message;
        run.output = tail(ended.output);
        run.took = began.elapsed();
        let output = run.output.as_str();
        match outcome {
            ScheduleOutcome::Failed => {
                tracing::error!(task = %run.id, error = %run.message, output, "scheduled task failed");
                self.announce(SCHEDULE_FAILED, &ctx, &run).await;
            }
            ScheduleOutcome::Skipped => {
                tracing::warn!(task = %run.id, why = %run.message, "scheduled task skipped");
            }
            _ => tracing::info!(task = %run.id, outcome = outcome.name(), output, "scheduled task done"),
        }
        self.announce(SCHEDULE_FINISHED, &ctx, &run).await;
        run
    }

    // Whether the task's condition, if it has one, says to run it.
    async fn allowed(&self, entry: &Entry, ctx: &RequestContext) -> Result<bool> {
        let Some(condition) = &entry.condition else {
            return Ok(true);
        };
        match tokio::spawn(condition(ctx.clone())).await {
            Ok(answer) => answer.map_err(|e| Error::internal(format!("its condition failed: {e}"))),
            Err(_) => Err(Error::internal("its condition panicked")),
        }
    }

    async fn locked(
        &self,
        entry: &Entry,
        minute: Option<i64>,
        commands: &CommandRunner,
        ctx: &RequestContext,
        started: &ScheduleRun,
    ) -> Result<Ended> {
        let now = timestamp(SystemTime::now())?.as_second();
        let want = Want {
            task: &entry.task.id,
            now,
            minute,
            lock: entry.lock,
        };
        let owner = match self.take(&want).await? {
            Claim::Taken(owner) => owner,
            Claim::AlreadyRan => return Ok(Ended::skipped("it was already run for this minute")),
            Claim::Running(until) => {
                let left = (until - now).max(0);
                let why = format!("it is still running, locked for {left}s more (see schedule:unlock)");
                return Ok(Ended::skipped(why));
            }
        };
        self.announce(SCHEDULE_STARTED, ctx, started).await;
        let ended = self.execute(entry, commands, ctx.clone()).await;
        if let Some(owner) = owner {
            self.give_back(&entry.task.id, &owner).await?;
        }
        Ok(ended)
    }

    // The locks are in the database, or in a file if `scheduler.store` says.
    async fn take(&self, want: &Want<'_>) -> Result<Claim> {
        match &self.locks {
            Some(file) => file::claim(file, want, store::owner()?).await,
            None => store::claim(&mut self.database()?, want).await,
        }
    }

    async fn give_back(&self, task: &str, owner: &str) -> Result<()> {
        match &self.locks {
            Some(file) => file::release(file, task, owner).await,
            None => store::release(&mut self.database()?, task, owner).await,
        }
    }

    // As a task of its own, so that a panic ends this schedule and not the run,
    // and the lock is still given back.
    async fn execute(&self, entry: &Entry, commands: &CommandRunner, ctx: RequestContext) -> Ended {
        let ran = match entry.job && self.queue.deferred() {
            true => ScheduleOutcome::Queued,
            false => ScheduleOutcome::Ran,
        };
        let work: BoxFuture<'static, Result<String, (String, String)>> = match &entry.action {
            Action::Run(run) => {
                let run = run(ctx);
                Box::pin(async move {
                    run.await
                        .map(|()| String::new())
                        .map_err(|e| (e.to_string(), String::new()))
                })
            }
            Action::Command(line) => {
                let (done, name) = (commands(line.clone()), line[0].clone());
                Box::pin(async move {
                    let done = done.await;
                    match done.code {
                        0 => Ok(done.output),
                        code => Err((format!("{name} exited {code}"), done.output)),
                    }
                })
            }
        };
        match tokio::spawn(work).await {
            Ok(Ok(output)) => Ended {
                outcome: ran,
                message: String::new(),
                output,
            },
            Ok(Err((message, output))) => Ended {
                output,
                ..Ended::failed(message)
            },
            Err(_) => Ended::failed("it panicked"),
        }
    }

    // A listener that fails changes nothing about what became of the task.
    async fn announce(&self, key: HookKey<ScheduleRun>, ctx: &RequestContext, told: &ScheduleRun) {
        if let Err(error) = self.hooks.fire(key, ctx, told).await {
            tracing::error!(%error, hook = key.name(), task = %told.id, "a schedule listener failed");
        }
    }

    /// The ids of the tasks locked now.
    pub async fn running(&self) -> Result<Vec<String>> {
        let now = timestamp(SystemTime::now())?.as_second();
        match &self.locks {
            Some(file) => file::held(file, now).await,
            None => store::held(&mut self.database()?, now).await,
        }
    }

    /// Takes away a task's lock, as after a machine died in the middle of it.
    /// Whether there was one.
    pub async fn unlock(&self, id: &str) -> Result<bool> {
        let id = &self.find(id)?.task.id;
        match &self.locks {
            Some(file) => file::unlock(file, id).await,
            None => store::unlock(&mut self.database()?, id).await,
        }
    }
}

// How a task ended.
struct Ended {
    outcome: ScheduleOutcome,
    message: String,
    output: String,
}

impl Ended {
    fn skipped(why: impl Into<String>) -> Self {
        Self {
            outcome: ScheduleOutcome::Skipped,
            message: why.into(),
            output: String::new(),
        }
    }

    fn failed(why: impl Into<String>) -> Self {
        Self {
            outcome: ScheduleOutcome::Failed,
            message: why.into(),
            output: String::new(),
        }
    }
}

impl Entry {
    fn due(&self, at: Timestamp) -> bool {
        self.cron.matches(self.zone.to_datetime(at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_end_of_long_output_is_kept_whole_characters_and_all() {
        assert_eq!(tail("short".to_owned()), "short");
        let long = format!("{}é{}", "a".repeat(10), "b".repeat(KEPT_OUTPUT - 1));
        let kept = tail(long);
        assert!(kept.starts_with("[...]b") && kept.ends_with('b'), "{}", &kept[..10]);
        assert_eq!(kept.len(), "[...]".len() + KEPT_OUTPUT - 1);
    }
}
