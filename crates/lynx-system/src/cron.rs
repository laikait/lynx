use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::audit::{Audit, Outcome, context};
use crate::command::{Command, Kind};
use crate::error::{SystemError, SystemResult, failed, invalid};
use crate::executor::Executor;

/// The id of the one line an application needs.
pub const SCHEDULE_RUN: &str = "framework.schedule-run";

static JOB_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._:-]{0,99}$").expect("a valid pattern"));
static OWNER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,63}$").expect("a valid pattern"));

const BEGIN: &str = "# BEGIN LYNX CRON ";
const END: &str = "# END LYNX CRON ";
const JOB: &str = "# lynx-job ";

/// One line in the operating system's crontab, described rather than written.
///
/// **The line is built, never taken.** cron hands every line to `/bin/sh`, so
/// a crontab is shell source whether anyone meant it to be or not. The job
/// holds a [`Command`], and [`line`](Self::line) quotes each part for sh and
/// escapes the `%` that cron itself would turn into a line break.
///
/// **Only what cron can honour.** A command's environment, input, timeout and
/// output limit have no crontab equivalent, so one that sets any is refused
/// rather than run without it. The program must be an absolute path: cron's
/// `PATH` is short. A script is refused: cron runs a program.
///
/// **The schedule is the scheduler's grammar**, so an expression means the
/// same thing in a crontab and in a module's schedule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronJob {
    id: String,
    schedule: String,
    command: Command,
    log: Option<PathBuf>,
}

impl CronJob {
    /// `log` is where its output is appended; `None` discards it.
    pub fn new(id: &str, schedule: &str, command: Command, log: Option<PathBuf>) -> SystemResult<Self> {
        if !JOB_ID.is_match(id) {
            return Err(invalid(format!(
                "\"{id}\" is not a cron job id: lower-case letters, digits and . _ : -"
            )));
        }
        // One space between fields: a line break would be a second line.
        let schedule = schedule.split_whitespace().collect::<Vec<_>>().join(" ");
        lynx_schedule::check_cron(&schedule).map_err(|e| invalid(format!("cron job {id}: the schedule {e}")))?;
        check_command(id, &command)?;
        if let Some(log) = &log {
            let text = log.to_str().unwrap_or("\n");
            let up = log.components().any(|c| c == Component::ParentDir);
            if !log.is_absolute() || up || text.contains(['\r', '\n', '\0']) {
                return Err(invalid(format!("cron job {id}: the log is an absolute file path")));
            }
        }
        Ok(Self {
            id: id.to_owned(),
            schedule,
            command,
            log,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn schedule(&self) -> &str {
        &self.schedule
    }

    pub fn command(&self) -> &Command {
        &self.command
    }

    pub fn log(&self) -> Option<&Path> {
        self.log.as_deref()
    }

    /// The crontab line: the schedule, then a command line safe for sh and for cron.
    pub fn line(&self) -> String {
        let mut parts = Vec::new();
        if let Some(directory) = self.command.directory() {
            parts.push(format!("cd {} &&", quote(&directory.to_string_lossy())));
        }
        parts.push(quote(self.command.program()));
        parts.extend(self.command.arguments().iter().map(|a| quote(a)));
        parts.push(match &self.log {
            None => "> /dev/null 2>&1".to_owned(),
            Some(log) => format!(">> {} 2>&1", quote(&log.to_string_lossy())),
        });
        format!("{} {}", self.schedule, parts.join(" "))
    }
}

/// Single quotes for sh, where nothing inside is special but the quote
/// itself; then cron's own escape for `%`, which it reads before sh does.
pub fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''")).replace('%', "\\%")
}

fn check_command(id: &str, command: &Command) -> SystemResult<()> {
    let unsupported = |why: &str| invalid(format!("cron job {id}: {why}"));
    command.check()?;
    if let Some(option) = command.has_limits() {
        return Err(unsupported(&format!(
            "cron has no equivalent of the command's {option}"
        )));
    }
    let Kind::Program(program) = &command.kind else {
        return Err(unsupported("cron runs a program, not a script"));
    };
    if !Path::new(program).is_absolute() {
        return Err(unsupported(
            "the program must be an absolute path, because cron runs with its own short PATH",
        ));
    }
    let directory = command.directory().map(|d| d.to_string_lossy().into_owned());
    let values = std::iter::once(program.as_str())
        .chain(directory.as_deref())
        .chain(command.arguments().iter().map(String::as_str));
    for value in values {
        if value.contains(['\r', '\n']) {
            return Err(unsupported("a crontab line cannot contain a line break"));
        }
    }
    Ok(())
}

/// The line that runs `schedule:run` every minute, in `base`. `binary` is the
/// application's own program, absolute.
///
/// This is where the operating system and the scheduler meet, and it is the
/// whole of the meeting: which tasks exist and when they are due stays in the
/// scheduler, and a module that adds a schedule changes no crontab. Install it
/// on exactly one machine.
pub fn schedule_run_job(base: &Path, binary: &Path, log: Option<PathBuf>) -> SystemResult<CronJob> {
    if !base.is_absolute() {
        return Err(invalid("the application's folder must be an absolute path"));
    }
    let binary = binary
        .to_str()
        .ok_or_else(|| invalid("the program's path is not valid UTF-8"))?;
    let command = Command::new(binary).arg("schedule:run").current_dir(base);
    CronJob::new(SCHEDULE_RUN, "* * * * *", command, log)
}

/// The crontab owner when none is configured: the application folder's name,
/// made safe, and a short hash of its full path. Stable across deployments to
/// the same place, and different for two checkouts on one machine.
pub fn owner_for(base: &Path) -> String {
    use sha2::{Digest, Sha256};
    let real = base.canonicalize().unwrap_or_else(|_| base.to_owned());
    let path = real.to_string_lossy().replace('\\', "/");
    let name: String = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_matches(['-', '.', '_']);
    let name: String = if name.is_empty() {
        "app".into()
    } else {
        name.chars().take(40).collect()
    };
    let hash = Sha256::digest(path.as_bytes());
    let short: String = hash.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{name}-{short}")
}

/// Where a crontab's text is read from and written back to.
#[derive(Clone)]
pub enum CronTable {
    /// The crontab of the user this process runs as, through the `crontab`
    /// program (`crontab -l`, `crontab -`), run by the executor like any
    /// other command. Not on Windows.
    User { executor: Arc<Executor>, program: String },
    /// Text in memory, for tests: a test run must never touch the crontab of
    /// whoever runs it.
    Memory(Arc<Mutex<String>>),
}

impl CronTable {
    pub fn user(executor: Arc<Executor>) -> Self {
        Self::User {
            executor,
            program: "crontab".into(),
        }
    }

    pub fn memory(text: &str) -> Self {
        Self::Memory(Arc::new(Mutex::new(text.to_owned())))
    }

    /// The whole crontab, or nothing when there is none.
    pub async fn read(&self) -> SystemResult<String> {
        match self {
            Self::Memory(text) => Ok(text.lock().unwrap_or_else(|e| e.into_inner()).clone()),
            Self::User { executor, program } => {
                let result = executor.run(&Command::new(user_program(program)?).arg("-l")).await?;
                if result.successful() {
                    return Ok(result.stdout_text());
                }
                // How crontab -l says there is none. Its other messages can
                // name the user and the spool file, and are not repeated.
                if result.exit_code.is_some() && result.stderr_text().to_lowercase().contains("no crontab for") {
                    return Ok(String::new());
                }
                Err(failed(format!("crontab -l failed (exit {})", exit(result.exit_code))))
            }
        }
    }

    /// Replaces the whole crontab.
    pub async fn write(&self, contents: &str) -> SystemResult<()> {
        match self {
            Self::Memory(text) => {
                *text.lock().unwrap_or_else(|e| e.into_inner()) = contents.to_owned();
                Ok(())
            }
            Self::User { executor, program } => {
                let command = Command::new(user_program(program)?).arg("-").stdin(contents);
                let result = executor.run(&command).await?;
                match result.successful() {
                    true => Ok(()),
                    false => Err(failed(format!("crontab - failed (exit {})", exit(result.exit_code)))),
                }
            }
        }
    }
}

fn exit(code: Option<i32>) -> String {
    code.map_or("none".into(), |c| c.to_string())
}

fn user_program(program: &str) -> SystemResult<&str> {
    match cfg!(windows) {
        true => Err(SystemError::Unsupported("cron is not on Windows".into())),
        false => Ok(program),
    }
}

/// What [`CronManager::install`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CronChange {
    Created,
    Updated,
    Unchanged,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Described {
    id: String,
    schedule: String,
    argv: Vec<String>,
    cwd: Option<String>,
    log: Option<String>,
}

struct Parsed {
    jobs: Vec<CronJob>,
    // The block's first and last line, when there is one.
    block: Option<(usize, usize)>,
}

/// The jobs this application owns in a crontab, and nothing else in it.
///
/// **Ownership is a marked block.** Everything it writes sits between two
/// comment lines naming the owner:
///
/// ```text
/// # BEGIN LYNX CRON shop-1a2b3c4d -- managed by the application; edit it and it will refuse to change it
/// # lynx-job {"id":"framework.schedule-run","schedule":"* * * * *","argv":[...],...}
/// * * * * * cd '/srv/shop' && '/srv/shop/bin/shop' 'schedule:run' > /dev/null 2>&1
/// # END LYNX CRON shop-1a2b3c4d
/// ```
///
/// Every line outside it (a person's own jobs, `MAILTO`, another application's
/// block) is written back byte for byte.
///
/// **Each job is described twice, on purpose.** The comment holds it as data,
/// and the line is rebuilt from it and compared, so reading never parses shell
/// quoting and a line somebody edited by hand is noticed: every operation then
/// refuses until it is resolved. So does a block that is not exactly what this
/// writes. A crontab is a person's file first.
///
/// **Nothing is written that did not change**, so installing on every
/// deployment is free. Two processes changing one crontab at the same moment
/// can lose a change: crontab has no lock. Changes are deployment steps, made
/// one at a time.
pub struct CronManager {
    table: CronTable,
    owner: String,
    enabled: bool,
    audit: Audit,
}

impl CronManager {
    pub fn new(table: CronTable, owner: &str) -> SystemResult<Self> {
        if !OWNER.is_match(owner) {
            return Err(invalid(format!(
                "\"{owner}\" is not a crontab owner: lower-case letters, digits and . _ -"
            )));
        }
        Ok(Self {
            table,
            owner: owner.to_owned(),
            enabled: true,
            audit: Audit::none(),
        })
    }

    /// Where `system.cron.created`, `.updated` and `.deleted` are recorded.
    pub fn audit(mut self, audit: Audit) -> Self {
        self.audit = audit;
        self
    }

    /// `system.cron.enabled`: false refuses every operation.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    fn table(&self) -> SystemResult<&CronTable> {
        match self.enabled {
            true => Ok(&self.table),
            false => Err(SystemError::Refused(
                "crontab management is switched off (system.cron.enabled)".into(),
            )),
        }
    }

    /// In the order they were installed.
    pub async fn jobs(&self) -> SystemResult<Vec<CronJob>> {
        Ok(self.parse(&self.table()?.read().await?)?.jobs)
    }

    pub async fn job(&self, id: &str) -> SystemResult<Option<CronJob>> {
        Ok(self.jobs().await?.into_iter().find(|j| j.id == id))
    }

    pub async fn install(&self, job: &CronJob) -> SystemResult<CronChange> {
        let table = self.table()?;
        let text = table.read().await?;
        let parsed = self.parse(&text)?;
        let mut jobs = parsed.jobs.clone();
        let change = match jobs.iter_mut().find(|j| j.id == job.id) {
            Some(existing) if describe(existing) == describe(job) => return Ok(CronChange::Unchanged),
            Some(existing) => {
                *existing = job.clone();
                CronChange::Updated
            }
            None => {
                jobs.push(job.clone());
                CronChange::Created
            }
        };
        table.write(&self.render(&text, &parsed, &jobs)).await?;
        let event = match change {
            CronChange::Created => "system.cron.created",
            _ => "system.cron.updated",
        };
        let mut details = context([("owner", json!(self.owner)), ("schedule", json!(job.schedule))]);
        details.extend(job.command.describe());
        self.audit
            .record(event, Outcome::Succeeded, Some(&job.id), details)
            .await;
        Ok(change)
    }

    /// False when there was no such job.
    pub async fn remove(&self, id: &str) -> SystemResult<bool> {
        let table = self.table()?;
        let text = table.read().await?;
        let parsed = self.parse(&text)?;
        if !parsed.jobs.iter().any(|j| j.id == id) {
            return Ok(false);
        }
        let jobs: Vec<CronJob> = parsed.jobs.iter().filter(|j| j.id != id).cloned().collect();
        table.write(&self.render(&text, &parsed, &jobs)).await?;
        self.audit
            .record(
                "system.cron.deleted",
                Outcome::Succeeded,
                Some(id),
                context([("owner", json!(self.owner))]),
            )
            .await;
        Ok(true)
    }

    /// Removes every job this owner has, and the block with them. How many there were.
    pub async fn uninstall(&self) -> SystemResult<usize> {
        let table = self.table()?;
        let text = table.read().await?;
        let parsed = self.parse(&text)?;
        if parsed.block.is_none() {
            return Ok(0);
        }
        table.write(&self.render(&text, &parsed, &[])).await?;
        for job in &parsed.jobs {
            self.audit
                .record(
                    "system.cron.deleted",
                    Outcome::Succeeded,
                    Some(&job.id),
                    context([("owner", json!(self.owner))]),
                )
                .await;
        }
        Ok(parsed.jobs.len())
    }

    fn corrupt(&self, why: &str) -> SystemError {
        SystemError::Refused(format!(
            "the crontab block for {} {why}: fix it by hand (crontab -e), or remove the block",
            self.owner
        ))
    }

    fn parse(&self, text: &str) -> SystemResult<Parsed> {
        let begin_line = format!("{BEGIN}{}", self.owner);
        let end_line = format!("{END}{}", self.owner);
        let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();
        let (mut begin, mut end) = (None, None);
        for (number, line) in lines.iter().enumerate() {
            if *line == begin_line || line.starts_with(&format!("{begin_line} ")) {
                if begin.is_some() {
                    return Err(self.corrupt("appears more than once"));
                }
                begin = Some(number);
            } else if *line == end_line {
                if end.is_some() || begin.is_none() {
                    return Err(self.corrupt(match end {
                        Some(_) => "ends more than once",
                        None => "ends before it begins",
                    }));
                }
                end = Some(number);
            }
        }
        let Some(begin) = begin else {
            return Ok(Parsed {
                jobs: Vec::new(),
                block: None,
            });
        };
        let end = end.ok_or_else(|| self.corrupt("begins and never ends"))?;
        let body = &lines[begin + 1..end];
        if !body.len().is_multiple_of(2) {
            return Err(self.corrupt("has a job missing its line or its description"));
        }
        let mut jobs: Vec<CronJob> = Vec::new();
        for pair in body.chunks(2) {
            let job = self.read(pair[0])?;
            if jobs.iter().any(|j| j.id == job.id) {
                return Err(self.corrupt(&format!("lists job \"{}\" twice", job.id)));
            }
            if pair[1] != job.line() {
                return Err(SystemError::Refused(format!(
                    "the crontab line for {} ({}) was edited by hand: put it back, or remove it with crontab -e",
                    job.id, self.owner
                )));
            }
            jobs.push(job);
        }
        Ok(Parsed {
            jobs,
            block: Some((begin, end)),
        })
    }

    fn read(&self, description: &str) -> SystemResult<CronJob> {
        let unreadable = || self.corrupt("has a job description that is not readable");
        let data = description
            .strip_prefix(JOB)
            .ok_or_else(|| self.corrupt("holds a line this did not write"))?;
        let data: Described = serde_json::from_str(data).map_err(|_| unreadable())?;
        let (program, arguments) = data.argv.split_first().ok_or_else(unreadable)?;
        let mut command = Command::new(program.clone()).args(arguments.iter().cloned());
        if let Some(cwd) = data.cwd {
            command = command.current_dir(cwd);
        }
        CronJob::new(&data.id, &data.schedule, command, data.log.map(PathBuf::from))
            .map_err(|_| self.corrupt("has a job description that could not be installed"))
    }

    fn render(&self, text: &str, parsed: &Parsed, jobs: &[CronJob]) -> String {
        let mut block = Vec::new();
        if !jobs.is_empty() {
            block.push(format!(
                "{BEGIN}{} -- managed by the application; edit it and it will refuse to change it",
                self.owner
            ));
            for job in jobs {
                block.push(describe(job));
                block.push(job.line());
            }
            block.push(format!("{END}{}", self.owner));
        }
        if let Some((begin, end)) = parsed.block {
            let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
            lines.splice(begin..=end, block);
            return lines.join("\n");
        }
        let mut text = text.to_owned();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        if block.is_empty() {
            return text;
        }
        text + &block.join("\n") + "\n"
    }
}

fn describe(job: &CronJob) -> String {
    let command = job.command();
    let described = Described {
        id: job.id.clone(),
        schedule: job.schedule.clone(),
        argv: std::iter::once(command.program().to_owned())
            .chain(command.arguments().iter().cloned())
            .collect(),
        cwd: command.directory().map(|d| d.to_string_lossy().into_owned()),
        log: job.log.as_ref().map(|l| l.to_string_lossy().into_owned()),
    };
    format!("{JOB}{}", serde_json::to_string(&described).unwrap_or_default())
}
